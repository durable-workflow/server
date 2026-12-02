//! Experimental writer fence for workflow-local transitions on SQL backends.
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

use serde_json::{Value, json};
use sqlx::Pool;
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore};

use super::{Result, backend::Backend, transaction::Transaction};

pub(super) struct Scope {
    pub(super) run_id: String,
    _slot: OwnedSemaphorePermit,
    _process_fence: OwnedRwLockReadGuard<()>,
}

pub(super) struct TransitionQueueGuard {
    pub(super) _queue: OwnedMutexGuard<()>,
    pub(super) _process_fence: Option<OwnedRwLockWriteGuard<()>>,
}

pub(super) struct ScopedTransitions {
    pub(super) process_fence: Arc<RwLock<()>>,
    slots: Arc<Semaphore>,
    pub(super) continuations: AtomicU64,
    pub(super) local_completions: AtomicU64,
}

impl ScopedTransitions {
    pub(super) fn new() -> Self {
        Self { process_fence: Arc::default(), slots: Arc::new(Semaphore::new(2)),
            continuations: AtomicU64::new(0), local_completions: AtomicU64::new(0) }
    }

    pub(super) fn metrics(&self) -> Value {
        json!({"activity_continuations_committed":self.continuations.load(Ordering::Relaxed),
            "local_completions_committed":self.local_completions.load(Ordering::Relaxed)})
    }
}

pub(super) fn configured<DB: Backend>(pool: &Pool<DB>) -> Option<Arc<ScopedTransitions>> {
    let enabled = matches!(std::env::var("DW_NATIVE_INSTANCE_TRANSITIONS").as_deref(), Ok("1" | "true"));
    // Two scoped writers share the plane and leave the remaining connection
    // for reads and carrier admission. Exclusive writers queue before borrowing.
    (enabled && DB::NAME != "SQLite" && pool.options().get_max_connections() >= 3)
        .then(|| Arc::new(ScopedTransitions::new()))
}

pub(super) fn remote_commands(commands: &[Value]) -> bool {
    commands.iter().all(|command| {
        matches!(command["type"].as_str(), Some("schedule_activity" | "complete_workflow"))
            && ["worker_session", "cancellation_policy", "parallel_group_path", "cancellation_scope_id"]
                .iter().all(|field| command[*field].is_null())
    })
}

pub(super) fn ordinary_local_completion(body: &Value) -> bool {
    ["activity_poll", "workflow_poll", "continuation_tail", "selection_handle", super::condition_resolution_clock::CONFIRMATION]
        .iter().all(|field| body[*field].is_null())
        && super::message_streams::Completion::of(body).is_empty()
        && body["commands"].as_array().is_some_and(|commands| {
            commands.iter().any(|command| command["type"] == super::local_activities::COMMAND)
                && commands.iter().any(|command| command["type"] == "complete_workflow")
                && commands.iter().all(|command| {
                    matches!(command["type"].as_str(), Some(super::local_activities::COMMAND | "complete_workflow"))
                        && ["parallel_group_path", "cancellation_scope_id"].iter().all(|field| command[*field].is_null())
                })
        })
}

store_methods! {
    pub(super) async fn begin_scoped_task(&self, task_id: &str, worker: &str, kind: &str) -> Result<Option<Transaction<'static, DB>>> {
        let Some(scoped) = &self.scoped_transitions else {
            return Ok(None);
        };
        let until = tokio::time::Instant::now() + super::store::TRANSITION_QUEUE_DEADLINE;
        let slot = tokio::time::timeout_at(until, scoped.slots.clone().acquire_owned())
            .await.map_err(|_| super::RuntimeError::TransitionQueueTimeout)?
            .expect("runtime transition semaphore stays open");
        let process_fence = tokio::time::timeout_at(until, scoped.process_fence.clone().read_owned())
            .await.map_err(|_| super::RuntimeError::TransitionQueueTimeout)?;
        const TARGET: &str = "SELECT t.lease_owner,t.workflow_run_id,r.workflow_instance_id FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1 AND t.namespace=$2 AND t.task_type=$3 AND r.namespace=$4 AND t.lease_owner=$5 AND t.status='leased'";
        let Some(target) = Self::query(TARGET).bind(task_id).bind(self.namespace.as_ref()).bind(kind).bind(self.namespace.as_ref())
            .bind(worker).fetch_optional(&self.pool).await? else {
                return Ok(None);
            };
        if DB::optional_string(&target, "lease_owner")?.as_deref() != Some(worker) {
            return Ok(None);
        }
        let run_id = DB::string(&target, "workflow_run_id")?;
        let instance = DB::string(&target, "workflow_instance_id")?;
        let Some(mut inner) = DB::begin_shared(&self.pool).await? else {
            return Ok(None);
        };
        // The worker slot and poll receipt namespace are shared by a worker's
        // own claims, including claims for otherwise independent instances.
        let registration = Self::query("SELECT namespace,worker_id FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2 FOR UPDATE")
            .bind(self.namespace.as_ref()).bind(worker).fetch_optional(&mut *inner).await?;
        let Some(registration) = registration else {
            inner.rollback().await?;
            return Ok(None);
        };
        if DB::string(&registration, "worker_id")? != worker || DB::string(&registration, "namespace")? != self.namespace.as_ref() {
            inner.rollback().await?;
            return Ok(None);
        }
        let locked = Self::query("SELECT id,current_run_id,namespace FROM workflow_instances WHERE id=$1 AND namespace=$2 FOR UPDATE")
            .bind(&instance).bind(self.namespace.as_ref()).fetch_optional(&mut *inner).await?;
        let Some(locked) = locked else {
            inner.rollback().await?;
            return Ok(None);
        };
        if DB::string(&locked, "id")? != instance || DB::string(&locked, "namespace")? != self.namespace.as_ref()
            || DB::optional_string(&locked, "current_run_id")?.as_deref() != Some(run_id.as_str()) {
            inner.rollback().await?;
            return Ok(None);
        }
        // All reads used to choose a transition come after the worker and
        // instance locks, including MySQL's first nonlocking snapshot.
        let eligible = Self::query("SELECT t.id,t.namespace,t.lease_owner,r.id AS run_id,r.workflow_instance_id FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1 AND t.task_type=$2 AND t.status='leased' AND r.id=$3 AND r.status IN ('pending','running','waiting') AND r.import_source IS NULL AND r.cancellation_request_command_id IS NULL AND r.run_deadline_at IS NULL AND r.execution_deadline_at IS NULL AND NOT EXISTS (SELECT 1 FROM workflow_links WHERE parent_workflow_instance_id=$4) AND NOT EXISTS (SELECT 1 FROM workflow_links WHERE child_workflow_instance_id=$5)")
            .bind(task_id).bind(kind).bind(&run_id).bind(&instance).bind(&instance).fetch_optional(&mut *inner).await?;
        let Some(eligible) = eligible else {
            inner.rollback().await?;
            return Ok(None);
        };
        if DB::string(&eligible, "id")? != task_id || DB::string(&eligible, "namespace")? != self.namespace.as_ref()
            || DB::string(&eligible, "run_id")? != run_id || DB::string(&eligible, "workflow_instance_id")? != instance
            || DB::optional_string(&eligible, "lease_owner")?.as_deref() != Some(worker) {
            inner.rollback().await?;
            return Ok(None);
        }
        let mut transaction = Transaction::new(inner, self.history_budget, None, Some(self.history_wakes.clone()));
        transaction.scope = Some(Scope { run_id, _slot: slot, _process_fence: process_fence });
        Ok(Some(transaction))
    }
}

#[cfg(test)]
store_methods! {
    pub(super) async fn qualify_instance_transition_fence(&self) {
        use crate::codec::{Value as Payload, ValueCodec};
        use serde_json::json;
        use std::time::Duration;

        let mut scoped = self.in_namespace(&self.namespace);
        scoped.scoped_transitions = Some(Arc::new(ScopedTransitions::new()));
        let input = ValueCodec::new().unwrap().encode(&Payload::Array(vec![])).unwrap();
        let mut cases = Vec::new();
        for worker in ["scoped-first", "scoped-second"] {
            scoped.register(json!({"worker_id":worker,"task_queue":worker,"runtime":"php",
                "supported_workflow_types":["echo"],"supported_activity_types":[]}), &Default::default(), Some("1.20"))
                .await.unwrap();
            let started = scoped.start(json!({"workflow_id":worker,"workflow_type":"echo","task_queue":worker,
                "input":{"codec":"avro","blob":input}}), Default::default(), None, None).await.unwrap();
            let poll = scoped.poll(json!({"worker_id":worker,"task_queue":worker,"timeout_seconds":0}), "workflow", "1.20")
                .await.unwrap();
            cases.push((worker, started["run_id"].as_str().unwrap().to_owned(), poll["task"]["task_id"].as_str().unwrap().to_owned()));
        }
        let (owner_a, run_a, task_a) = &cases[0];
        let (owner_b, run_b, task_b) = &cases[1];
        let mut first = scoped.begin_scoped_task(task_a, owner_a, "workflow").await.unwrap().unwrap();
        Self::query("UPDATE workflow_runs SET closed_reason='discarded' WHERE id=$1").bind(run_a)
            .execute(&mut *first).await.unwrap();
        assert!(matches!(first.require_scoped_run(run_b), Err(super::RuntimeError::RequiresExclusiveTransition)));
        let commit_gate = Arc::new(super::commit_handoff_tests::CommitGate::default());
        first.commit_gate = Some(commit_gate.clone());
        let mut interrupted_commit = Box::pin(first.commit());
        tokio::select! {
            result = &mut interrupted_commit => panic!("scoped commit passed its gate: {}", result.is_ok()),
            _ = commit_gate.entered.notified() => {}
        }

        let mut second = tokio::time::timeout(Duration::from_secs(3), scoped.begin_scoped_task(task_b, owner_b, "workflow"))
            .await.expect("an independent workflow uses a second connection").unwrap().unwrap();
        Self::query("UPDATE workflow_runs SET closed_reason='committed' WHERE id=$1").bind(run_b)
            .execute(&mut *second).await.unwrap();
        second.commit().await.unwrap();

        // Use an independent connection that does not lock the worker. A
        // missing instance lock would let this writer pass immediately.
        let mut other_worker = DB::begin_shared(&scoped.pool).await.unwrap().unwrap();
        let mut instance = Box::pin(Self::query("SELECT id FROM workflow_instances WHERE id=$1 FOR UPDATE")
            .bind(*owner_a).fetch_one(&mut *other_worker));
        assert!(tokio::time::timeout(Duration::from_millis(150), instance.as_mut()).await.is_err(),
            "an independent worker must wait for the same instance");
        drop(interrupted_commit);
        instance.await.unwrap();
        other_worker.rollback().await.unwrap();

        let first = scoped.begin_scoped_task(task_a, owner_a, "workflow").await.unwrap().unwrap();
        let mut same = Box::pin(scoped.begin_scoped_task(task_a, owner_a, "workflow"));
        assert!(tokio::time::timeout(Duration::from_millis(150), same.as_mut()).await.is_err(),
            "an overlapping attempt cannot pass the worker fence");
        first.rollback().await.unwrap();
        let resumed = same.await.unwrap().unwrap();
        let mut exclusive = Box::pin(DB::begin(&scoped.pool));
        assert!(tokio::time::timeout(Duration::from_millis(150), exclusive.as_mut()).await.is_err(),
            "a writer on a separate connection shares the same database fence");
        resumed.commit().await.unwrap();
        let mut exclusive = exclusive.await.unwrap();
        let read = |id| Self::query("SELECT closed_reason FROM workflow_runs WHERE id=$1").bind(id);
        let a = read(run_a).fetch_one(&mut *exclusive).await.unwrap();
        let b = read(run_b).fetch_one(&mut *exclusive).await.unwrap();
        assert_eq!(DB::optional_string(&a, "closed_reason").unwrap(), None);
        assert_eq!(DB::optional_string(&b, "closed_reason").unwrap().as_deref(), Some("committed"));
        exclusive.rollback().await.unwrap();
    }
}
