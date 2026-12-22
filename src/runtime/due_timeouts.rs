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
//!
//! Conditions with `condition_wait_input_order` don't need this. Their
//! outcome is decided over the inputs recorded before `TimerFired`.
use super::store::{SignalOrder, now};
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
const EARLY_UPDATE_SQL: &str = "SELECT id FROM workflow_updates WHERE workflow_run_id=$1 AND status='accepted' AND accepted_at<$2 ORDER BY id LIMIT 1";
/// When the latest update that arrived in time was applied.
const EARLY_APPLICATION_SQL: &str = "SELECT applied.recorded_at FROM workflow_updates u JOIN workflow_history_events applied ON applied.workflow_run_id=u.workflow_run_id AND applied.workflow_command_id=u.workflow_command_id WHERE u.workflow_run_id=$1 AND u.accepted_at<$2 AND applied.event_type='UpdateApplied' ORDER BY applied.sequence DESC LIMIT 1";
const FINISHED_TURNS: &str = "SELECT payload,leased_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' AND leased_at>$2";

/// Why a due timer waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Undecided {
    /// A signal or an update that arrived in time has no result yet.
    Input,
    /// An update that arrived in time was applied, and the workflow hasn't
    /// had a turn since.
    Evaluation,
}

/// What a completion found when it settled the run's due timers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Settled {
    /// No due timer waits any more, and none of them opened a workflow task.
    Clear,
    /// A timer fired and opened a workflow task.
    Fired,
    /// A timer waits for the run's next message.
    Input,
    /// A timer waits for a turn that evaluates an applied update.
    Evaluation,
}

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

    async fn due_timers(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<Vec<DB::Row>> {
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
    /// wait. `attempted` is the signal a completing task just tried: it and
    /// the ones before it aren't offered again.
    async fn undecided(tx: &mut Transaction<'_, DB>, timer: &DB::Row, attempted: Option<&str>) -> Result<Option<Undecided>> {
        let run_id = DB::string(timer, "workflow_run_id")?;
        let fire_at = DB::instant(timer, "fire_at")?;
        let Some(task) = Self::timer_task(tx, timer).await? else { return Ok(None) };
        let (signal, condition) = (task["signal_wait_id"].as_str(), task["condition_wait_id"].as_str());
        let selection = super::selections::selection(&task).and_then(|entry| entry["parallel_group_id"].as_str());
        if signal.is_none() && condition.is_none() && selection.is_none() {
            return Ok(None);
        }
        let mut signals = Vec::new();
        for row in Self::query(super::follow_up_census::RECEIVED_SIGNALS_SQL).bind(&run_id).fetch_all(&mut **tx).await? {
            if DB::optional_instant(&row, "received_at")?.is_some_and(|at| at < fire_at) {
                signals.push(row);
            }
        }
        let update = Self::query(EARLY_UPDATE_SQL).bind(&run_id).bind(DB::bind_time(fire_at)).fetch_optional(&mut **tx).await?.is_some();
        let applied = Self::query(EARLY_APPLICATION_SQL).bind(&run_id).bind(DB::bind_time(fire_at)).fetch_optional(&mut **tx).await?;
        if signals.is_empty() && !update && applied.is_none() {
            return Ok(None);
        }
        let waits = Self::waits(tx, &run_id).await?;
        if condition.and_then(|id| waits.condition_opening(id))
            .is_some_and(|opening| super::wait_timeouts::uses_condition_input_order(&opening.payload))
        {
            return Ok(None);
        }
        let takes = waits.takers(signal, condition, selection);
        let attempted = match attempted {
            Some(signal) => Self::signal_order(tx, &run_id, signal).await?,
            None => None,
        };
        for row in &signals {
            if attempted.as_ref().is_some_and(|attempted| !SignalOrder::read::<DB>(row).is_ok_and(|order| order.follows(attempted))) {
                continue;
            }
            if takes.signal(&DB::string(row, "signal_name")?, DB::optional_string(row, "signal_wait_id")?.as_deref()) {
                return Ok(Some(Undecided::Input));
            }
        }
        if !takes.condition {
            return Ok(None);
        }
        // A cancelled run's held updates never get a task (Server #2063).
        if update && !Self::updates_held(&mut **tx, &run_id).await? {
            return Ok(Some(Undecided::Input));
        }
        let Some(applied) = applied.map(|row| DB::optional_instant(&row, "recorded_at")).transpose()?.flatten() else { return Ok(None) };
        // An update's task runs its handler, not the workflow.
        for turn in Self::query(FINISHED_TURNS).bind(&run_id).bind(DB::bind_time(applied)).fetch_all(&mut **tx).await? {
            if !super::updates::carries_update(&DB::optional_document_row(&turn, "payload")?.unwrap_or(Value::Null)) {
                return Ok(None);
            }
        }
        Ok(Some(Undecided::Evaluation))
    }

    async fn open_workflow_task(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        Ok(Self::scalar(super::follow_up_census::OPEN_WORKFLOW_TASKS_SQL).bind(run_id).fetch_one(&mut **tx).await? != 0)
    }

    /// Fires a due timer, unless an input that arrived in time still has a
    /// workflow task to come. Returns whether it fired. Without such a task
    /// nothing would decide the wait, so the timer fires.
    pub(super) async fn settle_due_timer(tx: &mut Transaction<'_, DB>, timer: &DB::Row) -> Result<bool> {
        if Self::undecided(tx, timer, None).await?.is_some() {
            let run_id = DB::string(timer, "workflow_run_id")?;
            if Self::open_workflow_task(tx, &run_id).await? {
                return Ok(false);
            }
            let namespace = DB::string(timer, "run_namespace")?;
            if let Some(blocked) = Self::query(DB::RANGE_REPAIR_TASK_SQL).bind(&run_id).bind(&namespace).fetch_optional(&mut **tx).await? {
                if DB::optional_instant(&blocked, "updated_at")?.is_none_or(|at| at < DB::instant(timer, "fire_at").unwrap_or(at)) {
                    Self::offer_blocked_task(tx, &run_id, &blocked).await?;
                }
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
    pub(super) async fn settle_due_timers(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>, attempted: Option<&str>) -> Result<Settled> {
        let mut settled = Settled::Clear;
        for timer in Self::due_timers(tx, run_id, at).await? {
            if !Self::still_pending(tx, &timer).await? {
                continue;
            }
            match Self::undecided(tx, &timer, attempted).await? {
                Some(Undecided::Evaluation) => settled = Settled::Evaluation,
                Some(Undecided::Input) if settled == Settled::Clear => settled = Settled::Input,
                Some(Undecided::Input) => {}
                None => Self::fire_timer(tx, &timer, now()).await?,
            }
        }
        if Self::open_workflow_task(tx, run_id).await? {
            settled = Settled::Fired;
        }
        Ok(settled)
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
