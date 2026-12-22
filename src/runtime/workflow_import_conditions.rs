//! Condition waits of a run imported from Workflow (Server #2037).
//!
//! Workflow records a hash of each condition's source with its wait, and the
//! PHP SDK's worker refuses to replay a wait whose hash differs. The same
//! condition written for the SDK always hashes differently, so an imported
//! wait could never replay. A PHP worker therefore gets an imported run's
//! history without the hashes that Workflow recorded. The key and the timeout
//! are still checked. The stored history and every export keep the hash, and
//! the run's detail view names the check that is left out.
use super::php_value::Php;
use super::workflow_import::{imported, int, list, text};
use super::Result;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const HASH: &str = "condition_definition_fingerprint";

/// Whether Workflow recorded this event's hash. An SDK worker names each wait
/// with an occurrence ID, and Workflow never does.
fn recorded_by_workflow(payload: &Value) -> bool {
    payload[HASH].as_str().is_some_and(|hash| hash.starts_with("sha256:"))
        && payload["condition_wait_occurrence_id"].is_null()
}

/// Which worker reads the history.
pub(super) enum Reader<'a> {
    /// The one that holds the run's workflow task.
    TaskHolder,
    Worker(&'a str),
}

/// Two condition waits in a row that a PHP worker can't tell apart without
/// their hashes: they have the same key, the first was satisfied, and the
/// second's timeout isn't longer. It would read the second as the first one
/// opened again.
pub(super) fn repeated(bundle: &Php) -> bool {
    struct Wait<'a> {
        key: Option<&'a str>,
        timeout: Option<i64>,
        satisfied: bool,
    }
    // The run's steps in order. A signal wait isn't a step to the SDK.
    let mut steps: BTreeMap<i64, Option<Wait>> = BTreeMap::new();
    for event in list(bundle.get("history_events")) {
        let field = |name: &str| event.at(&["payload", name]);
        let (Some(kind), Some(sequence)) = (text(event.get("type")), int(field("sequence"))) else { continue };
        match kind {
            "ConditionWaitOpened" => {
                steps.insert(sequence, Some(Wait { key: text(field("condition_key")), timeout: int(field("timeout_seconds")), satisfied: false }));
            }
            "ConditionWaitSatisfied" => {
                if let Some(Some(wait)) = steps.get_mut(&sequence) {
                    wait.satisfied = true;
                }
            }
            "ActivityScheduled" | "TimerScheduled" | "ChildWorkflowScheduled" | "SideEffectRecorded" | "VersionMarkerRecorded"
            | "MemoUpserted" | "SearchAttributesUpserted" => {
                steps.entry(sequence).or_insert(None);
            }
            _ => {}
        }
    }
    let steps: Vec<Option<Wait>> = steps.into_values().collect();
    steps.windows(2).any(|pair| match pair {
        [Some(first), Some(second)] => first.satisfied && first.key == second.key
            && (first.timeout == second.timeout || matches!((first.timeout, second.timeout), (Some(first), Some(second)) if second < first)),
        _ => false,
    })
}

store_methods! {
    /// Takes Workflow's hashes out of the events a PHP worker gets.
    pub(super) async fn without_workflow_condition_hashes(
        connection: &mut DB::Connection, run_id: &str, reader: Reader<'_>, events: &mut [Value],
    ) -> Result<()> {
        if !events.iter().any(|event| recorded_by_workflow(&event["payload"])) {
            return Ok(());
        }
        let run = Self::query("SELECT import_source FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *connection).await?;
        if !imported::<DB>(&run)? {
            return Ok(());
        }
        let runtime = match reader {
            Reader::TaskHolder => Self::query("SELECT w.runtime FROM workflow_tasks t JOIN workflow_worker_registrations w ON w.namespace=t.namespace AND w.worker_id=t.lease_owner WHERE t.workflow_run_id=$1 AND t.task_type='workflow' AND t.status='leased' ORDER BY t.id DESC LIMIT 1")
                .bind(run_id).fetch_optional(&mut *connection).await?,
            Reader::Worker(id) => Self::query("SELECT w.runtime FROM workflow_runs r JOIN workflow_worker_registrations w ON w.namespace=r.namespace WHERE r.id=$1 AND w.worker_id=$2")
                .bind(run_id).bind(id).fetch_optional(&mut *connection).await?,
        };
        if runtime.map(|row| DB::optional_string(&row, "runtime")).transpose()?.flatten().as_deref() != Some("php") {
            return Ok(());
        }
        for event in events {
            if recorded_by_workflow(&event["payload"]) {
                event["payload"].as_object_mut().expect("a payload object").remove(HASH);
            }
        }
        Ok(())
    }

    /// The field an imported run's detail view adds when its history has
    /// condition waits from Workflow.
    pub(super) async fn relaxed_replay_checks(connection: &mut DB::Connection, run: &DB::Row, run_id: &str) -> Result<Map<String, Value>> {
        let mut fields = Map::new();
        if imported::<DB>(run)?
            // Workflow's waits come before any that were opened here.
            && let Some(first) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ConditionWaitOpened' ORDER BY sequence LIMIT 1")
                .bind(run_id).fetch_optional(&mut *connection).await?
            && recorded_by_workflow(&DB::document_row(&first, "payload")?)
        {
            fields.insert("relaxed_replay_checks".into(), json!([HASH]));
        }
        Ok(fields)
    }
}
