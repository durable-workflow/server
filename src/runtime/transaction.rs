//! Commit derived run summaries after all authoritative mutations in a transition.
use super::{Result, backend::Backend, store::{Store, TransitionPermit}};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::{
    collections::BTreeMap,
    ops::{Deref, DerefMut},
    sync::Arc,
};

/// What a group-commit member's commit left for the group (Server #1683):
/// whether its savepoint was released, so its writes stand or fall with the
/// group, and the runs and history sequences the group's commit must wake.
#[derive(Default)]
pub(super) struct MemberEffects {
    inner: std::sync::Mutex<Effects>,
}

#[derive(Default)]
struct Effects {
    released: bool,
    woken: std::collections::BTreeSet<String>,
    sequences: BTreeMap<String, i64>,
    /// Runs whose summary the member deferred (`DW_ASYNC_RUN_SUMMARY`).
    summaries: std::collections::BTreeSet<String>,
}

impl MemberEffects {
    pub(super) fn released(&self) -> bool {
        self.inner.lock().expect("member effects").released
    }

    /// Adds this member's runs to `woken` and raises each run's sequence in
    /// `sequences` to the newest any member allocated.
    pub(super) fn merge_into(&self, woken: &mut std::collections::BTreeSet<String>, sequences: &mut BTreeMap<String, i64>) {
        let effects = self.inner.lock().expect("member effects");
        woken.extend(effects.woken.iter().cloned());
        for (run_id, sequence) in &effects.sequences {
            let newest = sequences.entry(run_id.clone()).or_insert(*sequence);
            *newest = (*newest).max(*sequence);
        }
    }

    /// Adds the runs whose summary this member deferred to `summaries`.
    pub(super) fn merge_summaries_into(&self, summaries: &mut std::collections::BTreeSet<String>) {
        summaries.extend(self.inner.lock().expect("member effects").summaries.iter().cloned());
    }

    fn record(&self, woken: std::collections::BTreeSet<String>, sequences: BTreeMap<String, i64>,
        summaries: impl IntoIterator<Item = String>) {
        let mut effects = self.inner.lock().expect("member effects");
        effects.released = true;
        effects.summaries.extend(summaries);
        effects.woken.extend(woken);
        for (run_id, sequence) in sequences {
            let newest = effects.sequences.entry(run_id).or_insert(sequence);
            *newest = (*newest).max(sequence);
        }
    }
}

#[derive(Clone)]
pub(super) struct RunTags {
    pub(super) namespace: String,
    pub(super) priority: i64,
    pub(super) fairness_key: Option<String>,
    pub(super) fairness_weight: i64,
    pub(super) compatibility: Option<String>,
}

impl RunTags {
    pub(super) fn from_row<DB: Backend>(row: &DB::Row) -> Result<Self> {
        Ok(Self { namespace: DB::string(row,"namespace")?, priority: DB::number(row,"priority")?,
            fairness_key: DB::optional_string(row,"fairness_key")?,
            fairness_weight: DB::number(row,"fairness_weight")?,
            compatibility: DB::optional_string(row,"compatibility")? })
    }
}

pub(super) struct PollSavepoint {
    summaries: std::collections::BTreeSet<String>,
    workflow_poll_replayed: Option<String>,
    history_sequences: BTreeMap<String, i64>,
    remembered_events: Option<Vec<(String, serde_json::Value)>>,
}

#[derive(Clone)]
pub(super) struct ClaimTarget {
    pub(super) task_id: String,
    pub(super) kind: &'static str,
}

/// Every mutable transaction cache, taken before a continuation's speculation
/// or the delivery of a cancellation.
/// The database rollback and this restoration are one fallible operation.
pub(super) struct Saved<DB: Backend> {
    run_tags: BTreeMap<String, RunTags>,
    summaries: std::collections::BTreeSet<String>,
    workflow_poll_replayed: Option<String>,
    history_budget: super::history_budget::Config,
    meter: Option<super::history_meter::Meter>,
    scope_history: Option<super::cancellation_scopes::HistoryCache>,
    local_writes: super::local_activities::Writes,
    claim_only: Option<ClaimTarget>,
    history_sequences: BTreeMap<String, i64>,
    remembered_events: Option<Vec<(String, serde_json::Value)>>,
    cancellations_to_deliver: Option<std::collections::VecDeque<[String; 3]>>,
    snapshot: super::run_snapshot::Snapshot<DB>,
}

pub(super) struct Transaction<'a, DB: Backend> {
    inner: sqlx::Transaction<'a, DB>,
    pub(super) run_tags: BTreeMap<String,RunTags>,
    summaries: std::collections::BTreeSet<String>,
    /// Runs whose waits may need another order.
    moved_waits: std::collections::BTreeSet<String>,
    pub(super) workflow_poll_replayed: Option<String>,
    pub(super) history_budget: super::history_budget::Config,
    /// How long this store leases a workflow task.
    pub(super) workflow_task_lease_seconds: i64,
    /// The write transaction uses the same admission policy for starts and retries.
    pub(super) workflow_turn_enrollment: super::workflow_turns::Enrollment,
    /// The namespace attempt default, read on the first unbounded activity
    /// scheduled in this transaction.
    pub(super) activity_start_to_close_default: Option<i64>,
    /// A workflow task completion's history meter (Workflow #930).
    pub(super) meter: Option<super::history_meter::Meter>,
    /// The run history the cancellation scope engine has read (`scope_events`).
    pub(super) scope_history: Option<super::cancellation_scopes::HistoryCache>,
    /// The waits of each run that `Store::waits` has read. Empty again after a
    /// rollback to a savepoint that history was written in, and with
    /// `forget_history`. The summary savepoint covers no history, and a group
    /// member is a transaction of its own.
    pub(super) waits: BTreeMap<String, Arc<dyn std::any::Any + Send + Sync>>,
    pub(super) local_writes: super::local_activities::Writes,
    /// A scoped claim can acquire only its selected task.
    pub(super) claim_only: Option<ClaimTarget>,
    /// The task a poll is handing out, so that a failure names it.
    pub(super) handing_out: Option<super::claim_faults::HandOut>,
    /// Server #1181: the scoped claim is a v2 continuation's resumed task,
    /// completed in this transaction, so its claim presents no history.
    pub(super) claim_without_history: bool,
    pub(super) activity_delivery_admission: bool,
    /// A negotiated ordinary poll verified this incarnation in its claim fence.
    pub(super) trace_grant: Option<String>,
    /// The strict Avro JSON bounds of a strict activity poll (Server #1598).
    pub(super) strict: Option<super::avro_json_strict::Limits>,
    /// Server #1598 (W3): runs whose ready workflow task a strict claim in
    /// this transaction marked strict-ineligible.
    pub(super) strict_declined_runs: Vec<String>,
    /// Server #1181: each run's last history sequence this transaction
    /// allocated. Every history write goes through the allocator.
    pub(super) history_sequences: BTreeMap<String, i64>,
    /// Server #1181: while set, every event `Store::record` writes, as
    /// stored, so a v2 continuation's nested meter charges them without
    /// reading them back.
    pub(super) remembered_events: Option<Vec<(String, serde_json::Value)>>,
    /// Server #1181: a lease owner whose registration this transaction's
    /// carried claim fenced, under the same transition lock.
    pub(super) fresh_lease_owner: Option<String>,
    /// Server #1683: the run, registration and activation reads this
    /// transaction already made, while they are still current.
    pub(super) snapshot: super::run_snapshot::Snapshot<DB>,
    history_wakes: Option<Arc<super::history_waits::HistoryWakes>>,
    /// A group-commit member hands its wakes to the group (Server #1683).
    group: Option<Arc<MemberEffects>>,
    /// `DW_ASYNC_RUN_SUMMARY` (Server #1683): the projector this writer's
    /// changed runs go to after `COMMIT`, in place of the inline projection.
    summary_projector: Option<Arc<super::async_run_summary::RunSummaries<DB>>>,
    /// Test builds can turn the projector's version guard off, to show
    /// that the out-of-order qualification catches a broken guard.
    #[cfg(test)]
    pub(super) summary_guard_off: bool,
    /// Test builds can hold a projection after its reads, before its write.
    #[cfg(test)]
    pub(super) summary_gate: Option<std::sync::Arc<super::commit_handoff_tests::CommitGate>>,
    /// While the Server delivers cancellations: the run, the request and the
    /// workflow task of those that are still to come.
    pub(super) cancellations_to_deliver: Option<std::collections::VecDeque<[String; 3]>>,
    // An implicit failure drops the database transaction before this guard.
    _queue_guard: Option<TransitionPermit>,
    /// Test builds count the statements a transition runs while it holds
    /// the writer lock (Server #1683).
    #[cfg(test)]
    _writer_lock: Option<super::sql_counts::WriterLock>,
    #[cfg(test)]
    pub(super) commit_gate: Option<std::sync::Arc<super::commit_handoff_tests::CommitGate>>,
}

impl<'a, DB: Backend> Transaction<'a, DB> {
    pub(super) fn new(
        inner: sqlx::Transaction<'a, DB>,
        history_budget: super::history_budget::Config,
        workflow_turn_enrollment: super::workflow_turns::Enrollment,
        queue_guard: Option<TransitionPermit>,
        history_wakes: Option<Arc<super::history_waits::HistoryWakes>>,
    ) -> Self {
        // Only a transition holding the transition lock keeps a snapshot.
        let snapshot = super::run_snapshot::Snapshot::new(queue_guard.is_some() && super::run_snapshot::configured());
        Self {
            inner,
            run_tags: BTreeMap::new(),
            summaries: std::collections::BTreeSet::new(),
            moved_waits: std::collections::BTreeSet::new(),
            workflow_poll_replayed: None,
            history_budget,
            workflow_task_lease_seconds: 60,
            workflow_turn_enrollment,
            activity_start_to_close_default: None,
            meter: None,
            scope_history: None,
            waits: BTreeMap::new(),
            local_writes: Default::default(),
            claim_only: None,
            handing_out: None,
            claim_without_history: false,
            activity_delivery_admission: false,
            trace_grant: None,
            strict: None,
            strict_declined_runs: Vec::new(),
            history_sequences: BTreeMap::new(),
            remembered_events: None,
            fresh_lease_owner: None,
            snapshot,
            history_wakes,
            group: None,
            summary_projector: None,
            cancellations_to_deliver: None,
            #[cfg(test)]
            summary_guard_off: false,
            #[cfg(test)]
            summary_gate: None,
            #[cfg(test)]
            _writer_lock: queue_guard.is_some().then(super::sql_counts::WriterLock::held),
            _queue_guard: queue_guard,
            #[cfg(test)]
            commit_gate: None,
        }
    }

    /// Whether this is a transition, or one of its members, and not a read.
    pub(super) fn writes(&self) -> bool {
        self._queue_guard.is_some() || self.group.is_some()
    }

    pub(super) fn leasing_workflow_tasks_for(mut self, seconds: i64) -> Self {
        self.workflow_task_lease_seconds = seconds;
        self
    }

    /// Defer this writer's run summaries to `projector` (Server #1683).
    pub(super) fn deferring_summaries(mut self, projector: Option<Arc<super::async_run_summary::RunSummaries<DB>>>) -> Self {
        self.summary_projector = projector;
        self
    }

    /// Cache only immutable task tags from an authoritative row this
    /// transaction already read. A malformed tag is decoded at the original
    /// task-creation boundary if that path needs it, not on unrelated reads.
    pub(super) fn remember_run_tags(&mut self, run_id: &str, row: &DB::Row) {
        self.run_tags.remove(run_id);
        if let Ok(tags) = RunTags::from_row::<DB>(row) {
            self.run_tags.insert(run_id.to_owned(),tags);
        }
    }

    /// Recorded events changed or are gone, so nothing read from them counts
    /// any more.
    pub(super) fn forget_history(&mut self) {
        self.scope_history = None;
        self.waits.clear();
    }

    /// The allocator's newest sequence for `run_id` in this transaction,
    /// which is also the run's stored counter (Server #1683).
    pub(super) fn remember_history_sequence(&mut self, run_id: &str, sequence: i64) {
        self.history_sequences.insert(run_id.to_owned(), sequence);
        self.snapshot.run_history_advanced(run_id, sequence);
    }

    pub(super) fn summary_changed(&mut self, run_id: &str) {
        self.summaries.insert(run_id.to_owned());
    }

    /// A wait of the run opened, or the time it counts from changed.
    pub(super) fn waits_moved(&mut self, run_id: &str) {
        self.moved_waits.insert(run_id.to_owned());
    }

    /// Rows the next statement will write, charged to a metered completion.
    pub(super) fn charge_rows(&mut self, rows: usize) -> Result<()> {
        match self.meter.as_mut() {
            Some(meter) => meter.charge_rows(rows),
            None => Ok(()),
        }
    }

    /// History bytes a stored event grows by, charged to a metered completion.
    pub(super) fn charge_bytes(&mut self, bytes: usize) -> Result<()> {
        match self.meter.as_mut() {
            Some(meter) => meter.charge_bytes(bytes),
            None => Ok(()),
        }
    }

    /// One history event about to be stored, charged to a metered completion.
    pub(super) fn charge_event(&mut self, event_type: &str, payload: &serde_json::Value) -> Result<()> {
        match self.meter.as_mut() {
            Some(meter) => meter.charge_event(event_type, payload),
            None => Ok(()),
        }
    }

    pub(super) async fn rollback(self) -> Result<()> {
        self.inner.rollback().await?;
        Ok(())
    }

    /// One group-commit member (Server #1683): a savepoint of this
    /// transaction, which holds the writer lock for every member. The member
    /// keeps its own run snapshot, as an ordinary transition does. Its commit
    /// releases the savepoint and hands its wakes to `effects`; nothing is
    /// published until the group commits.
    pub(super) async fn begin_group_member(&mut self, effects: Arc<MemberEffects>) -> Result<Transaction<'_, DB>> {
        use sqlx::Acquire;
        let child = self.inner.begin().await?;
        let mut member = Transaction::new(child, self.history_budget, self.workflow_turn_enrollment, None, None);
        member.snapshot = super::run_snapshot::Snapshot::new(super::run_snapshot::configured());
        member.group = Some(effects);
        member.summary_projector = self.summary_projector.clone();
        Ok(member)
    }
}

impl<DB: Backend> Deref for Transaction<'_, DB> {
    type Target = DB::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<DB: Backend> DerefMut for Transaction<'_, DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl<DB: Backend> Transaction<'_, DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    pub(super) async fn continuation_savepoint(&mut self) -> Result<Saved<DB>> {
        Self::control(self, "SAVEPOINT dw_activity_continuation").await?;
        Ok(self.saved())
    }

    pub(super) async fn rollback_continuation(&mut self, saved: Saved<DB>) -> Result<()> {
        Self::control(self, "ROLLBACK TO SAVEPOINT dw_activity_continuation").await?;
        self.restore(saved);
        self.release_continuation().await
    }

    /// One run's delivery of a cancellation. It has a name of its own, because
    /// a continuation can cancel children.
    pub(super) async fn delivery_savepoint(&mut self) -> Result<Saved<DB>> {
        Self::control(self, "SAVEPOINT dw_delivery").await?;
        Ok(self.saved())
    }

    pub(super) async fn rollback_delivery(&mut self, saved: Saved<DB>) -> Result<()> {
        Self::control(self, "ROLLBACK TO SAVEPOINT dw_delivery").await?;
        self.restore(saved);
        self.release_delivery().await
    }

    /// Keeps the delivery, as [`release_continuation`](Self::release_continuation).
    pub(super) async fn release_delivery(&mut self) -> Result<()> {
        if DB::RELEASES_SAVEPOINTS {
            Self::control(self, "RELEASE SAVEPOINT dw_delivery").await?;
        }
        Ok(())
    }

    fn saved(&self) -> Saved<DB> {
        Saved { run_tags: self.run_tags.clone(), summaries: self.summaries.clone(),
            workflow_poll_replayed: self.workflow_poll_replayed.clone(), history_budget: self.history_budget,
            meter: self.meter.clone(), scope_history: self.scope_history.clone(),
            local_writes: self.local_writes.clone(), claim_only: self.claim_only.clone(),
            history_sequences: self.history_sequences.clone(), remembered_events: self.remembered_events.clone(),
            cancellations_to_deliver: self.cancellations_to_deliver.clone(), snapshot: self.snapshot.clone() }
    }

    fn restore(&mut self, saved: Saved<DB>) {
        self.run_tags = saved.run_tags;
        self.summaries = saved.summaries;
        self.workflow_poll_replayed = saved.workflow_poll_replayed;
        self.history_budget = saved.history_budget;
        self.meter = saved.meter;
        self.scope_history = saved.scope_history;
        self.waits.clear();
        self.local_writes = saved.local_writes;
        self.claim_only = saved.claim_only;
        self.history_sequences = saved.history_sequences;
        self.remembered_events = saved.remembered_events;
        self.cancellations_to_deliver = saved.cancellations_to_deliver;
        self.snapshot = saved.snapshot;
    }

    /// Keeps the continuation's work. MySQL and MariaDB keep the savepoint
    /// until the transaction ends ([`Backend::RELEASES_SAVEPOINTS`]).
    pub(super) async fn release_continuation(&mut self) -> Result<()> {
        if DB::RELEASES_SAVEPOINTS {
            Self::control(self, "RELEASE SAVEPOINT dw_activity_continuation").await?;
        }
        Ok(())
    }

    /// Poll refusal preserves the earlier request binding, while discarding
    /// a partial claim. Budget charges stay consumed and discarded reads
    /// cannot survive in the transaction's cancellation-history cache.
    pub(super) async fn poll_savepoint(&mut self) -> Result<PollSavepoint> {
        Store::<DB>::write_local_activities(self).await?;
        Self::control(self, "SAVEPOINT dw_poll_claim").await?;
        // A rolled-back claim's history writes leave neither the remembered
        // sequence nor the remembered events behind (Server #1181).
        Ok(PollSavepoint { summaries: self.summaries.clone(), workflow_poll_replayed: self.workflow_poll_replayed.clone(),
            history_sequences: self.history_sequences.clone(), remembered_events: self.remembered_events.clone() })
    }

    pub(super) async fn rollback_poll_claim(&mut self, saved: PollSavepoint) -> Result<()> {
        Self::control(self, "ROLLBACK TO SAVEPOINT dw_poll_claim").await?;
        self.summaries = saved.summaries;
        self.workflow_poll_replayed = saved.workflow_poll_replayed;
        self.history_sequences = saved.history_sequences;
        self.remembered_events = saved.remembered_events;
        self.forget_history();
        self.local_writes = Default::default();
        self.run_tags.clear();
        self.snapshot.clear();
        self.release_poll_claim().await
    }

    /// Keeps the claim's work, as [`release_continuation`](Self::release_continuation).
    pub(super) async fn release_poll_claim(&mut self) -> Result<()> {
        if DB::RELEASES_SAVEPOINTS {
            Self::control(self, "RELEASE SAVEPOINT dw_poll_claim").await?;
        }
        Ok(())
    }

    /// One run's deferred projection (Server #1683): rolled back alone when
    /// a newer summary version supersedes it.
    pub(super) async fn summary_savepoint(&mut self) -> Result<()> {
        Self::control(self, "SAVEPOINT dw_run_summary").await
    }

    pub(super) async fn rollback_summary_savepoint(&mut self) -> Result<()> {
        Self::control(self, "ROLLBACK TO SAVEPOINT dw_run_summary").await?;
        self.release_summary_savepoint().await
    }

    pub(super) async fn release_summary_savepoint(&mut self) -> Result<()> {
        if DB::RELEASES_SAVEPOINTS {
            Self::control(self, "RELEASE SAVEPOINT dw_run_summary").await?;
        }
        Ok(())
    }

    /// A fixed transaction-control literal, sent directly: MySQL's
    /// prepared-statement protocol has no savepoint commands. Tests count
    /// them with the prepared statements.
    async fn control(&mut self, sql: &'static str) -> Result<()> {
        #[cfg(test)]
        super::sql_counts::record(sql);
        (&mut **self).execute(sql).await?;
        Ok(())
    }

    /// [`commit`](Self::commit) for a poll: a failure names the task it hands out.
    pub(super) async fn commit_hand_out(mut self) -> Result<()> {
        let task = self.handing_out.take();
        self.commit().await.map_err(|error| super::claim_faults::blame(task, error))
    }

    pub(super) async fn commit(mut self) -> Result<()> {
        // A completion whose meter refused cannot commit, even if a caller
        // swallowed the refusal; dropping the transaction rolls it back.
        if let Some(refusal) = self.meter.as_ref().and_then(super::history_meter::Meter::tripped) {
            return Err(refusal);
        }
        Store::<DB>::write_local_activities(&mut self).await?;
        let changed_runs = std::mem::take(&mut self.summaries);
        let deferred = self.summary_projector.take();
        for run_id in &changed_runs {
            if self.moved_waits.remove(run_id) {
                Store::<DB>::order_waits(&mut self, run_id).await?;
            }
            if deferred.is_some() {
                // Server #1683: wait order stays with the transition; the
                // summary becomes one outbox row, projected after COMMIT.
                Store::<DB>::defer_run_summary(&mut self, run_id).await?;
                continue;
            }
            Store::<DB>::project_run_summary(&mut self, run_id).await?;
        }
        // The next writer can now wait on the database lock while this commit
        // finishes. SQLite keeps its process queue through the commit because
        // its busy handler polls rather than handing the lock to a waiter.
        let passed = if DB::COMMIT_HANDOFF { self._queue_guard.take().map(TransitionPermit::pass_on) } else { None };
        if let Some(turn) = self._queue_guard.as_mut() { turn.committing(); }
        #[cfg(test)]
        if let Some(gate) = self.commit_gate.as_ref() {
            gate.entered.notify_one();
            gate.resume.notified().await;
        }
        self.inner.commit().await?;
        drop(passed);
        // Server #1683: each changed run's newest allocated sequence lets a
        // held history poll answer without reading the run again. A run
        // whose history grew wakes its readers even if its summary did not
        // change. A group member's commit only released its savepoint, so
        // its wakes wait for the group's commit.
        let summaries: Vec<String> = match &deferred {
            Some(_) => changed_runs.iter().cloned().collect(),
            None => Vec::new(),
        };
        if let Some(group) = &self.group {
            let woken = changed_runs.into_iter().chain(self.history_sequences.keys().cloned()).collect();
            group.record(woken, std::mem::take(&mut self.history_sequences), summaries);
            return Ok(());
        }
        if let Some(projector) = &deferred
            && !summaries.is_empty()
        {
            projector.enqueue(summaries);
        }
        if let Some(wakes) = self.history_wakes
            && (!changed_runs.is_empty() || !self.history_sequences.is_empty())
        {
            let grown = self.history_sequences.keys().filter(|run_id| !changed_runs.contains(*run_id));
            wakes.committed(changed_runs.iter().chain(grown), &self.history_sequences);
        }
        Ok(())
    }

    /// One trivial statement, which surfaces a failure that an earlier
    /// member's queued savepoint rollback left on the connection.
    pub(super) async fn probe(&mut self) -> Result<()> {
        Self::control(self, "SELECT 1").await
    }
}
