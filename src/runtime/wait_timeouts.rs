//! External wait timeouts retain their authored occurrence and transaction.
use super::{
    Result,
    backend::Backend,
    refuse,
    store::{Store, id, now},
    transaction::Transaction,
    wait_history::{ConditionInput, ConditionWait, Opening, Waits},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::BTreeSet;

pub(super) const CONDITION_INPUT_ORDER_FIELD: &str = "condition_wait_input_order";
pub(super) const CONDITION_INPUT_AUTHORING: &str = "condition_wait_input_order_authoring";
pub(super) const DURABLE_RECEIPT_ORDER: &str = "durable_receipt_order";
pub(super) const RESOLVE_CONDITION_WAIT: &str = "resolve_condition_wait";
pub(super) const UPDATE_CONDITION_SETTLEMENT: &str = "condition_wait_update_settlement";
/// The Server accepts `resolve_condition_wait` for every open condition wait,
/// after a signal as after an update.
pub(super) const ANY_CONDITION_SETTLEMENT: &str = "settle_any_condition_wait";
pub(super) const PENDING_CONDITION_INPUT: &str = "condition_wait_pending_input_sequence";

pub(super) struct ConditionDecision<'a> {
    wait_id: &'a str,
    satisfied: bool,
    receipt: Option<i64>,
    competing_resolution_event_id: Option<&'a str>,
}

impl<'a> ConditionDecision<'a> {
    pub(super) fn parse(command: &'a Value) -> Result<Self> {
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_wait_outcome");
        let wait_id = command["condition_wait_id"].as_str()
            .filter(|id| !id.is_empty() && id.len() <= 191)
            .ok_or_else(invalid)?;
        let satisfied = command["satisfied"].as_bool().ok_or_else(invalid)?;
        let receipt = command.get("input_receipt_sequence")
            .map(|value| value.as_i64().filter(|value| *value > 0).ok_or_else(invalid))
            .transpose()?;
        let competing_resolution_event_id = command.get("competing_resolution_event_id")
            .map(|value| value.as_str().filter(|id| !id.is_empty() && id.len() <= 191).ok_or_else(invalid))
            .transpose()?;
        if (!satisfied && receipt.is_some()) || (satisfied && competing_resolution_event_id.is_some()) {
            return Err(invalid());
        }
        Ok(Self { wait_id, satisfied, receipt, competing_resolution_event_id })
    }
}

pub(super) fn uses_condition_input_order(payload: &Value) -> bool {
    payload[CONDITION_INPUT_ORDER_FIELD] == DURABLE_RECEIPT_ORDER
}

pub(super) fn supports_condition_input_order(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == CONDITION_INPUT_ORDER_FIELD))
}

pub(super) fn validate_condition_input_order(command: &Value) -> Result<()> {
    if command.get(CONDITION_INPUT_ORDER_FIELD).is_none() {
        return Ok(());
    }
    if uses_condition_input_order(command) && command["deadline_policy"] == "occurrence" {
        return Ok(());
    }
    Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_wait_input_order"))
}

pub(super) fn timeout(command: &Value) -> Result<Option<(i64, DateTime<Utc>)>> {
    timeout_for(command, "invalid_signal_timeout")
}

pub(super) fn timeout_for(
    command: &Value,
    reason: &'static str,
) -> Result<Option<(i64, DateTime<Utc>)>> {
    let Some(value) = command
        .get("timeout_seconds")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    value
        .as_i64()
        .filter(|seconds| *seconds >= 0)
        .and_then(|seconds| chrono::Duration::try_seconds(seconds).map(|delay| (seconds, delay)))
        .and_then(|(seconds, delay)| now().checked_add_signed(delay).map(|at| (seconds, at)))
        .map(Some)
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, reason))
}

/// Server #269: `deadline_policy: "occurrence"` keeps one authored condition
/// wait's first-open wall deadline across false-wake reopens. It carries the
/// original authored budget, `condition_wait_timeout_budget_seconds`, which is
/// distinct from `timeout_seconds`, the worker's remaining replay budget. A
/// reopen's remaining budget may be smaller than the original; never larger.
/// Returns the original budget when the policy is present.
pub(super) fn occurrence_deadline(command: &Value) -> Result<Option<i64>> {
    let present = |field: &str| command.get(field).is_some_and(|value| !value.is_null());
    if !present("deadline_policy") && !present("condition_wait_timeout_budget_seconds") {
        return Ok(None);
    }
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_deadline_policy");
    let budget = command["condition_wait_timeout_budget_seconds"].as_i64().filter(|seconds| *seconds >= 0)
        .filter(|seconds| chrono::Duration::try_seconds(*seconds).is_some());
    let timeout = command["timeout_seconds"].as_i64().filter(|seconds| *seconds >= 0);
    match (command["deadline_policy"].as_str(), budget, timeout) {
        (Some("occurrence"), Some(budget), Some(timeout))
            if timeout <= budget
                && command["condition_wait_occurrence_id"].as_str().is_some_and(|id| !id.is_empty()) => Ok(Some(budget)),
        _ => Err(invalid()),
    }
}

/// What an `open_condition_wait` does with its occurrence chain.
#[derive(Clone, Copy)]
pub(super) enum OccurrenceAnchor {
    /// No policy, on a chain that never had one: per-open behavior. `open`
    /// says whether the occurrence is still open (#1015 keeps that wait).
    /// `overdue`: this task ended the occurrence's wait after its time limit
    /// had passed, because an input that arrived in time was still to be
    /// evaluated (Server #2109). A reopen then keeps that time limit.
    Legacy { open: bool, overdue: Option<DateTime<Utc>> },
    /// An opted-in repeat of the chain's still-open wait: keep it.
    StillOpen,
    /// The chain's first open: A = its commit + T.
    First,
    /// A same-chain reopen: reuse the first wait's durable fire_at.
    Reopen(DateTime<Utc>),
}

impl OccurrenceAnchor {
    pub(super) fn overdue(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Legacy { overdue, .. } => overdue,
            _ => None,
        }
    }
}

pub(super) fn wait_fields(wait: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for key in [
        "condition_wait_id",
        "condition_wait_occurrence_id",
        "condition_key",
        "condition_definition_fingerprint",
        CONDITION_INPUT_ORDER_FIELD,
        "signal_wait_id",
        "signal_name",
    ] {
        if let Some(value) = wait.get(key).filter(|value| !value.is_null()) {
            fields.insert(key.into(), value.clone());
        }
    }
    Value::Object(fields)
}

pub(super) fn resolution(payload: &Value) -> Value {
    let condition = payload["timer_kind"] == "condition_timeout";
    let mut value = json!({"workflow_wait_kind":if condition {"condition"} else {"signal"},"open_wait_id":payload[if condition {"condition_wait_id"} else {"signal_wait_id"}],
        "resume_source_kind":"timer","resume_source_id":payload["timer_id"],
        "timer_id":payload["timer_id"],"timer_kind":payload["timer_kind"],
        "workflow_sequence":payload["sequence"],"workflow_event_type":"TimerFired"});
    value
        .as_object_mut()
        .unwrap()
        .extend(wait_fields(payload).as_object().unwrap().clone());
    value
}

impl<DB: Backend> Store<DB>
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
    pub(super) async fn first_pending_condition_input(
        connection: &mut DB::Connection,
        run_id: &str,
    ) -> Result<Option<i64>> {
        let pending = Self::query(
            "SELECT received.sequence FROM workflow_history_events received
             JOIN workflow_commands command ON command.id=received.workflow_command_id
               AND command.resolved_workflow_run_id=received.workflow_run_id
             WHERE received.workflow_run_id=$1
               AND received.event_type IN ('SignalReceived','UpdateAccepted')
               AND command.status='accepted' AND command.applied_at IS NULL
             ORDER BY received.sequence LIMIT 1",
        ).bind(run_id).fetch_optional(connection).await?;
        pending.map(|row| DB::number(&row, "sequence")).transpose()
    }

    /// An input task can settle the last accepted input without evaluating
    /// the workflow. Give the still-open predicate a turn over that committed
    /// history when no existing workflow task will see it.
    pub(super) async fn enqueue_condition_evaluation(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        task_id: &str,
        completed_update: bool,
    ) -> Result<Option<String>> {
        let ordered_history = Self::query(DB::ORDERED_CONDITION_HISTORY)
            .bind(run_id).fetch_optional(&mut **tx).await?.is_some();
        // A failed update applied nothing itself, but an update before it may
        // have, and left its evaluation to this one (Server #2063).
        let earlier = if !ordered_history && !completed_update {
            let earlier = Self::unevaluated_update(tx, run_id).await?;
            if earlier.is_none() {
                return Ok(None);
            }
            earlier
        } else {
            None
        };
        let completed_update = completed_update || earlier.is_some();
        let source = if earlier.is_some() { None } else { Self::query(
            "SELECT e.id,e.event_type FROM workflow_history_events e
             JOIN workflow_runs r ON r.id=e.workflow_run_id
             WHERE e.workflow_run_id=$1 AND e.workflow_task_id=$2
               AND ((e.event_type='UpdateApplied' AND $3=1)
                   OR (e.event_type IN ('SignalApplied','UpdateCompleted','MessageCursorAdvanced') AND $4=1))
               AND r.status IN ('pending','running','waiting')
               AND NOT EXISTS (SELECT 1 FROM workflow_tasks pending
                   WHERE pending.workflow_run_id=r.id AND pending.task_type='workflow'
                     AND pending.status IN ('ready','leased'))
             ORDER BY e.sequence DESC LIMIT 1",
        ).bind(run_id).bind(task_id).bind(i64::from(completed_update)).bind(i64::from(ordered_history))
            .fetch_optional(&mut **tx).await? };
        let source = match (earlier, source) {
            (Some((id, event)), _) => (id, event.to_owned()),
            (None, Some(source)) => (DB::string(&source, "id")?, DB::string(&source, "event_type")?),
            (None, None) => return Ok(None),
        };
        let waits = Self::waits(tx, run_id).await?;
        let ordered = waits.conditions.iter().filter(|wait| wait.is_open())
            .filter_map(|wait| waits.condition_opening(&wait.id).map(|opening| (wait, opening)))
            .find(|(_, opening)| uses_condition_input_order(&opening.payload));
        let condition = ordered.or_else(|| {
            if !completed_update {
                return None;
            }
            let wait = waits.latest_open_condition()?;
            waits.condition_opening(&wait.id).map(|opening| (wait, opening))
        });
        let Some((wait, opening)) = condition else { return Ok(None); };
        let mut payload = wait_fields(&opening.payload);
        payload["workflow_wait_kind"] = json!("condition");
        payload["open_wait_id"] = json!(wait.id);
        payload["resume_source_kind"] = json!("condition_input");
        payload["resume_source_id"] = json!(source.0);
        payload["workflow_event_type"] = json!(source.1);
        payload["workflow_sequence"] = json!(wait.sequence);
        Self::create_condition_input_task(tx, run_id, queue, payload).await.map(Some)
    }

    /// Server #1688: the run's only open workflow task, when it is the
    /// evaluation `enqueue_condition_evaluation` queued after a completed
    /// update for a wait without receipt order, and no worker has leased it.
    ///
    /// A signal received meanwhile gets no task of its own while this one is
    /// open. The evaluation's worker would then read that signal in history
    /// without the turn applying it, so its close waits for the signal's turn
    /// (`deliverable_signal`) and the run needs a second task. Published PHP
    /// closes such a run in the signal's one task. A signal task also gives
    /// the predicate its turn over the update's committed history.
    pub(super) async fn unclaimed_update_evaluation(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<Option<String>> {
        let Some(task) = Self::query(
            "SELECT id,payload FROM workflow_tasks
             WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready'
               AND leased_at IS NULL AND COALESCE(attempt_count,0)=0",
        ).bind(run_id).fetch_optional(&mut **tx).await? else {
            return Ok(None);
        };
        let payload = DB::document_row(&task, "payload")?;
        // Only an update's evaluation is sourced from `UpdateApplied`. With
        // receipt order the evaluation names a later event and stays.
        if payload["resume_source_kind"] != "condition_input"
            || payload["workflow_event_type"] != "UpdateApplied"
            || uses_condition_input_order(&payload)
        {
            return Ok(None);
        }
        DB::string(&task, "id").map(Some)
    }

    /// The next available workflow lease will see the confirmed settlement.
    /// If none is queued, add a replay task for the newly committed history.
    pub(super) async fn enqueue_confirmed_condition_replay(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        wait_id: &str,
    ) -> Result<Option<String>> {
        let needs_replay = Self::query("SELECT id FROM workflow_runs WHERE id=$1 AND status IN ('pending','running','waiting')")
            .bind(run_id).fetch_optional(&mut **tx).await?.is_some()
            && !Self::turn_open(tx, run_id).await?;
        if !needs_replay {
            return Ok(None);
        }
        Self::create_task(tx, run_id, queue, "workflow", json!({
            "resume_source_kind":"condition_outcome", "resume_source_id":wait_id,
            "workflow_wait_kind":"condition", "open_wait_id":wait_id, "condition_wait_id":wait_id,
            "workflow_event_type":"ConditionWaitSatisfied",
        })).await.map(Some)
    }

    /// The signal or update received at this history sequence.
    async fn condition_input(tx: &mut Transaction<'_, DB>, run_id: &str, receipt: i64) -> Result<Option<ConditionInput>> {
        let row = Self::query(
            "SELECT received.event_type,received.workflow_command_id,applied.sequence AS applied_sequence
             FROM workflow_history_events received
             LEFT JOIN workflow_history_events applied
               ON applied.workflow_run_id=received.workflow_run_id
               AND applied.workflow_command_id=received.workflow_command_id
               AND ((received.event_type='SignalReceived' AND applied.event_type='SignalApplied')
                 OR (received.event_type='UpdateAccepted' AND applied.event_type='UpdateApplied'))
             WHERE received.workflow_run_id=$1 AND received.sequence=$2
               AND received.event_type IN ('SignalReceived','UpdateAccepted') LIMIT 1",
        ).bind(run_id).bind(receipt).fetch_optional(&mut **tx).await?;
        row.map(|row| Ok(ConditionInput {
            command_id: DB::optional_string(&row, "workflow_command_id")?,
            update: DB::string(&row, "event_type")? == "UpdateAccepted",
            applied: DB::optional_number(&row, "applied_sequence")?,
        })).transpose()
    }

    /// Whether a completion says itself which conditions a signal made true.
    /// The Server then infers none. A receipt-ordered wait always has its own
    /// command, which says nothing about the others.
    pub(super) fn settles_conditions(waits: &Waits, commands: &[Value]) -> bool {
        commands.iter().filter(|command| command["type"] == RESOLVE_CONDITION_WAIT)
            .filter_map(|command| waits.condition_opening(command["condition_wait_id"].as_str()?))
            .any(|opening| !uses_condition_input_order(&opening.payload))
    }

    /// Records how a condition wait ends: its event, the race it wins, and
    /// the end of its pending time limit. `reopened`: the same completion
    /// opens the wait again, so it wins nothing. Returns the won selection.
    pub(super) async fn end_condition(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        turn: Option<i64>,
        wait: &ConditionWait,
        opening: Option<&Opening>,
        (event, payload): (&str, Value),
        reopened: bool,
    ) -> Result<Option<Value>> {
        let task_id = &DB::string(task, "id")?;
        Self::append_turn_application(tx, run_id, task_id, turn, event, payload, None).await?;
        let winner = match opening.filter(|_| !reopened) {
            Some(opening) => {
                let group = super::activity_metadata::payload_for_path(&opening.payload);
                Self::wake_group_closed_during_claim(tx, run_id, task, &group).await?;
                Self::claim_wait_selection(tx, run_id, &group, "condition", &wait.id, event).await?
            }
            None => None,
        };
        if let Some(sequence) = wait.sequence.filter(|_| wait.fired_at.is_none()) {
            Self::cancel_wait_timeout(tx, run_id,
                &json!({"sequence":sequence,"condition_wait_id":wait.id}), task_id, now()).await?;
        }
        Ok(winner)
    }

    /// The task that ended a group's wait can close the group with it. If
    /// another member ended after the task was claimed, its worker doesn't
    /// know that, and that member woke nobody because the group was still
    /// open. The workflow then gets another task.
    pub(super) async fn wake_group_closed_during_claim(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        group: &serde_json::Map<String, Value>,
    ) -> Result<()> {
        let Some(path) = group.get("parallel_group_path").and_then(Value::as_array) else { return Ok(()) };
        if path.iter().any(super::selections::is_selection) {
            return Ok(());
        }
        let payload = DB::document_row(task, "payload")?;
        let Some(cut) = payload[super::cooperative::CLAIM_KEY][super::updates::CLAIM_HISTORY_CUT].as_i64() else { return Ok(()) };
        let mut closed_meanwhile = false;
        for event in Self::query(super::updates::RESOLUTION_AFTER_CUT_SQL).bind(run_id).bind(cut).bind(DB::string(task, "id")?)
            .fetch_all(&mut **tx).await?
        {
            closed_meanwhile |= super::activity_metadata::path(&DB::document_row(&event, "payload")?).iter()
                .any(|member| path.iter().any(|entry| entry["parallel_group_id"] == member["parallel_group_id"]));
        }
        let metadata = Value::Object(group.clone());
        if closed_meanwhile && Self::all_groups_closed(tx, run_id, &metadata).await? {
            Self::selection_resume(tx, run_id, &DB::string(task, "queue")?, json!({}), &metadata, true).await?;
        }
        Ok(())
    }

    pub(super) async fn record_condition_decision(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        task_id: &str,
        task: &DB::Row,
        decision: ConditionDecision<'_>,
    ) -> Result<Option<String>> {
        let mismatch = || refuse(StatusCode::CONFLICT, "condition_wait_outcome_mismatch");
        let waits = Self::waits(tx, run_id).await?;
        let wait = waits.conditions.iter().find(|wait| wait.id == decision.wait_id && wait.is_open())
            .ok_or_else(mismatch)?;
        let opening = waits.condition_opening(&wait.id).ok_or_else(mismatch)?;
        let payload = DB::document_row(task, "payload")?;
        let capabilities = &payload[super::cooperative::CLAIM_KEY]["capabilities"];
        if !uses_condition_input_order(&opening.payload) {
            // The worker says which condition an input made true. Persist the
            // outcome before its next durable command.
            if !capabilities.as_array().is_some_and(|flags| flags.iter().any(|flag| flag == UPDATE_CONDITION_SETTLEMENT)) {
                return Err(refuse(StatusCode::CONFLICT, "condition_wait_update_settlement_not_supported"));
            }
            let receipt = decision.receipt.filter(|_| decision.satisfied).ok_or_else(mismatch)?;
            let input = Self::condition_input(tx, run_id, receipt).await?.ok_or_else(mismatch)?;
            let (wait, opening) = waits.ended_by(decision.wait_id, &input).ok_or_else(mismatch)?;
            // The worker decided a race over the history of its claim. An
            // outcome recorded since then came first, and stays the winner.
            if super::selections::is_selection(&opening.payload)
                && Self::selection_after_claim(tx, run_id, &payload, task_id).await?.is_some()
            {
                return Err(mismatch());
            }
            let own_signal = !input.update && input.command_id.as_deref() == payload["workflow_command_id"].as_str();
            let mut satisfied = wait.satisfied(Some(opening), if own_signal { &payload } else { &Value::Null });
            satisfied["input_receipt_sequence"] = json!(receipt);
            if let Some(clock) = super::condition_resolution_clock::claimed_candidate(&payload, &wait.id) {
                satisfied[super::condition_resolution_clock::CLOCK] = clock.clone();
            }
            Self::end_condition(tx, run_id, task, None, wait, Some(opening), ("ConditionWaitSatisfied", satisfied), false).await?;
            return Ok(None);
        }
        if !supports_condition_input_order(capabilities) {
            return Err(refuse(StatusCode::CONFLICT, "condition_wait_input_order_not_supported"));
        }
        let timeout = wait.fired_at;
        let candidate = Self::unresolved_selection_candidate(tx, run_id, &opening.payload).await?;
        let competing_sequence = candidate.as_ref()
            .map(|candidate| candidate["resolution_event_sequence"].as_i64().ok_or_else(mismatch))
            .transpose()?;
        let selection_boundary = timeout.into_iter().chain(competing_sequence).min();
        if let Some(event_id) = decision.competing_resolution_event_id {
            let mut candidate = candidate.filter(|value| value["resolution_event_id"] == event_id)
                .ok_or_else(mismatch)?;
            let boundary = competing_sequence.filter(|sequence| Some(*sequence) == selection_boundary)
                .ok_or_else(mismatch)?;
            Self::guard_condition_prefix(tx, run_id, boundary).await?;
            candidate.as_object_mut().unwrap().remove("resolution_event_sequence");
            Self::append(tx, run_id, "SelectionResolved", candidate, Some(task_id), None).await?;
            let metadata = super::selections::selection(&opening.payload).ok_or_else(mismatch)?;
            return Self::selection_resume(tx, run_id, queue, json!({
                "resume_source_kind":"condition_outcome", "resume_source_id":wait.id,
                "workflow_wait_kind":"condition", "open_wait_id":wait.id, "condition_wait_id":wait.id,
                "workflow_event_type":"SelectionResolved", "workflow_sequence":wait.sequence,
            }), metadata, true).await;
        }
        if (!decision.satisfied && timeout.is_none())
            || (decision.satisfied && timeout.is_some() && decision.receipt.is_none())
            || (!decision.satisfied && timeout != selection_boundary)
        {
            return Err(mismatch());
        }
        if let Some(receipt) = decision.receipt {
            if selection_boundary.is_some_and(|boundary| receipt >= boundary) {
                return Err(mismatch());
            }
            // The received position is canonical even if the same task applied
            // the signal or ran the update after the timer. Failed updates have
            // no UpdateApplied event.
            let evidence = Self::condition_input(tx, run_id, receipt).await?.and_then(|input| input.applied);
            if evidence.is_none() {
                return Err(mismatch());
            }
        }
        let prefix_end = if decision.satisfied { decision.receipt } else { timeout };
        if let Some(boundary) = prefix_end {
            Self::guard_condition_prefix(tx, run_id, boundary).await?;
        }
        let group = super::activity_metadata::payload_for_path(&opening.payload);
        let mut payload = wait_fields(&opening.payload);
        payload.as_object_mut().unwrap().extend(group.clone());
        let sequence = wait.sequence.ok_or_else(mismatch)?;
        payload["sequence"] = json!(sequence);
        if let Some(receipt) = decision.receipt {
            payload["input_receipt_sequence"] = json!(receipt);
        }
        if let Some(fire) = timeout {
            payload["timer_fired_sequence"] = json!(fire);
            payload["timer_id"] = json!(wait.timer_id().ok_or_else(mismatch)?);
        }
        let task_payload = DB::document_row(task, "payload")?;
        if decision.satisfied && super::condition_resolution_clock::marked(&opening.payload) {
            if let Some(clock) = super::condition_resolution_clock::claimed_candidate(&task_payload, &wait.id) {
                payload[super::condition_resolution_clock::CLOCK] = clock.clone();
            }
        }
        let event = if decision.satisfied { "ConditionWaitSatisfied" } else { "ConditionWaitTimedOut" };
        let turn = task_payload[super::workflow_turns::CLAIM_ORDINAL].as_i64().filter(|_| !decision.satisfied);
        if let Some(winner) = Self::end_condition(tx, run_id, task, turn, wait, Some(opening), (event, payload), false).await? {
            return Self::selection_resume(tx, run_id, queue, json!({
                "workflow_wait_kind":"condition","open_wait_id":wait.id,
                "condition_wait_id":wait.id,"resume_source_kind":"condition_outcome",
                "resume_source_id":wait.id,"workflow_event_type":event,"workflow_sequence":sequence,
            }), &winner, true).await;
        }
        Ok(None)
    }

    async fn guard_condition_prefix(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        boundary: i64,
    ) -> Result<()> {
        if Self::first_pending_condition_input(&mut **tx, run_id).await?.is_some_and(|pending| pending < boundary) {
            return Err(refuse(StatusCode::CONFLICT, "condition_wait_input_pending"));
        }
        Ok(())
    }

    /// A terminal run cannot fire its remaining wait timeouts. Settle their
    /// physical rows without adding the cancellation events that published PHP
    /// omits for ordinary completion, failure and continuation. Authored timers
    /// retain their existing close behavior.
    pub(super) async fn settle_closed_wait_timeouts(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let pending = Self::query(
            "SELECT id FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending'",
        )
        .bind(run_id)
        .fetch_all(&mut **tx)
        .await?;
        if pending.is_empty() {
            return Ok(());
        }
        let pending = pending
            .iter()
            .map(|row| DB::string(row, "id"))
            .collect::<Result<BTreeSet<_>>>()?;
        // Use canonical scheduling history, including when a retained wait
        // projection or its physical timer task is absent. Read it once for the
        // run rather than once for each pending timer.
        let scheduled = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='TimerScheduled'")
            .bind(run_id).fetch_all(&mut **tx).await?;
        let mut cancelled = BTreeSet::new();
        let mut closed_waits = BTreeSet::new();
        for event in scheduled {
            let payload = DB::document_row(&event, "payload")?;
            if matches!(
                payload["timer_kind"].as_str(),
                Some("condition_timeout" | "signal_timeout")
            ) && let Some(timer_id) = payload["timer_id"]
                .as_str()
                .filter(|id| pending.contains(*id))
            {
                cancelled.insert(timer_id.to_owned());
                let (kind, field) = if payload["timer_kind"] == "condition_timeout" {
                    ("condition", "condition_wait_id")
                } else {
                    ("signal", "signal_wait_id")
                };
                if let Some(wait_id) = payload[field].as_str().filter(|id| !id.is_empty()) {
                    closed_waits.insert((kind, wait_id.to_owned(), timer_id.to_owned()));
                }
            }
        }
        if cancelled.is_empty() {
            return Ok(());
        }
        for timer_id in &cancelled {
            Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE workflow_run_id=$1 AND id=$2 AND status='pending'")
                .bind(run_id).bind(timer_id).execute(&mut **tx).await?;
        }
        // A retained wait may outlive its physical timer task. Match the
        // canonical wait and timer identities directly; do not recreate a
        // missing projection or depend on a task inventory row to clear it.
        for (kind, wait_id, timer_id) in closed_waits {
            Self::query("UPDATE workflow_run_waits SET task_backed=FALSE,task_status='cancelled',updated_at=$1 WHERE workflow_run_id=$2 AND kind=$3 AND wait_id=$4 AND resume_source_kind='timer' AND resume_source_id=$5")
                .bind(DB::bind_time(at)).bind(run_id).bind(kind).bind(wait_id).bind(timer_id).execute(&mut **tx).await?;
        }
        let tasks = Self::query("SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='timer' AND status IN ('ready','leased')")
            .bind(run_id).fetch_all(&mut **tx).await?;
        for task in tasks {
            let payload = DB::document_row(&task, "payload")?;
            if payload["timer_id"]
                .as_str()
                .is_some_and(|id| cancelled.contains(id))
            {
                let task_id = DB::string(&task, "id")?;
                Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE workflow_run_id=$1 AND id=$2")
                    .bind(run_id).bind(&task_id).execute(&mut **tx).await?;
            }
        }
        Ok(())
    }

    /// Server #269: what an `open_condition_wait` does with its occurrence,
    /// decided before #1015's still-open shortcut so an opted-in repeat is
    /// checked too. The chain is this run's physical waits of this
    /// occurrence ID; every one must carry the same policy, original budget,
    /// key and definition fingerprint. Once a chain is anchored, an open
    /// without the policy is a mismatch, never a legacy fresh budget. A is
    /// the first wait's durable timer `fire_at`, read by its timer ID, so it
    /// is never recomputed from a later clock or a rounded history timestamp.
    /// Each refusal is a nothing-written conflict inside the completion's
    /// existing transaction and ownership guard.
    pub(super) async fn occurrence_anchor(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        command: &Value,
        task: &DB::Row,
    ) -> Result<OccurrenceAnchor> {
        let budget = occurrence_deadline(command)?;
        // The opening payload keeps these trimmed, and drops them when empty.
        let normalized = |field: &str| {
            command[field].as_str().map(str::trim).filter(|value| !value.is_empty())
        };
        let (key, fingerprint) = (normalized("condition_key"), normalized("condition_definition_fingerprint"));
        let Some(occurrence) = command["condition_wait_occurrence_id"].as_str().filter(|value| !value.is_empty()) else {
            // An older worker can report the same predicate again when an
            // update wakes it and it is still false. The evaluation task
            // names the specific wait, so its keyed, equivalent open is
            // already durable and keeps the original timeout.
            let payload = DB::document_row(task, "payload")?;
            if key.is_some() && budget.is_none()
                && payload["resume_source_kind"] == "condition_input"
                && payload["workflow_event_type"] == "UpdateApplied"
                && let Some(wait_id) = payload["open_wait_id"].as_str()
            {
                let waits = Self::waits(tx, run_id).await?;
                if waits.conditions.iter().any(|wait| {
                    wait.id == wait_id && wait.advanceable() && wait.occurrence().is_none()
                        && wait.key() == key && wait.fingerprint() == fingerprint
                        && wait.timeout_seconds() == command["timeout_seconds"].as_i64()
                        && waits.condition_opening(wait_id).is_some_and(|opening| {
                            opening.payload["parallel_group_path"] == command["parallel_group_path"]
                                && opening.payload["cancellation_scope_id"] == command["cancellation_scope_id"]
                        })
                }) {
                    return Ok(OccurrenceAnchor::StillOpen);
                }
            }
            return Ok(OccurrenceAnchor::Legacy { open: false, overdue: None });
        };
        let waits = Self::waits(tx, run_id).await?;
        let mut chain: Vec<_> = waits.conditions.iter().filter(|wait| wait.occurrence() == Some(occurrence)).collect();
        chain.sort_by_key(|wait| wait.sequence.unwrap_or(i64::MAX));
        if let Some(first) = chain.first()
            && let Some(opening) = waits.condition_opening(&first.id)
            && super::selections::is_selection(&opening.payload)
            && opening.payload["parallel_group_path"] != command["parallel_group_path"]
        {
            return Err(super::all_groups::invalid());
        }
        let mismatch = || refuse(StatusCode::CONFLICT, "condition_wait_occurrence_mismatch");
        if chain.iter().any(|wait| {
            waits.condition_opening(&wait.id).is_some_and(|opening| {
                opening.payload[CONDITION_INPUT_ORDER_FIELD] != command[CONDITION_INPUT_ORDER_FIELD]
                    || opening.payload[super::condition_resolution_clock::POLICY] != command[super::condition_resolution_clock::POLICY]
            })
        }) {
            return Err(mismatch());
        }
        // Server #1808: an occurrence stays in the scope of its first
        // opening, and a scope's cancellation closes it.
        let scope = |value: &Value| value["cancellation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT).to_owned();
        if chain.iter().any(|wait| waits.scope_cancelled(&wait.id)) {
            return Err(refuse(StatusCode::CONFLICT, "condition_wait_occurrence_cancelled"));
        }
        if chain.iter().any(|wait| waits.condition_opening(&wait.id).is_some_and(|opening| scope(&opening.payload) != scope(command))) {
            return Err(mismatch());
        }
        let unavailable = || refuse(StatusCode::CONFLICT, "condition_wait_anchor_unavailable");
        let Some(budget) = budget else {
            // Omitting the policy on an anchored chain is a mismatch.
            if chain.iter().any(|wait| wait.policy().is_some() || wait.budget().is_some()) {
                return Err(mismatch());
            }
            let open = chain.iter().find(|wait| wait.advanceable());
            if let Some(wait) = open && super::condition_resolution_clock::marked(command) {
                // The original timer stays in place. A false wake may report
                // its remaining time, with the same predicate identity.
                let timeout = command["timeout_seconds"].as_i64();
                let valid_timeout = match wait.timeout_seconds() {
                    Some(original) => timeout.is_some_and(|seconds| (0..=original).contains(&seconds)),
                    None => timeout.is_none(),
                };
                if !valid_timeout || wait.key() != key || wait.fingerprint() != fingerprint {
                    return Err(super::condition_resolution_clock::mismatch());
                }
            }
            let overdue = match chain.last().filter(|_| open.is_none()).and_then(|wait| wait.timer_id()) {
                Some(timer) => Self::query("SELECT t.fire_at FROM workflow_run_timers t JOIN workflow_history_events e ON e.workflow_run_id=t.workflow_run_id AND e.event_type='TimerCancelled' AND e.workflow_task_id=$1 WHERE t.id=$2 AND t.workflow_run_id=$3 AND t.status='cancelled' AND t.fire_at<=$4 LIMIT 1")
                    .bind(DB::string(task, "id")?).bind(timer).bind(run_id).bind(DB::bind_time(now()))
                    .fetch_optional(&mut **tx).await?
                    .map(|row| DB::instant(&row, "fire_at")).transpose()?,
                None => None,
            };
            return Ok(OccurrenceAnchor::Legacy { open: open.is_some(), overdue });
        };
        let Some(first) = chain.first() else {
            // The first open sets A from its own commit, so the remaining
            // budget it authors is the whole original budget (A = O + T).
            return if command["timeout_seconds"].as_i64() == Some(budget) {
                Ok(OccurrenceAnchor::First)
            } else {
                Err(mismatch())
            };
        };
        // A first open without the policy has no provable original budget.
        if first.policy() != Some("occurrence") || first.budget().is_none() {
            return Err(unavailable());
        }
        for wait in &chain {
            if wait.policy() != Some("occurrence")
                || wait.budget() != Some(budget)
                || wait.key() != key
                || wait.fingerprint() != fingerprint
            {
                return Err(mismatch());
            }
            if wait.fired_at.is_some() {
                return Err(refuse(StatusCode::CONFLICT, "condition_wait_occurrence_timed_out"));
            }
        }
        // A checked repeat of the still-open wait keeps it and its deadline.
        if chain.iter().any(|wait| wait.advanceable()) {
            return Ok(OccurrenceAnchor::StillOpen);
        }
        let timer = match first.timer_id() {
            Some(timer) => Self::query("SELECT fire_at,sequence FROM workflow_run_timers WHERE id=$1 AND workflow_run_id=$2")
                .bind(timer).bind(run_id).fetch_optional(&mut **tx).await?,
            None => None,
        };
        let Some(timer) = timer.filter(|row| DB::number(row, "sequence").ok() == first.sequence) else {
            return Err(unavailable());
        };
        Ok(OccurrenceAnchor::Reopen(DB::instant(&timer, "fire_at")?))
    }

    /// `anchor` is an occurrence deadline (Server #269): the timer then fires
    /// at exactly that instant, already due if it has passed, and is never
    /// fired inline; `delay_seconds` keeps the authored remaining budget.
    /// `overdue` is the time limit a legacy reopen keeps (Server #2109).
    pub(super) async fn schedule_wait_timeout(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        wait: &Value,
        task_id: &str,
        anchor: Option<DateTime<Utc>>,
        overdue: Option<DateTime<Utc>>,
    ) -> Result<Option<String>> {
        let direct = wait.get("signal_name").is_some();
        let Some((seconds, computed)) = timeout_for(
            wait,
            if direct {
                "invalid_signal_timeout"
            } else {
                "invalid_condition_timeout"
            },
        )?
        else {
            return Ok(None);
        };
        let fire_at = anchor.or(overdue).unwrap_or(computed);
        let inline = anchor.is_none() && overdue.is_none() && seconds == 0;
        let run_id = DB::string(run, "id")?;
        let timer_id = id();
        let sequence = wait["sequence"]
            .as_i64()
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "invalid_stored_wait"))?;
        Self::query("INSERT INTO workflow_run_timers(id,workflow_run_id,sequence,status,delay_seconds,fire_at,fired_at) VALUES ($1,$2,$3,$4,$5,$6,$7)")
            .bind(&timer_id).bind(&run_id).bind(sequence).bind(if inline { "fired" } else { "pending" })
            .bind(seconds).bind(DB::bind_time(fire_at)).bind(DB::optional_time(inline.then_some(fire_at)))
            .execute(&mut **tx).await?;
        let mut payload = json!({"timer_id":timer_id,"sequence":sequence,"delay_seconds":seconds,
            "fire_at":super::cancellation_scopes::iso(fire_at),"timer_kind":if direct {"signal_timeout"} else {"condition_timeout"}});
        if anchor.is_some() {
            payload["deadline_policy"] = json!("occurrence");
            payload["occurrence_deadline_at"] = json!(super::cancellation_scopes::iso(fire_at));
        }
        payload
            .as_object_mut()
            .unwrap()
            .extend(wait_fields(wait).as_object().unwrap().clone());
        // A scoped wait's timeout joins its scope, and its task names it, as
        // the engine records them (Server #1808).
        let scope = wait.get("cancellation_scope_id").filter(|scope| !scope.is_null()).cloned();
        if let Some(scope) = &scope {
            payload["cancellation_scope_id"] = scope.clone();
        }
        // A grouped condition's timeout carries its group (Server #1142).
        let group = super::activity_metadata::payload_for_path(wait);
        payload.as_object_mut().unwrap().extend(group.clone());
        Self::append(
            tx,
            &run_id,
            "TimerScheduled",
            payload.clone(),
            Some(task_id),
            None,
        )
        .await?;
        if inline {
            payload.as_object_mut().unwrap().remove("fire_at");
            payload["fired_at"] = json!(fire_at);
            Self::append(
                tx,
                &run_id,
                "TimerFired",
                payload.clone(),
                Some(task_id),
                None,
            )
            .await?;
            let resume = Self::create_task(
                tx,
                &run_id,
                &DB::string(run, "queue")?,
                "workflow",
                resolution(&payload),
            )
            .await?;
            // The completion reports the task it created, as
            // `applyOpenSignalWait` and `applyOpenConditionWait` do.
            Ok(Some(resume))
        } else {
            let mut task_payload = wait_fields(wait);
            task_payload["timer_id"] = json!(timer_id);
            if let Some(scope) = scope {
                task_payload["cancellation_scope_id"] = scope;
            }
            task_payload.as_object_mut().unwrap().extend(group);
            let timer_task = Self::create_task(
                tx,
                &run_id,
                &DB::string(run, "queue")?,
                "timer",
                task_payload,
            )
            .await?;
            Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE id=$2")
                .bind(DB::bind_time(fire_at))
                .bind(&timer_task)
                .execute(&mut **tx)
                .await?;
            Self::query("UPDATE workflow_run_waits SET task_id=$1,task_type='timer',task_status='ready',task_backed=TRUE WHERE workflow_run_id=$2 AND wait_id=$3 AND kind=$4")
                .bind(&timer_task).bind(&run_id).bind(super::text(wait,if direct {"signal_wait_id"} else {"condition_wait_id"})?)
                .bind(if direct {"signal"} else {"condition"}).execute(&mut **tx).await?;
            Ok(Some(timer_task))
        }
    }

    pub(super) async fn cancel_wait_timeout(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        wait: &Value,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2 AND status='pending'")
            .bind(run_id).bind(wait["sequence"].as_i64().unwrap_or(0)).fetch_optional(&mut **tx).await? else {return Ok(());};
        let timer_id = DB::string(&timer, "id")?;
        let payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
        let (kind, key) = if wait.get("condition_wait_id").is_some() {
            ("condition_timeout", "condition_wait_id")
        } else {
            ("signal_timeout", "signal_wait_id")
        };
        if payload["timer_kind"] != kind || payload[key] != wait[key] {
            return Ok(());
        }
        Self::record_timer_cancellation(tx, run_id, &timer_id, payload, Some(task_id)).await
    }

    pub(super) async fn record_timer_cancellation(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        timer_id: &str,
        payload: Value,
        cause_task_id: Option<&str>,
    ) -> Result<()> {
        Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE id=$1")
            .bind(timer_id).execute(&mut **tx).await?;
        Self::query(DB::CANCEL_TIMER_TASK_SQL)
            .bind(run_id).bind(timer_id).execute(&mut **tx).await?;
        Self::append(tx, run_id, "TimerCancelled", payload, cause_task_id, None).await
    }
}
