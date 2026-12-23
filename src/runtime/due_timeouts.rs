//! Server #2109: a time limit and the inputs that arrived before it.
//!
//! A signal or an update that a wait could take is only input. Whether it
//! ends the wait is decided by the workflow's code, on the next workflow
//! task. While no worker runs, that task waits, and the wait's time limit can
//! pass meanwhile. The timer's `TimerFired` would then come before the
//! workflow has seen an input that arrived in time, and every SDK takes its
//! timeout path on such a history.
//!
//! So a due timer waits while an input that was recorded before its due time
//! still has a workflow task to come. If the wait is still open after that
//! task, the timer fires in the task's own completion. An input recorded at
//! or after the due time never overtakes the timer: accepting it fires the
//! timer first, or leaves the input behind a timer that waits.
//!
//! A run whose only workflow task is blocked keeps its timer waiting too, or
//! a repair would find the time limit over. The due time used to give such a
//! run another turn, and still does: its blocked task is offered once more.
use super::store::now;
use super::transaction::Transaction;
use super::{Result, RuntimeError};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const RUN_DUE: &str = "SELECT t.*,r.queue,r.namespace AS run_namespace FROM workflow_run_timers t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.workflow_run_id=$1 AND t.status='pending' AND t.fire_at<=$2 AND r.status IN ('running','waiting') ORDER BY t.fire_at,t.id";
/// Whether a run has a due timer that hasn't fired. The follow-up census
/// holds the same predicate.
pub(super) const OVERDUE_TIMERS_SQL: &str = "SELECT id FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' AND fire_at<=$2 ORDER BY id LIMIT 1";
/// An applied one first: it is certain to get its answer.
const EARLY_UPDATE_SQL: &str = "SELECT id,applied_at FROM workflow_updates WHERE workflow_run_id=$1 AND status='accepted' AND accepted_at<$2 ORDER BY CASE WHEN applied_at IS NULL THEN 1 ELSE 0 END,id LIMIT 1";
/// A signal that the run's open workflow task has applied.
const EARLY_APPLIED_SIGNAL_SQL: &str = "SELECT s.id FROM workflow_tasks t JOIN workflow_history_events e ON e.workflow_task_id=t.id AND e.workflow_run_id=t.workflow_run_id AND e.event_type='SignalApplied' JOIN workflow_signal_records s ON s.workflow_command_id=e.workflow_command_id AND s.workflow_run_id=t.workflow_run_id WHERE t.workflow_run_id=$1 AND t.task_type='workflow' AND t.status IN ('ready','leased') AND s.received_at<$2 LIMIT 1";

/// Timers this process found waiting. The maintenance loop skips them for a
/// while, so that they neither take the transition lock on each tick nor
/// crowd out other due timers. The completion that decides a wait fires its
/// timer itself. Looking again only covers what isn't a completion.
#[derive(Default)]
pub(super) struct Waiting(HashMap<String, (Instant, Instant)>);

impl Waiting {
    const FIRST: Duration = Duration::from_secs(1);
    const LONGEST: Duration = Duration::from_secs(300);

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn skips(&self, timer_id: &str, at: Instant) -> bool {
        self.0.get(timer_id).is_some_and(|(_, next)| *next > at)
    }

    /// Looks again after a quarter of the time the timer has waited here.
    pub(super) fn wait(&mut self, timer_id: &str, at: Instant) {
        let since = self.0.get(timer_id).map_or(at, |(since, _)| *since);
        let pause = (at.saturating_duration_since(since) / 4).clamp(Self::FIRST, Self::LONGEST);
        self.0.insert(timer_id.to_owned(), (since, at + pause));
    }

    pub(super) fn retain(&mut self, due: &[String]) {
        let due: std::collections::HashSet<&str> = due.iter().map(String::as_str).collect();
        self.0.retain(|timer, _| due.contains(timer.as_str()));
    }
}

store_methods! {
    pub(super) async fn has_overdue_timer(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<bool> {
        Ok(Self::query(OVERDUE_TIMERS_SQL).bind(run_id).bind(DB::bind_time(at)).fetch_optional(&mut **tx).await?.is_some())
    }

    pub(super) async fn due_timers(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<Vec<DB::Row>> {
        let due = Self::query(RUN_DUE).bind(run_id).bind(DB::bind_time(at)).fetch_all(&mut **tx).await?;
        if due.is_empty() {
            return Ok(due);
        }
        match Self::active_run(tx, run_id).await {
            Ok(_) => {}
            // The run's expired cancellation closes it, and no timer fires.
            Err(RuntimeError::Refused { reason: "cancellation_deadline_expired", .. }) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let mut ready = Vec::with_capacity(due.len());
        for timer in due {
            #[cfg(debug_assertions)]
            if super::timer_holds::held(&DB::string(&timer, "id")?) {
                continue;
            }
            // Without its task, a timer is the maintenance loop's to report.
            if Self::timer_task(tx, &timer).await?.is_some() {
                ready.push(timer);
            }
        }
        Ok(ready)
    }

    async fn timer_task(tx: &mut Transaction<'_, DB>, timer: &DB::Row) -> Result<Option<Value>> {
        Self::query(DB::TIMER_TASK_SQL)
            .bind(DB::string(timer, "workflow_run_id")?).bind(DB::string(timer, "id")?).bind(DB::string(timer, "run_namespace")?)
            .fetch_optional(&mut **tx).await?
            .map(|task| DB::document_row(&task, "payload")).transpose()
    }

    /// Whether an input recorded before `timer` was due can still end its
    /// wait: one that waits for a task, or one that the run's open task has
    /// applied, since only its completion says what the workflow made of it.
    async fn undecided(tx: &mut Transaction<'_, DB>, timer: &DB::Row) -> Result<bool> {
        let run_id = DB::string(timer, "workflow_run_id")?;
        let fire_at = DB::instant(timer, "fire_at")?;
        let Some(task) = Self::timer_task(tx, timer).await? else { return Ok(false) };
        let (signal, condition) = (task["signal_wait_id"].as_str(), task["condition_wait_id"].as_str());
        let selection = super::selections::selection(&task).and_then(|entry| entry["parallel_group_id"].as_str());
        if signal.is_none() && condition.is_none() && selection.is_none() {
            return Ok(false);
        }
        let mut signals = Vec::new();
        for row in Self::query(super::follow_up_census::RECEIVED_SIGNALS_SQL).bind(&run_id).fetch_all(&mut **tx).await? {
            if DB::optional_instant(&row, "received_at")?.is_some_and(|at| at < fire_at) {
                signals.push(row);
            }
        }
        let update = Self::query(EARLY_UPDATE_SQL).bind(&run_id).bind(DB::bind_time(fire_at)).fetch_optional(&mut **tx).await?;
        let applied = Self::query(EARLY_APPLIED_SIGNAL_SQL).bind(&run_id).bind(DB::bind_time(fire_at)).fetch_optional(&mut **tx).await?;
        if signals.is_empty() && update.is_none() && applied.is_none() {
            return Ok(false);
        }
        let waits = Self::waits(tx, &run_id).await?;
        let takes = waits.takers(signal, condition, selection);
        for row in &signals {
            if takes.signal(&DB::string(row, "signal_name")?, DB::optional_string(row, "signal_wait_id")?.as_deref()) {
                return Ok(true);
            }
        }
        if !takes.condition {
            return Ok(false);
        }
        Ok(match update {
            _ if applied.is_some() => true,
            Some(update) if DB::optional_instant(&update, "applied_at")?.is_some() => true,
            // A cancelled run's held updates never get a task (Server #2063).
            Some(_) => !Self::updates_held(&mut **tx, &run_id).await?,
            None => false,
        })
    }

    async fn open_workflow_task(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        Ok(Self::scalar(super::follow_up_census::OPEN_WORKFLOW_TASKS_SQL).bind(run_id).fetch_one(&mut **tx).await? != 0)
    }

    /// Fires a due timer, unless an input that arrived in time still has a
    /// workflow task to come. Returns whether it fired. Without such a task
    /// nothing would decide the wait, so the timer fires.
    pub(super) async fn settle_due_timer(tx: &mut Transaction<'_, DB>, timer: &DB::Row) -> Result<bool> {
        if Self::undecided(tx, timer).await? {
            let run_id = DB::string(timer, "workflow_run_id")?;
            if Self::open_workflow_task(tx, &run_id).await? {
                return Ok(false);
            }
        }
        Self::fire_timer(tx, timer, now()).await?;
        Ok(true)
    }

    /// Before a signal or an update is recorded at `at`: every timer due by
    /// then fires, so the input can't end a wait whose time limit was over.
    pub(super) async fn settle_timers_before(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<()> {
        for timer in Self::due_timers(tx, run_id, at).await? {
            if Self::still_pending(tx, &timer).await? {
                Box::pin(Self::settle_due_timer(tx, &timer)).await?;
            }
        }
        Ok(())
    }

    /// A timer that fired may have cancelled others of its selection.
    async fn still_pending(tx: &mut Transaction<'_, DB>, timer: &DB::Row) -> Result<bool> {
        Ok(Self::scalar("SELECT COUNT(*) FROM workflow_run_timers WHERE id=$1 AND status='pending'")
            .bind(DB::string(timer, "id")?).fetch_one(&mut **tx).await? != 0)
    }

    /// When a run without an open workflow task chooses its next message:
    /// each due timer whose wait nothing can decide any more fires now.
    /// Returns whether one of them opened a workflow task.
    pub(super) async fn settle_due_timers(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<bool> {
        for timer in Self::due_timers(tx, run_id, at).await? {
            if Self::still_pending(tx, &timer).await? && !Self::undecided(tx, &timer).await? {
                Self::fire_timer(tx, &timer, now()).await?;
            }
        }
        Self::open_workflow_task(tx, run_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_timer_is_looked_at_less_and_less_often() {
        let start = Instant::now();
        let mut waiting = Waiting::default();
        waiting.wait("timer", start);
        assert!(waiting.skips("timer", start));
        assert!(!waiting.skips("timer", start + Waiting::FIRST));
        assert!(!waiting.skips("other", start));
        waiting.wait("timer", start + Duration::from_secs(400));
        assert!(waiting.skips("timer", start + Duration::from_secs(499)));
        assert!(!waiting.skips("timer", start + Duration::from_secs(500)));
        waiting.wait("timer", start + Duration::from_secs(86_400));
        assert!(!waiting.skips("timer", start + Duration::from_secs(86_400) + Waiting::LONGEST));
        waiting.retain(&["other".to_owned()]);
        assert_eq!(waiting.len(), 0);
    }
}
