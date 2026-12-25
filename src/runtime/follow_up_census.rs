//! Server #1683: a completed workflow task's follow-up reads as one
//! statement.
//!
//! After a workflow task completes and its run stays open, the completion
//! looks for follow-up work in this order: an accepted scope cancellation
//! request the task recorded (`scope_request_resume`), a stop receipt that
//! arrived while the task was leased (`resume_scope_activity_wait_after_claim`)
//! and the run's next message (`next_message_task`: its open workflow tasks,
//! then an accepted update, then a received signal). Each was its own round
//! trip under the writer lock, and almost every completion finds none of
//! them. [`Store::follow_up_census`] answers them all in one statement of
//! `EXISTS` and `COUNT` columns, each holding its read's own predicate.
//!
//! The census only decides whether a read can find anything. When the
//! census finds a scope request or a stop receipt, the completion takes the
//! original path, with its own reads, since those steps can write before
//! the message reads. When it finds neither, the message step uses the
//! census's open-task count, and reads an update or a signal only when the
//! census found one. Nothing is cached: the census is read in the
//! completion's own transaction, after its last write and before the
//! follow-up steps, where the reads ran.
//!
//! Whether a wait is open tells the completion if anything will continue the
//! run (Server #2225).
//!
//! Debug builds read every original statement again and panic if the census
//! disagrees.
use super::Result;
use super::backend::Backend;

/// The follow-up reads' predicates, in the order the completion runs them.
/// Each `$N` appears once, in ascending order, as MySQL's positional
/// placeholders need.
pub(super) const FOLLOW_UP_CENSUS_SQL: &str = "SELECT \
    CASE WHEN EXISTS (SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_task_id=$2 AND event_type='ScopeCancellationRequested') THEN 1 ELSE 0 END AS scope_requests,\
    CASE WHEN EXISTS (SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$3 AND event_type='ActivityCancellationAcknowledged') THEN 1 ELSE 0 END AS stop_receipts,\
    (SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$4 AND task_type='workflow' AND status IN ('ready','leased')) AS open_workflow_tasks,\
    CASE WHEN EXISTS (SELECT 1 FROM workflow_updates WHERE workflow_run_id=$5 AND status='accepted') THEN 1 ELSE 0 END AS accepted_updates,\
    CASE WHEN EXISTS (SELECT 1 FROM workflow_signal_records WHERE workflow_run_id=$6 AND status='received' AND closed_at IS NULL) THEN 1 ELSE 0 END AS received_signals,\
    CASE WHEN EXISTS (SELECT 1 FROM workflow_run_timers WHERE workflow_run_id=$7 AND status='pending' AND fire_at<=$8) THEN 1 ELSE 0 END AS overdue_timers,\
    CASE WHEN EXISTS (SELECT 1 FROM workflow_run_waits WHERE workflow_run_id=$9 AND status='open') THEN 1 ELSE 0 END AS open_waits";

/// The statements the census replaces, as the follow-up steps read them.
pub(super) const SCOPE_REQUESTS_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_task_id=$2 AND event_type='ScopeCancellationRequested' ORDER BY sequence";
pub(super) const STOP_RECEIPTS_SQL: &str = "SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCancellationAcknowledged' ORDER BY sequence DESC";
pub(super) const OPEN_WORKFLOW_TASKS_SQL: &str = "SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased')";
pub(super) const NEXT_UPDATE_SQL: &str = "SELECT id,workflow_command_id,command_sequence FROM workflow_updates WHERE workflow_run_id=$1 AND status='accepted' ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,accepted_at,created_at,id LIMIT 1";
pub(super) const OPEN_WAITS_SQL: &str = "SELECT wait_id FROM workflow_run_waits WHERE workflow_run_id=$1 AND status='open' LIMIT 1";
/// `nextEligibleSignal`: a run's received signals in PHP's order: command
/// sequence (unsequenced last), receipt time, then id.
pub(super) const RECEIVED_SIGNALS_SQL: &str = "SELECT id,signal_name,signal_wait_id,command_sequence,workflow_command_id,received_at,created_at FROM workflow_signal_records WHERE workflow_run_id=$1 AND status='received' AND closed_at IS NULL ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,received_at,id LIMIT 100";

/// What the follow-up reads would find for one completed task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FollowUpCensus {
    pub(super) scope_requests: bool,
    pub(super) stop_receipts: bool,
    pub(super) open_workflow_tasks: i64,
    pub(super) accepted_updates: bool,
    pub(super) received_signals: bool,
    /// A due timer hasn't fired yet (Server #2109).
    pub(super) overdue_timers: bool,
    /// A step, an update or a wait is open (Server #2225).
    pub(super) open_waits: bool,
}

/// What the message step may take from the census: the open-task count, and
/// whether an update or a signal read can find a row.
#[derive(Clone, Copy, Debug)]
pub(super) struct MessageCensus {
    pub(super) open_workflow_tasks: i64,
    pub(super) accepted_updates: bool,
    pub(super) received_signals: bool,
    pub(super) overdue_timers: bool,
}

impl FollowUpCensus {
    /// The message step's answers, when no earlier follow-up step can write
    /// first. `leased`: the task has a lease time, so its stop receipts are
    /// read; without one the receipt step reads nothing.
    pub(super) fn messages(&self, leased: bool) -> Option<MessageCensus> {
        (!self.scope_requests && !(leased && self.stop_receipts)).then_some(MessageCensus {
            open_workflow_tasks: self.open_workflow_tasks,
            accepted_updates: self.accepted_updates,
            received_signals: self.received_signals,
            overdue_timers: self.overdue_timers,
        })
    }
}

store_methods! {
    /// Every follow-up read for the completed `task_id` of `run_id` in one
    /// statement.
    pub(super) async fn follow_up_census(
        tx: &mut super::transaction::Transaction<'_, DB>, run_id: &str, task_id: &str,
    ) -> Result<FollowUpCensus> {
        let at = super::store::now();
        let row = Self::query(FOLLOW_UP_CENSUS_SQL)
            .bind(run_id).bind(task_id).bind(run_id).bind(run_id).bind(run_id).bind(run_id)
            .bind(run_id).bind(DB::bind_time(at)).bind(run_id)
            .fetch_one(&mut **tx).await?;
        let flag = |name: &str| DB::number(&row, name).map(|value| value != 0);
        let census = FollowUpCensus {
            scope_requests: flag("scope_requests")?,
            stop_receipts: flag("stop_receipts")?,
            open_workflow_tasks: DB::number(&row, "open_workflow_tasks")?,
            accepted_updates: flag("accepted_updates")?,
            received_signals: flag("received_signals")?,
            overdue_timers: flag("overdue_timers")?,
            open_waits: flag("open_waits")?,
        };
        if cfg!(debug_assertions) {
            let reads = Self::follow_up_reads(tx, run_id, task_id, at).await?;
            assert_eq!(census, reads, "Server #1683 follow-up census disagrees with the follow-up reads for task {task_id}");
        }
        Ok(census)
    }

    /// The reads the census replaces, each on its own as before. Neither
    /// counted nor observed: only the debug check reads them.
    async fn follow_up_reads(
        tx: &mut super::transaction::Transaction<'_, DB>, run_id: &str, task_id: &str, at: chrono::DateTime<chrono::Utc>,
    ) -> Result<FollowUpCensus> {
        fn shadow<DB: Backend>(sql: &'static str) -> sqlx::query::Query<'static, DB, DB::Arguments> {
            sqlx::query(sqlx::AssertSqlSafe(DB::statement(sql)))
        }
        Ok(FollowUpCensus {
            scope_requests: !shadow::<DB>(SCOPE_REQUESTS_SQL).bind(run_id).bind(task_id)
                .fetch_all(&mut **tx).await?.is_empty(),
            stop_receipts: !shadow::<DB>(STOP_RECEIPTS_SQL).bind(run_id).fetch_all(&mut **tx).await?.is_empty(),
            open_workflow_tasks: sqlx::query_scalar::<DB, i64>(sqlx::AssertSqlSafe(DB::statement(OPEN_WORKFLOW_TASKS_SQL)))
                .bind(run_id).fetch_one(&mut **tx).await?,
            accepted_updates: shadow::<DB>(NEXT_UPDATE_SQL).bind(run_id).fetch_optional(&mut **tx).await?.is_some(),
            received_signals: !shadow::<DB>(RECEIVED_SIGNALS_SQL).bind(run_id).fetch_all(&mut **tx).await?.is_empty(),
            overdue_timers: shadow::<DB>(super::due_timeouts::OVERDUE_TIMERS_SQL).bind(run_id).bind(DB::bind_time(at))
                .fetch_optional(&mut **tx).await?.is_some(),
            open_waits: shadow::<DB>(OPEN_WAITS_SQL).bind(run_id).fetch_optional(&mut **tx).await?.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::MySql;

    /// Whitespace-insensitive SQL with every bind position as `?`.
    fn normalized(sql: &str) -> String {
        let mut text = String::new();
        let mut chars = sql.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '$' && chars.peek().is_some_and(char::is_ascii_digit) {
                while chars.peek().is_some_and(char::is_ascii_digit) {
                    chars.next();
                }
                text.push('?');
            } else {
                text.push(c);
            }
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Each census column holds its read's `FROM` and `WHERE`, without the
    /// read's ordering or limit.
    #[test]
    fn census_columns_are_the_reads_predicates() {
        let census = normalized(FOLLOW_UP_CENSUS_SQL);
        for read in [SCOPE_REQUESTS_SQL, STOP_RECEIPTS_SQL, OPEN_WORKFLOW_TASKS_SQL, NEXT_UPDATE_SQL, RECEIVED_SIGNALS_SQL,
            super::super::due_timeouts::OVERDUE_TIMERS_SQL, OPEN_WAITS_SQL] {
            let read = normalized(read);
            let from = &read[read.find(" FROM ").expect("read names a table")..];
            let predicate = from.split(" ORDER BY ").next().unwrap().trim_end_matches(" LIMIT 1");
            assert!(census.contains(predicate), "census lacks\n{predicate}\nin\n{census}");
        }
        assert_eq!(census.matches("EXISTS (").count(), 6);
    }

    /// The authored-sequence statement's history gates hold the predicates
    /// of the reads they skip.
    #[test]
    fn authored_gates_are_the_history_reads_predicates() {
        use super::super::store::{AUTHORED_RUN_SQL, AUTHORED_SCOPES_SQL, AUTHORED_WAIT_SQL};
        let run = normalized(AUTHORED_RUN_SQL);
        for read in [AUTHORED_WAIT_SQL, AUTHORED_SCOPES_SQL] {
            let read = normalized(read);
            let from = &read[read.find(" FROM ").expect("read names a table")..];
            let predicate = from.split(" ORDER BY ").next().unwrap();
            assert!(run.contains(&format!("EXISTS (SELECT 1{predicate})")), "{predicate}\nin\n{run}");
        }
        let statement = MySql::statement(AUTHORED_RUN_SQL);
        assert_eq!(statement.matches('?').count(), 6);
        let positions: Vec<usize> = (1..=6).map(|n| AUTHORED_RUN_SQL.find(&format!("${n}")).unwrap()).collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{positions:?}");
    }

    #[test]
    fn mysql_census_positions_are_ordered_and_unique() {
        let statement = MySql::statement(FOLLOW_UP_CENSUS_SQL);
        assert_eq!(statement.matches('?').count(), 9);
        assert!(!statement.contains('$'), "{statement}");
        let positions: Vec<usize> = (1..=9).map(|n| FOLLOW_UP_CENSUS_SQL.find(&format!("${n}")).unwrap()).collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{positions:?}");
    }

    #[test]
    fn a_scope_request_or_stop_receipt_keeps_the_original_path() {
        let quiet = FollowUpCensus { open_workflow_tasks: 1, accepted_updates: true, ..Default::default() };
        let messages = quiet.messages(true).unwrap();
        assert_eq!((messages.open_workflow_tasks, messages.accepted_updates, messages.received_signals), (1, true, false));
        assert!(FollowUpCensus { scope_requests: true, ..quiet }.messages(true).is_none());
        assert!(FollowUpCensus { stop_receipts: true, ..quiet }.messages(true).is_none());
        // An unleased task reads no receipts, so a receipt changes nothing.
        assert!(FollowUpCensus { stop_receipts: true, ..quiet }.messages(false).is_some());
    }
}
