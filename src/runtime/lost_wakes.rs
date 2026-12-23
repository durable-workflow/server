//! Server #2063: wake-ups beside an update's task.
//!
//! An update's task runs the update's handler and completes the update. It
//! doesn't run the workflow past its wait. So a wake-up may share another
//! workflow task that is already open, but never an update's task.
//!
//! Servers before 3.75.0 did share it, and the wake-up was lost. The repair
//! pass repaired some of those runs from their summary, but a run has no
//! summary once its history holds an event the summary can't read, such as a
//! cancellation scope's. [`Store::recover_lost_wake`] therefore decides from
//! the run's tasks and history: an outcome that should have woken the
//! workflow was recorded after its last turn began, and no turn is open.
//! The turn it creates is then the last one, so it can't repeat itself.
use super::Result;
use super::store::now;
use super::transaction::Transaction;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::collections::VecDeque;

/// Runs that may have lost a wake-up: they wait, once had an update, and have
/// no open workflow task. Read once per [`SWEEP_INTERVAL_MINUTES`], through
/// the open-status index (server#1256).
pub(super) const CANDIDATES: &str = "SELECT r.id FROM workflow_runs r WHERE r.status='waiting' \
    AND EXISTS (SELECT 1 FROM workflow_updates u WHERE u.workflow_run_id=r.id) \
    AND NOT EXISTS (SELECT 1 FROM workflow_tasks t WHERE t.workflow_run_id=r.id AND t.task_type='workflow' AND t.status IN ('ready','leased'))";
/// Without `ORDER BY`: with it, SQLite walks every ready task of the database
/// in order of `available_at` instead of reading the run's own few.
const READY_TASKS: &str = "SELECT id,payload,available_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready'";
const WORKFLOW_TASKS: &str = "SELECT id,status,payload,leased_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' ORDER BY available_at,id";
pub(super) const OUTCOMES: &str = "SELECT id,event_type,payload,workflow_task_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 \
    AND event_type IN ('TimerFired','ActivityCompleted','ActivityFailed','ActivityTimedOut','ChildRunCompleted','ChildRunFailed',\
    'ChildRunCancelled','ChildRunTerminated','SelectionResolved','ConditionWaitSatisfied','UpdateApplied') ORDER BY sequence DESC LIMIT 200";
/// The latest of those, or of the stop receipts a held delivery waits for.
pub(super) const LATEST_OUTCOME: &str = "SELECT recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 \
    AND event_type IN ('TimerFired','ActivityCompleted','ActivityFailed','ActivityTimedOut','ChildRunCompleted','ChildRunFailed',\
    'ChildRunCancelled','ChildRunTerminated','SelectionResolved','ConditionWaitSatisfied','UpdateApplied','ActivityCancellationAcknowledged') \
    ORDER BY sequence DESC LIMIT 1";
/// Counts what can still wake the run.
const PENDING_WORK: &str = "SELECT \
    (SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased'))\
    +(SELECT COUNT(*) FROM workflow_run_timers WHERE workflow_run_id=$2 AND status='pending')\
    +(SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=$3 AND status IN ('pending','running'))\
    +(SELECT COUNT(*) FROM workflow_child_calls WHERE parent_workflow_run_id=$4 AND status IN ('scheduled','started'))\
    +(SELECT COUNT(*) FROM workflow_run_waits WHERE workflow_run_id=$5 AND status='open')";
const SWEEP_INTERVAL_MINUTES: i64 = 10;
/// Candidates checked per repair pass.
const SWEEP_BATCH: usize = 50;

/// The maintenance loop's walk over [`CANDIDATES`].
#[derive(Default)]
pub(super) struct Sweep {
    left: VecDeque<String>,
    next: Option<DateTime<Utc>>,
}

/// The run's workflow tasks that run workflow code.
struct Turns {
    /// Ready and leased ones, the earliest available first.
    open: Vec<String>,
    /// When the latest one was leased, and its id.
    last: Option<(DateTime<Utc>, String)>,
    /// An update's task is open.
    held: bool,
}

store_methods! {
    /// The run's first ready workflow task that runs workflow code, which a
    /// wake-up may share.
    pub(super) async fn ready_turn(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<String>> {
        let mut first = None;
        for row in Self::query(READY_TASKS).bind(run_id).fetch_all(&mut **tx).await? {
            if !super::updates::carries_update(&DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null)) {
                let task = (DB::optional_instant(&row, "available_at")?, DB::string(&row, "id")?);
                if first.as_ref().is_none_or(|first| task < *first) {
                    first = Some(task);
                }
            }
        }
        Ok(first.map(|(_, id)| id))
    }

    /// Whether a ready or leased workflow task runs workflow code.
    pub(super) async fn turn_open(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        for row in Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased')")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            if !super::updates::carries_update(&DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn turns(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Turns> {
        Self::turns_in(Self::query(WORKFLOW_TASKS).bind(run_id).fetch_all(&mut **tx).await?)
    }

    /// Whether a task that runs workflow code was leased at or after `since`.
    pub(super) async fn turn_since(executor: &mut DB::Connection, run_id: &str, since: Option<DateTime<Utc>>) -> Result<bool> {
        let turns = Self::turns_in(Self::query(WORKFLOW_TASKS).bind(run_id).fetch_all(executor).await?)?;
        Ok(turns.last.is_some_and(|(leased, _)| since.is_none_or(|since| leased >= since)))
    }

    fn turns_in(tasks: Vec<DB::Row>) -> Result<Turns> {
        let mut turns = Turns { open: Vec::new(), last: None, held: false };
        for row in tasks {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            let status = DB::string(&row, "status")?;
            let open = matches!(status.as_str(), "ready" | "leased");
            if super::updates::carries_update(&payload) {
                turns.held |= open;
                continue;
            }
            let id = DB::string(&row, "id")?;
            if let Some(leased) = DB::optional_instant(&row, "leased_at")?
                && turns.last.as_ref().is_none_or(|(last, _)| *last < leased)
            {
                turns.last = Some((leased, id.clone()));
            }
            if open {
                turns.open.push(id);
            }
        }
        Ok(turns)
    }

    /// The latest update applied since the workflow's last turn began, for a
    /// condition that turn left open.
    pub(super) async fn unevaluated_update(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<(String, &'static str)>> {
        let applied = Self::query("SELECT id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='UpdateApplied' ORDER BY sequence DESC LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?;
        let Some(applied) = applied else { return Ok(None) };
        let turns = Self::turns(tx, run_id).await?;
        let recorded = DB::optional_instant(&applied, "recorded_at")?;
        Ok(match (turns.last, recorded) {
            (Some((leased, _)), Some(recorded)) if turns.open.is_empty() && recorded >= leased => Some((DB::string(&applied, "id")?, "UpdateApplied")),
            _ => None,
        })
    }

    /// Whether an outcome recorded since the workflow's last turn began
    /// should have started another one.
    async fn wake_lost(tx: &mut Transaction<'_, DB>, run_id: &str, since: DateTime<Utc>, last_turn: &str) -> Result<bool> {
        for row in &Self::query(OUTCOMES).bind(run_id).fetch_all(&mut **tx).await? {
            if DB::optional_instant(row, "recorded_at")?.is_none_or(|at| at < since) {
                break;
            }
            let kind = DB::string(row, "event_type")?;
            let payload = DB::document_row(row, "payload")?;
            let own = DB::optional_string(row, "workflow_task_id")?.as_deref() == Some(last_turn);
            // The embedded engine ran the workflow in the update's own task, so
            // an imported run can have taken its turn there.
            let recorded_by_task = DB::optional_string(row, "workflow_task_id")?.is_some();
            let lost = match kind.as_str() {
                "UpdateApplied" => Self::waits(tx, run_id).await?.latest_open_condition().is_some()
                    && !Self::condition_opened_after(tx, run_id, &DB::string(row, "id")?).await?,
                // A turn that only confirmed its condition ends there. A worker
                // that named the input knew the outcome, and a group that is
                // still open waits for its other members.
                "ConditionWaitSatisfied" if recorded_by_task => payload["input_receipt_sequence"].is_null()
                    && Self::ends_history(tx, run_id, &DB::string(row, "id")?).await?
                    && Self::all_groups_closed(tx, run_id, &payload).await?,
                _ if own => false,
                "SelectionResolved" | "ConditionWaitSatisfied" => true,
                _ => {
                    let member = if kind.starts_with("Activity") { "activity" } else if kind.starts_with("Child") { "child" } else { "timer" };
                    let successful = matches!(kind.as_str(), "TimerFired" | "ActivityCompleted" | "ChildRunCompleted");
                    match super::selections::metadata(&payload, member) {
                        // The selection's own event says whether it resolved.
                        Ok(metadata) if super::selections::is_selection(&metadata) => false,
                        Ok(metadata) if super::selections::present(&metadata) => !(successful || super::all_groups::settles(&metadata))
                            || Self::all_groups_closed(tx, run_id, &metadata).await?,
                        Ok(_) => payload["timer_kind"].is_null(),
                        Err(_) => false,
                    }
                }
            };
            if lost {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the run has no open turn although an outcome since the last one
    /// should have started it.
    pub(super) async fn wake_was_lost(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        let turns = Self::turns(tx, run_id).await?;
        match turns.last.filter(|_| turns.open.is_empty() && !turns.held) {
            Some((since, last_turn)) => Self::wake_lost(tx, run_id, since, &last_turn).await,
            None => Ok(false),
        }
    }

    /// Whether the workflow opened a condition after the event, and so
    /// evaluated it with what the event changed.
    async fn condition_opened_after(tx: &mut Transaction<'_, DB>, run_id: &str, event_id: &str) -> Result<bool> {
        let latest = Self::query("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ConditionWaitOpened' \
            AND sequence>(SELECT sequence FROM workflow_history_events WHERE id=$2) ORDER BY sequence DESC LIMIT 1")
            .bind(run_id).bind(event_id).fetch_optional(&mut **tx).await?;
        Ok(latest.is_some())
    }

    /// Whether the workflow recorded no step after the event.
    async fn ends_history(tx: &mut Transaction<'_, DB>, run_id: &str, event_id: &str) -> Result<bool> {
        for row in Self::query("SELECT id,event_type FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 200")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            if DB::string(&row, "id")? == event_id {
                return Ok(true);
            }
            let kind = DB::string(&row, "event_type")?;
            // The input that met the condition is applied, and its timeout
            // cancelled, in the same turn.
            if !kind.starts_with("Update") && !matches!(kind.as_str(), "MessageCursorAdvanced" | "SignalApplied" | "TimerCancelled" | "RepairRequested") {
                return Ok(false);
            }
        }
        Ok(false)
    }

    /// Creates the workflow task a waiting run lost, and returns its id. For
    /// an operator's repair, a run that nothing can wake counts as well.
    pub(super) async fn recover_lost_wake(tx: &mut Transaction<'_, DB>, run: &DB::Row, repair: bool) -> Result<Option<String>> {
        let run_id = DB::string(run, "id")?;
        if DB::string(run, "status")? != "waiting" {
            return Ok(None);
        }
        let turns = Self::turns(tx, &run_id).await?;
        let Some((since, last_turn)) = turns.last.filter(|_| turns.open.is_empty() && !turns.held) else {
            return Ok(None);
        };
        if Self::resume_scope_activity_wait_after_claim(tx, &run_id, Some(since)).await? {
            return Self::ready_turn(tx, &run_id).await;
        }
        let lost = Self::wake_lost(tx, &run_id, since, &last_turn).await?
            || repair && Self::scalar(PENDING_WORK).bind(&run_id).bind(&run_id).bind(&run_id).bind(&run_id).bind(&run_id)
                .fetch_one(&mut **tx).await? == 0;
        if !lost {
            return Ok(None);
        }
        let task_id = Self::create_task_dispatched(tx, &run_id, &DB::string(run, "queue")?, "workflow", json!({}), false).await?;
        Self::query("UPDATE workflow_tasks SET repair_count=1 WHERE id=$1").bind(&task_id).execute(&mut **tx).await?;
        tx.summary_changed(&run_id);
        Ok(Some(task_id))
    }

    /// The runs the repair pass checks for a lost wake-up. The maintenance
    /// loop walks them in batches; an operator's pass takes all it asked for.
    pub(super) async fn lost_wake_candidates(&self, request: &super::repair_pass::PassRequest) -> Result<Vec<String>> {
        let listed = |rows: Vec<DB::Row>| rows.iter().map(|row| DB::string(row, "id")).collect::<Result<Vec<_>>>();
        if !request.respect_throttle {
            return Ok(listed(Self::query(CANDIDATES).fetch_all(&self.pool).await?)?.into_iter()
                .filter(|id| request.run_ids.is_empty() || request.run_ids.contains(id)).collect());
        }
        let at = now();
        let due = {
            let mut sweep = self.lost_wakes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let due = sweep.left.is_empty() && sweep.next.is_none_or(|next| at >= next);
            if due {
                sweep.next = Some(at + Duration::minutes(SWEEP_INTERVAL_MINUTES));
            }
            due
        };
        let found = if due { listed(Self::query(CANDIDATES).fetch_all(&self.pool).await?)? } else { Vec::new() };
        let mut sweep = self.lost_wakes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        sweep.left.extend(found);
        let batch = sweep.left.len().min(SWEEP_BATCH);
        Ok(sweep.left.drain(..batch).collect())
    }

    /// Reads, without the transition lock, whether the run is worth taking it
    /// for: an outcome is at least as recent as the workflow's last turn.
    async fn may_have_lost_wake(&self, run_id: &str) -> Result<bool> {
        let turns = Self::turns_in(Self::query(WORKFLOW_TASKS).bind(run_id).fetch_all(&self.pool).await?)?;
        let Some((since, _)) = turns.last.filter(|_| turns.open.is_empty() && !turns.held) else {
            return Ok(false);
        };
        let latest = Self::query(LATEST_OUTCOME).bind(run_id).fetch_optional(&self.pool).await?;
        Ok(match latest {
            Some(row) => DB::optional_instant(&row, "recorded_at")?.is_some_and(|at| at >= since),
            None => false,
        })
    }

    /// Recovers one candidate, within the pass's instance, connection and
    /// queue. Returns whether it created a task.
    pub(super) async fn recover_lost_wake_candidate(&self, run_id: &str, request: &super::repair_pass::PassRequest) -> Result<bool> {
        if !self.may_have_lost_wake(run_id).await? {
            return Ok(false);
        }
        let mut tx = self.begin().await?;
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(run_id).fetch_optional(&mut *tx).await?;
        let mut woken = false;
        if let Some(run) = run {
            let within = |field: &str, wanted: &Option<String>| -> Result<bool> {
                Ok(match wanted {
                    None => true,
                    Some(wanted) => DB::optional_string(&run, field)?.is_some_and(|value| wanted.split(',').any(|item| item.trim() == value)),
                })
            };
            if within("workflow_instance_id", &request.instance_id)? && within("connection", &request.connection)? && within("queue", &request.queue)?
                && let Some(task_id) = Self::recover_lost_wake(&mut tx, &run, false).await?
            {
                Self::project_run_summary(&mut tx, run_id).await?;
                Self::mark_dispatched(&mut tx, &task_id).await?;
                woken = true;
            }
        }
        tx.commit().await?;
        Ok(woken)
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
