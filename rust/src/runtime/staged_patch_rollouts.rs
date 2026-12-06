//! Queue-scoped rollout state. Operator writes, worker registration changes
//! and workflow marker writes share the database transition lock.
use std::collections::BTreeMap;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Result, refuse, store::now, workflow_turns};

const PATCHES_SQL: &str = "SELECT namespace,task_queue,patches FROM dw_staged_workflow_patches WHERE namespace=$1 AND task_queue=$2";

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Stage,
    Activate,
}

#[derive(Deserialize, Serialize)]
struct Audit {
    actor: Value,
    at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct Rollout {
    active: bool,
    staged: Option<Audit>,
    activation: Option<Audit>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StoredPatch {
    Managed(Rollout),
    // Early qualification databases use a boolean for the activation state.
    Legacy(bool),
}

type Patches = BTreeMap<String, StoredPatch>;

impl StoredPatch {
    fn active(&self) -> bool {
        match self {
            Self::Managed(rollout) => rollout.active,
            Self::Legacy(active) => *active,
        }
    }

    fn state(&self, ready: bool) -> &'static str {
        match (ready, self.active()) {
            (false, _) => "unready",
            (true, false) => "inactive",
            (true, true) => "active",
        }
    }

    fn view(&self, change_id: &str, ready: bool) -> Value {
        let (staged, activation) = match self {
            Self::Managed(rollout) => (rollout.staged.as_ref(), rollout.activation.as_ref()),
            Self::Legacy(_) => (None, None),
        };
        json!({"change_id":change_id,"state":self.state(ready),"active":self.active(),"staged":staged,"activation":activation})
    }
}

fn validate_queue(queue: &str) -> Result<()> {
    if queue.is_empty() || queue.trim() != queue || queue.chars().count() > 255 {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_staged_workflow_patch_queue"));
    }
    Ok(())
}

fn ready(cohort: &[Value], change_id: &str) -> bool {
    !cohort.is_empty() && cohort.iter().all(|worker| workflow_turns::staged_patch_declared(worker, change_id))
}

store_methods! {
    async fn staged_patch_rollouts(&self, connection: &mut DB::Connection, queue: &str) -> Result<Option<Patches>> {
        let namespace = self.namespace.as_ref();
        let Some(row) = Self::query(PATCHES_SQL).bind(namespace).bind(queue).fetch_optional(connection).await? else {
            return Ok(None);
        };
        if DB::string(&row, "namespace")? != namespace || DB::string(&row, "task_queue")? != queue {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(DB::document_row(&row, "patches")?)?))
    }

    pub(super) async fn live_workflow_poller_manifests(
        connection: &mut DB::Connection,
        namespace: &str,
        queue: &str,
        stale_after: i64,
    ) -> Result<Vec<Value>> {
        let cutoff = now() - chrono::Duration::seconds(stale_after);
        let rows = Self::query("SELECT namespace,task_queue,supported_workflow_types,capability_manifest FROM workflow_worker_registrations
            WHERE namespace=$1 AND task_queue=$2 AND status='active'
            AND last_heartbeat_at >= $3 AND max_concurrent_workflow_tasks > 0")
            .bind(namespace).bind(queue).bind(DB::bind_time(cutoff)).fetch_all(connection).await?;
        let mut cohort = Vec::new();
        for row in &rows {
            if DB::string(row, "namespace")? == namespace && DB::string(row, "task_queue")? == queue
                && DB::optional_document_row(row, "supported_workflow_types")?
                    .as_ref().and_then(Value::as_array).is_some_and(|types| !types.is_empty())
            {
                cohort.push(DB::optional_document_row(row, "capability_manifest")?.unwrap_or(Value::Null));
            }
        }
        Ok(cohort)
    }

    async fn staged_patch_cohort(&self, connection: &mut DB::Connection, queue: &str) -> Result<Vec<Value>> {
        Self::live_workflow_poller_manifests(connection, &self.namespace, queue, self.worker_stale_after_seconds).await
    }

    pub(super) async fn staged_patch_states(&self, connection: &mut DB::Connection, queue: &str) -> Result<Value> {
        let patches = self.staged_patch_rollouts(&mut *connection, queue).await?.unwrap_or_default();
        if patches.is_empty() {
            return Ok(json!({}));
        }
        let cohort = self.staged_patch_cohort(connection, queue).await?;
        Ok(Value::Object(patches.into_iter().map(|(id, patch)| {
            let state = patch.state(ready(&cohort, &id));
            (id, json!(state))
        }).collect()))
    }

    pub(super) async fn list_staged_workflow_patches(&self, queue: &str) -> Result<Value> {
        validate_queue(queue)?;
        let mut read = self.begin_repeatable_read().await?;
        let patches = self.staged_patch_rollouts(&mut read, queue).await?.unwrap_or_default();
        let cohort = self.staged_patch_cohort(&mut read, queue).await?;
        read.commit().await?;
        let patches: Vec<_> = patches.into_iter().map(|(id, patch)| patch.view(&id, ready(&cohort, &id))).collect();
        Ok(json!({"namespace":self.namespace.as_ref(),"task_queue":queue,"patches":patches}))
    }

    pub(super) async fn update_staged_workflow_patch(
        &self, queue: &str, change_id: &str, operation: Operation, actor: Value,
    ) -> Result<Value> {
        if !self.workflow_turn_mode.manages_staged_patches() {
            return Err(refuse(StatusCode::CONFLICT, "workflow_turn_enrollment_disabled"));
        }
        validate_queue(queue)?;
        if change_id.is_empty() || workflow_turns::trim_change_id(change_id) != change_id {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_staged_workflow_patch_change_id"));
        }
        let namespace = self.namespace.as_ref();
        let mut tx = self.begin().await?;
        // Namespace resolution ran before the transition. A concurrent delete
        // must not leave a rollout for a subsequently recreated namespace.
        if Self::query("SELECT name FROM workflow_namespaces WHERE name=$1")
            .bind(namespace).fetch_optional(&mut *tx).await?.is_none()
        {
            return Err(refuse(StatusCode::NOT_FOUND, "namespace_not_found"));
        }
        let stored = self.staged_patch_rollouts(&mut tx, queue).await?;
        let existed = stored.is_some();
        let mut patches = stored.unwrap_or_default();
        let cohort = self.staged_patch_cohort(&mut tx, queue).await?;
        let ready = ready(&cohort, change_id);
        let (outcome, mutation) = match (operation, patches.get(change_id)) {
            (Operation::Stage, Some(_)) => ("already_staged", None),
            (Operation::Stage, None) => ("staged", Some(StoredPatch::Managed(Rollout {
                active: false, staged: Some(Audit { actor, at: now() }), activation: None,
            }))),
            (Operation::Activate, None) => return Err(refuse(StatusCode::NOT_FOUND, "staged_workflow_patch_not_found")),
            (Operation::Activate, Some(patch)) if patch.active() => ("already_active", None),
            (Operation::Activate, Some(_)) if !ready => return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patch_unready")),
            (Operation::Activate, Some(_)) => {
                let staged = match patches.remove(change_id) {
                    Some(StoredPatch::Managed(rollout)) => rollout.staged,
                    _ => None,
                };
                ("activated", Some(StoredPatch::Managed(Rollout {
                    active: true, staged, activation: Some(Audit { actor, at: now() }),
                })))
            }
        };
        if let Some(patch) = mutation {
            patches.insert(change_id.to_owned(), patch);
            let document = DB::document(&serde_json::to_value(&patches)?);
            let sql = if existed {
                "UPDATE dw_staged_workflow_patches SET patches=$1 WHERE namespace=$2 AND task_queue=$3"
            } else {
                "INSERT INTO dw_staged_workflow_patches(patches,namespace,task_queue) VALUES ($1,$2,$3)"
            };
            Self::query(sql).bind(document).bind(namespace).bind(queue).execute(&mut *tx).await?;
        }
        let patch = patches[change_id].view(change_id, ready);
        tx.commit().await?;
        Ok(json!({"namespace":namespace,"task_queue":queue,"outcome":outcome,"patch":patch}))
    }
}
