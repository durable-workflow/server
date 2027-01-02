//! The workflow tasks of a run that a wake-up can share.
//!
//! Every workflow task shows the worker everything recorded before it was
//! handed out. So a wake-up needs no task of its own while another workflow
//! task is ready. One made for an update is the exception: it may wait for a
//! worker that has the update's handler (Server #2063). A local activity's
//! retry is another until it is due, or the wake-up would wait for the whole
//! pause.
use super::Result;
use super::transaction::Transaction;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// Without `ORDER BY`: with it, SQLite walks every ready task of the database
/// in order of `available_at` instead of reading the run's own few.
const READY_TASKS: &str = "SELECT id,payload,available_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready'";
const OPEN_TASKS: &str = "SELECT status,payload,available_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased')";
/// Counts what can still wake the run.
const PENDING_WORK: &str = "SELECT \
    (SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased'))\
    +(SELECT COUNT(*) FROM workflow_run_timers WHERE workflow_run_id=$2 AND status='pending')\
    +(SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=$3 AND status IN ('pending','running'))\
    +(SELECT COUNT(*) FROM workflow_child_calls WHERE parent_workflow_run_id=$4 AND status IN ('scheduled','started'))\
    +(SELECT COUNT(*) FROM workflow_run_waits WHERE workflow_run_id=$5 AND status='open')";

/// The run's workflow tasks.
struct Turns {
    /// Whether one is ready or leased.
    open: bool,
    /// When the latest one was leased.
    last: Option<DateTime<Utc>>,
}

store_methods! {
    /// The run's first ready workflow task that a wake-up may share.
    pub(super) async fn ready_turn(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<String>> {
        let mut first = None;
        for row in Self::query(READY_TASKS).bind(run_id).fetch_all(&mut **tx).await? {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if !super::updates::carries_update(&payload) && !Self::paused_retry(&row, &payload)? {
                let task = (DB::optional_instant(&row, "available_at")?, DB::string(&row, "id")?);
                if first.as_ref().is_none_or(|first| task < *first) {
                    first = Some(task);
                }
            }
        }
        Ok(first.map(|(_, id)| id))
    }

    /// Whether a workflow task is open that a wake-up needn't add to. One made
    /// for an update waits for a worker with its handler, so it doesn't count
    /// until such a worker has it.
    pub(super) async fn turn_open(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        for row in Self::query(OPEN_TASKS).bind(run_id).fetch_all(&mut **tx).await? {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if DB::string(&row, "status")? == "leased"
                || !super::updates::carries_update(&payload) && !Self::paused_retry(&row, &payload)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a workflow task is open that the run's next message can share.
    pub(super) async fn message_turn_open(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        for row in Self::query(OPEN_TASKS).bind(run_id).fetch_all(&mut **tx).await? {
            if DB::string(&row, "status")? == "leased"
                || !Self::paused_retry(&row, &DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a workflow task was leased at or after `since`.
    pub(super) async fn turn_since(executor: &mut DB::Connection, run_id: &str, since: Option<DateTime<Utc>>) -> Result<bool> {
        let turns = Self::turns(executor, run_id).await?;
        Ok(turns.last.is_some_and(|leased| since.is_none_or(|since| leased >= since)))
    }

    async fn turns(executor: &mut DB::Connection, run_id: &str) -> Result<Turns> {
        let mut turns = Turns { open: false, last: None };
        for row in Self::query("SELECT status,leased_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow'")
            .bind(run_id).fetch_all(executor).await?
        {
            turns.open |= matches!(DB::string(&row, "status")?.as_str(), "ready" | "leased");
            turns.last = turns.last.max(DB::optional_instant(&row, "leased_at")?);
        }
        Ok(turns)
    }

    /// Creates a workflow task for a waiting run that has none, and returns
    /// its id: when the steps that a cancellation waits for have all stopped,
    /// and, for an operator's repair of an `idle` run, when nothing is left
    /// that could wake it.
    pub(super) async fn recover_turn(tx: &mut Transaction<'_, DB>, run: &DB::Row, idle: bool) -> Result<Option<String>> {
        let run_id = DB::string(run, "id")?;
        if DB::string(run, "status")? != "waiting" {
            return Ok(None);
        }
        let turns = Self::turns(tx, &run_id).await?;
        let Some(since) = turns.last.filter(|_| !turns.open) else { return Ok(None) };
        if Self::resume_scope_activity_wait_after_claim(tx, &run_id, Some(since)).await? {
            return Self::ready_turn(tx, &run_id).await;
        }
        if !idle || Self::scalar(PENDING_WORK).bind(&run_id).bind(&run_id).bind(&run_id).bind(&run_id).bind(&run_id)
            .fetch_one(&mut **tx).await? != 0
        {
            return Ok(None);
        }
        let task_id = Self::create_task_dispatched(tx, &run_id, &DB::string(run, "queue")?, "workflow", json!({super::claims::IDLE_REPAIR: true}), false).await?;
        Self::query("UPDATE workflow_tasks SET repair_count=1 WHERE id=$1").bind(&task_id).execute(&mut **tx).await?;
        tx.summary_changed(&run_id);
        Ok(Some(task_id))
    }
}

#[cfg(test)]
mod plan_tests {
    use super::super::store::Store;
    use super::*;

    #[tokio::test]
    async fn the_ready_turn_of_a_run_is_read_through_the_runs_own_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::<sqlx::Sqlite>::new(super::super::sqlite::open(directory.path().join("ready.sqlite").to_str().unwrap()).await.unwrap());
        let mut tx = store.begin().await.unwrap();
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {READY_TASKS}")))
            .bind("run").fetch_all(&mut *tx).await.unwrap();
        assert!(plan.iter().any(|step| step.3.contains("dw_workflow_tasks_run_fence (workflow_run_id=? AND task_type=? AND status=?)")), "{plan:?}");
        sqlx::query("PRAGMA defer_foreign_keys=ON").execute(&mut *tx).await.unwrap();
        for (id, status, payload, at) in [
            ("a", "ready", "{}", "2026-12-22 10:00:02"),
            ("c", "ready", "{}", "2026-12-22 10:00:01"),
            ("b", "ready", "{}", "2026-12-22 10:00:01"),
            ("d", "completed", "{}", "2026-12-22 10:00:00"),
        ] {
            sqlx::query("INSERT INTO workflow_tasks(id,workflow_run_id,namespace,task_type,status,payload,connection,queue,available_at) VALUES (?,'run','default','workflow',?,?,'database','q',?)")
                .bind(id).bind(status).bind(payload).bind(at).execute(&mut *tx).await.unwrap();
        }
        assert_eq!(Store::ready_turn(&mut tx, "run").await.unwrap().as_deref(), Some("b"));
        tx.rollback().await.unwrap();
        store.close().await;
    }
}
