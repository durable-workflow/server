//! Server #1683: a workflow-task claim's replay-feature probes as one
//! statement.
//!
//! Before it leases a workflow task, `task_eligibility` asks whether the run
//! holds anything the claiming worker cannot replay: workflow-turn tracking,
//! child, outcome and group turn inputs, a retained failure cause chain, an
//! SDK behavior flag activation, staged patch markers, an open turn's patch
//! decisions and authored local cancellation policies. Each probe was its
//! own round trip under the writer lock, and on MySQL each costs about as
//! much as the statement overhead it carries, whatever it finds. When a
//! claim needs two or more of them, [`Store::replay_census`] answers all of
//! them in one statement of `EXISTS` columns, each holding its probe's own
//! predicate. A probe that finds rows still runs its own read when the
//! decision depends on the rows' contents. Nothing is cached: the census is
//! read in the claim's own transaction, where the probes were read.
//!
//! Debug builds read every probe again and panic if the census disagrees.
use super::Result;
use super::backend::Backend;

/// What the eligibility probes would find for one run, in one transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReplayCensus {
    pub(super) turn_tracking: bool,
    pub(super) child_inputs: bool,
    pub(super) outcome_inputs: bool,
    pub(super) group_inputs: bool,
    pub(super) cause_chain: bool,
    pub(super) activation: bool,
    pub(super) patch_markers: bool,
    pub(super) open_turn: bool,
    pub(super) local_policies: bool,
}

/// A probe's answer: the census's when it was read, otherwise the probe's
/// own read. The read is only polled when there is no census.
pub(super) async fn censused(answer: Option<bool>, read: impl std::future::Future<Output = Result<bool>>) -> Result<bool> {
    match answer {
        Some(answer) => Ok(answer),
        None => read.await,
    }
}

store_methods! {
    /// Every eligibility probe for `run_id` in one statement. `last_sequence`
    /// is the run's `last_history_sequence`, the cutoff of the cause chain
    /// and activation probes; the others read through any sequence.
    ///
    /// The statement also returns the run's start payload (`Value::Null`
    /// without one), as [`started_payload`](Self::started_payload) reads it,
    /// so the claim's definition routing reads nothing more.
    pub(super) async fn replay_census(
        connection: &mut DB::Connection, run_id: &str, last_sequence: i64,
    ) -> Result<(ReplayCensus, serde_json::Value)> {
        let max = DB::HISTORY_SEQUENCE_MAX;
        let row = Self::query(DB::REPLAY_CENSUS_SQL)
            .bind(run_id).bind(run_id)
            .bind(run_id).bind(max).bind(max)
            .bind(run_id).bind(max).bind(max)
            .bind(run_id).bind(max).bind(run_id).bind(max).bind(max)
            .bind(run_id).bind(last_sequence)
            .bind(run_id).bind(last_sequence)
            .bind(run_id).bind(max)
            .bind(run_id)
            .bind(run_id)
            .bind(run_id)
            .fetch_one(&mut *connection).await?;
        let flag = |name: &str| DB::number(&row, name).map(|value| value != 0);
        let census = ReplayCensus {
            turn_tracking: flag("turn_tracking")?,
            child_inputs: flag("child_inputs")?,
            outcome_inputs: flag("outcome_inputs")?,
            group_inputs: flag("group_inputs")?,
            cause_chain: flag("cause_chain")?,
            activation: flag("activation")?,
            patch_markers: flag("patch_markers")?,
            open_turn: flag("open_turn")?,
            local_policies: flag("local_policies")?,
        };
        let started = match DB::optional_string(&row, "started_payload")? {
            Some(text) => serde_json::from_str(&text)?,
            None => serde_json::Value::Null,
        };
        if cfg!(debug_assertions) {
            let probes = Self::replay_probes(connection, run_id, last_sequence).await?;
            assert_eq!(census, probes, "Server #1683 replay census disagrees with the eligibility probes for run {run_id}");
            let read = sqlx::query(sqlx::AssertSqlSafe(DB::statement(super::run_describe::STARTED_PAYLOAD_SQL)))
                .bind(run_id).fetch_optional(&mut *connection).await?
                .map(|row| DB::document_row(&row, "payload")).transpose()?.unwrap_or(serde_json::Value::Null);
            assert_eq!(started, read, "Server #1683 replay census disagrees with the start payload for run {run_id}");
        }
        Ok((census, started))
    }

    /// The probes the census replaces, each read on its own as before.
    /// Neither counted nor observed: only the debug check reads them.
    async fn replay_probes(
        connection: &mut DB::Connection, run_id: &str, last_sequence: i64,
    ) -> Result<ReplayCensus> {
        fn shadow<DB: Backend>(sql: &'static str) -> sqlx::query::Query<'static, DB, DB::Arguments> {
            sqlx::query(sqlx::AssertSqlSafe(DB::statement(sql)))
        }
        let max = DB::HISTORY_SEQUENCE_MAX;
        Ok(ReplayCensus {
            turn_tracking: shadow::<DB>(DB::WORKFLOW_TURN_TRACKING_SQL).bind(run_id).bind(run_id)
                .fetch_optional(&mut *connection).await?.is_some(),
            child_inputs: shadow::<DB>(DB::PLAIN_CHILD_TURN_INPUT_SQL).bind(run_id).bind(max).bind(max)
                .fetch_optional(&mut *connection).await?.is_some(),
            outcome_inputs: shadow::<DB>(super::workflow_turns::OUTCOME_TURN_INPUT_SQL).bind(run_id).bind(max).bind(max)
                .fetch_optional(&mut *connection).await?.is_some(),
            group_inputs: shadow::<DB>(DB::GROUP_TURN_INPUT_SQL).bind(run_id).bind(max).bind(run_id).bind(max).bind(max)
                .fetch_optional(&mut *connection).await?.is_some(),
            cause_chain: shadow::<DB>(DB::FAILURE_CAUSE_READER_SQL).bind(run_id).bind(last_sequence)
                .fetch_optional(&mut *connection).await?.is_some(),
            activation: shadow::<DB>(super::run_snapshot::ACTIVATION_PROBE_SQL).bind(run_id).bind(last_sequence)
                .fetch_optional(&mut *connection).await?.is_some(),
            patch_markers: !shadow::<DB>(super::workflow_turns::STAGED_PATCH_MARKERS_SQL).bind(run_id).bind(max)
                .fetch_all(&mut *connection).await?.is_empty(),
            open_turn: shadow::<DB>(super::workflow_turns::OPEN_TURN_PATCH_STATES_SQL).bind(run_id)
                .fetch_optional(&mut *connection).await?.is_some(),
            local_policies: sqlx::query_scalar::<DB, i64>(sqlx::AssertSqlSafe(DB::statement(DB::LOCAL_POLICY_EXECUTIONS)))
                .bind(run_id).fetch_one(&mut *connection).await? != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::backend::Backend;
    use sqlx::{MySql, Postgres, Sqlite};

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

    /// The probe as the census must hold it: without its trailing `LIMIT 1`.
    fn predicate(probe: &str) -> String {
        let probe = normalized(probe);
        probe.strip_suffix(" LIMIT 1").unwrap_or(&probe).to_owned()
    }

    fn census_holds_every_probe<DB: Backend>() {
        let census = normalized(DB::REPLAY_CENSUS_SQL);
        for probe in [
            DB::WORKFLOW_TURN_TRACKING_SQL,
            DB::PLAIN_CHILD_TURN_INPUT_SQL,
            super::super::workflow_turns::OUTCOME_TURN_INPUT_SQL,
            DB::GROUP_TURN_INPUT_SQL,
            DB::FAILURE_CAUSE_READER_SQL,
            super::super::run_snapshot::ACTIVATION_PROBE_SQL,
            super::super::workflow_turns::STAGED_PATCH_MARKERS_SQL,
            super::super::workflow_turns::OPEN_TURN_PATCH_STATES_SQL,
            DB::LOCAL_POLICY_EXECUTIONS,
        ] {
            let predicate = predicate(probe);
            // A census column starts at its probe's first FROM, after the
            // probe's own select list.
            let body = &predicate[predicate.find(" FROM ").expect("probe reads a table")..];
            assert!(census.contains(body), "{}: census lacks probe\n{body}\nin\n{census}", std::any::type_name::<DB>());
        }
        assert_eq!(census.matches("EXISTS (").count(), 9);
    }

    #[test]
    fn census_columns_are_the_probes_predicates() {
        census_holds_every_probe::<Postgres>();
        census_holds_every_probe::<Sqlite>();
        census_holds_every_probe::<MySql>();
    }

    #[test]
    fn mysql_census_positions_are_ordered_and_unique() {
        let statement = MySql::statement(MySql::REPLAY_CENSUS_SQL);
        assert_eq!(statement.matches('?').count(), 22);
        assert!(!statement.contains("$1"), "{statement}");
        assert!(statement.contains("'$._server_workflow_turn_enrollment'"), "{statement}");
        assert!(statement.contains("'$.parallel_group_path[0]'"), "{statement}");
    }
}
