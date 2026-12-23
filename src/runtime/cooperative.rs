//! Root cancellation keeps one durable request, budget and claim-time proof.
//! Unsupported propagation remains explicit while the wider corpus is pending.
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    refuse,
    store::{Store, id, now, reject_fields},
};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub(super) const CLAIM_KEY: &str = "_server_workflow_claim";
/// Server #1811: the history an update task was delivered, as the run's last
/// history sequence when the task was leased. Kept in the task's claim.
pub(super) const CLAIM_HISTORY_CUT: &str = "workflow_update_claim_history_sequence";
/// When the claim began. The workflow goes on with this time after a
/// condition that this claim found true.
pub(super) const CLAIM_STARTED_AT: &str = "started_at";
/// Open runs whose cooperative cleanup deadline passed, earliest first. The
/// planner can seek `dw_workflow_runs_status_deadline` by status and
/// deadline (server#1256), so runs cancelled long ago are not read.
pub(super) const COOPERATIVE_DEADLINES_EXPIRED: &str = "SELECT * FROM workflow_runs WHERE status IN ('pending','running','waiting') AND cancellation_request_command_id IS NOT NULL AND cancellation_deadline_at<=$1 ORDER BY cancellation_deadline_at,id LIMIT 50";

pub(super) fn validate_request(body: &Value) -> Result<(Option<String>, i64)> {
    // Fields outside the controller's rules are ignored, as Laravel does.
    let reason = match body.get("reason").filter(|value| !value.is_null()) {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .map(super::cancellation::normalize_http_reason)
                .filter(|value| value.chars().count() <= 1000)
                .ok_or_else(|| {
                    refuse(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_cancellation_reason",
                    )
                })?
                .to_owned(),
        ),
    }
    .filter(|value| !value.is_empty());
    let budget = body
        .get("cleanup_timeout_seconds")
        .filter(|value| !value.is_null())
        .map_or(Some(600), Value::as_i64)
        .filter(|value| (1..=3600).contains(value))
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cleanup_timeout"))?;
    Ok((reason, budget))
}

pub(super) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

pub(super) fn supports(capabilities: &Value, protocol: &str) -> bool {
    protocol.split_once('.').is_some_and(|(major, minor)| {
        major == "1" && minor.parse::<u8>().is_ok_and(|minor| minor >= 20)
    }) && capabilities
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item == "cooperative_cancellation"))
}

// Convert only the bounded, server-authored command/context tree. Wire encoding
// remains the official Avro codec and runs off the async executor threads.
pub(super) async fn encode_command(value: Value, semaphore: Arc<Semaphore>) -> Result<String> {
    let permit = semaphore.acquire_owned().await.map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "cancellation_codec_unavailable",
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        encode_command_now(value)
    })
    .await
    .map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "cancellation_codec_unavailable",
        )
    })?
}

/// The same encoding in place, for the engine's own small request written
/// under the run lock (Server #1201).
pub(super) fn encode_command_now(value: Value) -> Result<String> {
    use crate::codec::{Value as Datum, ValueCodec};
    fn datum(value: Value) -> Datum {
        match value {
            Value::Null => Datum::Null,
            Value::Bool(value) => Datum::Boolean(value),
            Value::String(value) => Datum::String(value),
            Value::Array(values) => Datum::Array(values.into_iter().map(datum).collect()),
            Value::Object(values) => Datum::Map(
                values
                    .into_iter()
                    .map(|(key, value)| (key, datum(value)))
                    .collect::<BTreeMap<_, _>>(),
            ),
            // The authored root context has no numbers; a Nexus refusal's
            // diagnostics name a whole sequence (Server #1746).
            Value::Number(number) => number.as_i64().map_or_else(|| Datum::Double(number.as_f64().unwrap_or_default()), Datum::Long),
        }
    }
    ValueCodec::new()
        .and_then(|codec| codec.encode(&datum(value)))
        .map_err(|_| {
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "cancellation_codec_unavailable",
            )
        })
}

use super::memo_limits::COMMAND_BATCH_SIZE as PARALLEL_SPAN_LIMIT;

/// The reasons `CooperativeCancellationDelivery::validate` returns.
/// `DefaultWorkflowTaskBridge::deliverCancellation` answers each with its
/// full delivery body under 409: the task and run, no delivery.
const VALIDATION_REASONS: [&str; 9] = [
    "cancellation_activity_abandon_not_supported",
    "cancellation_request_mismatch",
    "cancellation_request_history_missing",
    "cancellation_delivery_mismatch",
    "cancellation_delivery_history_missing",
    "cancellation_delivery_sequence_mismatch",
    "cancellation_delivery_shape_mismatch",
    "cancellation_delivery_not_eligible",
    "cancellation_delivery_requires_scope",
];

/// A refused delivery whose reason is not one of the fixed validation
/// reasons: a held service-call wait or a refused preparation (Server #1746).
fn delivery_refusal(task_id: &str, run_id: &str, reason: String) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"delivered":false,"task_id":task_id,"workflow_run_id":run_id,"request_id":null,
            "sequence":null,"call_kind":null,"sequence_span":null,"operation_sequence":null,
            "operation_sequence_span":null,"reason":reason}),
    }
}

fn validation_refusal(task_id: &str, run_id: &str, error: RuntimeError) -> RuntimeError {
    match error {
        RuntimeError::Refused { status: StatusCode::CONFLICT, reason } if VALIDATION_REASONS.contains(&reason) => {
            RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"delivered":false,"task_id":task_id,"workflow_run_id":run_id,"request_id":null,
                    "sequence":null,"call_kind":null,"sequence_span":null,"operation_sequence":null,
                    "operation_sequence_span":null,"reason":reason}),
            }
        }
        other => other,
    }
}

/// `WorkflowStepHistory::WORKFLOW_STEP_EVENT_TYPES` without activity starts
/// and heartbeats: each follows its own `ActivityScheduled` at the same
/// sequence, so neither changes a boundary's shape, and heartbeats are
/// unbounded.
const STEP_EVENTS: [&str; 30] = [
    "CancellationScopeOpened", "ActivityScheduled", "ActivityRetryScheduled", "ActivityCompleted", "ActivityFailed",
    "ActivityCancelled", "ActivityTimedOut", "ChildWorkflowScheduled", "ChildRunStarted", "ChildRunCompleted",
    "ChildRunFailed", "ChildRunCancelled", "ChildRunTerminated", "ServiceCallStarted", "ServiceCallCompleted",
    "ServiceCallFailed", "ServiceCallCancelled", "WorkflowContinuedAsNew", "ConditionWaitOpened",
    "ConditionWaitSatisfied", "ConditionWaitTimedOut", "SignalWaitOpened", "SignalApplied", "MemoUpserted",
    "SearchAttributesUpserted", "SideEffectRecorded", "VersionMarkerRecorded", "TimerScheduled", "TimerFired",
    "TimerCancelled",
];

/// The event numbers one read of `kept_events` covers.
const EVENT_PAGE: i64 = 2000;

/// The most child links or child calls one read fetches. Their IDs have gaps,
/// so these pages have a limit instead of an upper end.
const LINK_PAGE: usize = 2000;

/// The typed history a group or selection-handle member check reads: each
/// member's opening event and its resolutions, a service call's admission
/// (`callKindAt` names it), and selection outcomes.
pub(super) const MEMBER_EVENTS_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 AND event_type IN ('TimerScheduled','TimerFired','TimerCancelled','ActivityScheduled','ActivityCompleted','ActivityFailed','ActivityCancelled','ActivityTimedOut','ChildWorkflowScheduled','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalWaitOpened','SignalApplied','ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','SelectionResolved','SelectionOperationCancelled') ORDER BY sequence";

/// `CooperativeCancellationDelivery::callKindAt` for one event at a
/// selection handle's lone operation: the call kind a delivery there
/// prepares, the refusal for a kind Native does not prepare at a handle, or
/// `None` for an event that names no kind. A service call's admission is
/// `service_operation` (Server #1746, slice 8).
fn handle_member_kind(event_type: &str, payload: &Value) -> Option<std::result::Result<&'static str, &'static str>> {
    match event_type {
        "ActivityScheduled" => Some(Ok("activity")),
        "TimerScheduled" if payload["timer_kind"].is_null() || payload["timer_kind"] == "timer" => Some(Ok("timer")),
        "ServiceOperationScheduled" | "ServiceCallStarted" => Some(Ok("service_operation")),
        "TimerScheduled" | "ChildWorkflowScheduled" | "ConditionWaitOpened" | "SignalWaitOpened" => {
            Some(Err("cancellation_delivery_boundary_not_available"))
        }
        _ => None,
    }
}

/// `resolvedBeforeRequest`: a resolution at the member's sequence, or a
/// cancelled selection operation covering it, recorded before the request.
fn resolved_in(events: &[(i64, String, Value)], sequence: i64, request_sequence: i64) -> bool {
    events.iter().any(|(at, event_type, payload)| {
        *at < request_sequence
            && super::step_outcomes::resolves_call(event_type)
            && (payload["sequence"].as_i64() == Some(sequence)
                || (event_type == "SelectionOperationCancelled"
                    && payload["member_base_sequence"].as_i64().zip(payload["member_size"].as_i64())
                        .is_some_and(|(base, size)| base >= 1 && base <= sequence && size > sequence - base)))
    })
}

/// `WorkflowStepHistory::eventMatchesShape` for an activity or timer call.
fn matches_call_shape(call_kind: &str, event_type: &str, payload: &Value) -> bool {
    match call_kind {
        "activity" => {
            matches!(event_type, "ActivityScheduled" | "ActivityRetryScheduled" | "ActivityCompleted"
                | "ActivityFailed" | "ActivityCancelled" | "ActivityTimedOut")
                // `isLocalActivityEvent`
                && payload["execution_mode"] != "local"
                && payload["local_activity"] != true
        }
        // `WorkflowStepHistory::LOCAL_ACTIVITY`: the same events, marked local.
        "local_activity" => {
            matches!(event_type, "ActivityScheduled" | "ActivityRetryScheduled" | "ActivityCompleted"
                | "ActivityFailed" | "ActivityCancelled" | "ActivityTimedOut")
                && (payload["execution_mode"] == "local" || payload["local_activity"] == true)
        }
        // `WorkflowStepHistory::SERVICE_OPERATION`.
        "service_operation" => {
            matches!(event_type, "ServiceOperationScheduled" | "ServiceCallStarted" | "ServiceCallCompleted"
                | "ServiceCallFailed" | "ServiceCallCancelled")
        }
        "timer" => {
            matches!(event_type, "TimerScheduled" | "TimerFired" | "TimerCancelled")
                // `isPureTimerEvent`: a wait's timeout timer belongs to the wait.
                && !matches!(payload["timer_kind"].as_str(), Some("condition_timeout" | "signal_timeout"))
        }
        _ => false,
    }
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
    pub(super) fn cancellation_lease_expiry(&self, run: &DB::Row) -> Result<DateTime<Utc>> {
        if DB::optional_string(run, "cancellation_request_command_id")?.is_some() {
            let deadline = DB::optional_instant(run, "cancellation_deadline_at")?
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_deadline_missing"))?;
            Ok(deadline.min(now() + chrono::Duration::seconds(10)))
        } else {
            // PHP leases a workflow task for its configured DW_WORKFLOW_TASK_TIMEOUT.
            Ok(now() + chrono::Duration::seconds(self.workflow_task_lease_seconds))
        }
    }

    pub(super) fn cancellation_request(run: &DB::Row) -> Result<Option<Value>> {
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        Ok(Some(json!({"request_id":request_id,
            "requested_at":DB::optional_instant(run,"cancellation_requested_at")?.map(timestamp),
            "cleanup_deadline_at":DB::optional_instant(run,"cancellation_deadline_at")?.map(timestamp),
            "delivery_sequence":DB::optional_number(run,"cancellation_delivery_sequence")?,
            "delivered_at":DB::optional_instant(run,"cancellation_delivered_at")?.map(timestamp),
            "history_refresh_page_token":"MA=="})))
    }

    /// The completion guard for an explicit child or activity cancellation
    /// policy: protocol 1.20 (strictly `1.N` for an activity) and a
    /// cooperative claim, else PHP's 409 naming what is unavailable.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn cancellation_policy_guard(
        task: &DB::Row,
        task_id: &str,
        body: &Value,
        protocol: Option<&str>,
        strict_minor: bool,
        reason: &'static str,
        remediation: &'static str,
    ) -> Result<()> {
        let mut unavailable = Vec::new();
        if !protocol
            .and_then(|version| version.strip_prefix("1."))
            .filter(|minor| !strict_minor || !minor.contains('.'))
            .and_then(|minor| minor.parse::<u32>().ok())
            .is_some_and(|minor| minor >= 20)
        {
            unavailable.push("request_protocol");
        }
        if !Self::claim_supports_cancellation(task)? {
            unavailable.push("worker_claim_capability");
        }
        if unavailable.is_empty() {
            return Ok(());
        }
        Err(RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id": task_id, "workflow_task_attempt": body["workflow_task_attempt"],
                "worker_id": DB::optional_string(task, "lease_owner")?, "outcome": "rejected", "recorded": false,
                "reason": reason, "required_capability": "cooperative_cancellation",
                "minimum_protocol_version": "1.20", "requested_version": protocol, "unavailable": unavailable,
                "remediation": remediation}),
        })
    }

    pub(super) fn claim_supports_cancellation(task: &DB::Row) -> Result<bool> {
        let payload = DB::document_row(task, "payload")?;
        let claim = &payload[CLAIM_KEY];
        Ok(claim["task_id"] == DB::string(task, "id")?
            && claim["run_id"] == DB::string(task, "workflow_run_id")?
            && claim["namespace"] == DB::string(task, "namespace")?
            && claim["worker_id"].as_str() == DB::optional_string(task, "lease_owner")?.as_deref()
            && claim["lease_owner"].as_str()
                == DB::optional_string(task, "lease_owner")?.as_deref()
            && claim["attempt"].as_i64() == Some(DB::number(task, "attempt_count")?)
            && supports(
                &claim["capabilities"],
                claim["protocol_version"].as_str().unwrap_or(""),
            ))
    }

    pub(crate) async fn deliver_cancellation(
        &self,
        task_id: &str,
        body: Value,
        protocol: &str,
        codec: Arc<Semaphore>,
    ) -> Result<Value> {
        if !supports(&json!(["cooperative_cancellation"]), protocol) {
            return Err(refuse(
                StatusCode::CONFLICT,
                "cooperative_cancellation_not_supported",
            ));
        }
        reject_fields(
            &body,
            &[
                "lease_owner",
                "registration_token",
                "workflow_task_attempt",
                "request_id",
                "sequence",
                "call_kind",
                "sequence_span",
                "operation_sequence",
                "operation_sequence_span",
            ],
        )?;
        let request_id = super::text(&body, "request_id")?;
        let sequence = body["sequence"]
            .as_i64()
            .filter(|value| *value >= 1)
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_cancellation_delivery",
                )
            })?;
        let call_kind = super::text(&body, "call_kind")?;
        // `validateBoundarySyntax`: only a parallel boundary spans more than
        // one sequence, at most a command batch of them.
        let span = match body.get("sequence_span").filter(|v| !v.is_null()) {
            None => 1,
            Some(value) => value
                .as_i64()
                .filter(|span| (1..=PARALLEL_SPAN_LIMIT).contains(span) && sequence.checked_add(*span).is_some())
                .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"))?,
        };
        if !matches!(call_kind, "timer" | "child" | "parallel" | "selection_handle" | "condition" | "signal" | "activity" | "local_activity" | "service_operation") {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "cancellation_delivery_boundary_not_available",
            ));
        }
        // A selection handle names the operation range it awaits: an
        // operation sequence, and a span of at most a command batch.
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery");
        let operation_sequence = match body.get("operation_sequence").filter(|v| !v.is_null()) {
            None => None,
            Some(value) => Some(value.as_i64().filter(|value| *value >= 1).ok_or_else(invalid)?),
        };
        let operation_span = match body.get("operation_sequence_span").filter(|v| !v.is_null()) {
            None => 1,
            Some(value) => value
                .as_i64()
                .filter(|span| (1..=PARALLEL_SPAN_LIMIT).contains(span))
                .ok_or_else(invalid)?,
        };
        if (call_kind != "parallel" && span != 1)
            || (call_kind == "selection_handle") != operation_sequence.is_some()
            || (call_kind != "selection_handle" && operation_span != 1)
        {
            return Err(invalid());
        }
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::fence_credentialed(&mut tx, &task, &body).await?;
        if !Self::claim_supports_cancellation(&task)? {
            return Err(refuse(
                StatusCode::CONFLICT,
                "active_claim_cancellation_not_supported",
            ));
        }
        // The Server's guard for a delivery at a service call (Server #1746).
        if call_kind == "service_operation" && !Self::claim_supports_nexus_cancellation(&task)? {
            return Err(RuntimeError::Protocol { status: StatusCode::CONFLICT, response: json!({"delivered": false,
                "reason": super::service_calls::cancellation::NOT_SUPPORTED, "unavailable": ["active_claim_nexus_cancellation"]}) });
        }
        // `WorkerPollFence::isFresh`, with the configured stale window.
        let owner = super::text(&body, "lease_owner")?;
        if let Some(reason) = Self::lease_owner_refusal(&mut tx, &DB::string(&task, "namespace")?, owner, self.worker_stale_after_seconds).await? {
            return Err(refuse(StatusCode::CONFLICT, reason));
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        let run = Self::active_run(&mut tx, &run_id).await?;
        // `CooperativeCancellationDelivery::validate` refusals carry the
        // bridge's delivery body.
        let refusal = |error: RuntimeError| validation_refusal(task_id, &run_id, error);
        if DB::optional_string(&run, "cancellation_request_command_id")?.as_deref()
            != Some(request_id)
        {
            return Err(refusal(refuse(
                StatusCode::CONFLICT,
                "cancellation_request_mismatch",
            )));
        }
        if DB::optional_instant(&run, "cancellation_deadline_at")?
            .is_none_or(|deadline| deadline <= now())
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                "cancellation_deadline_expired",
            ));
        }
        let response = json!({"delivered":true,"task_id":task_id,"workflow_run_id":run_id,"request_id":request_id,
            "sequence":sequence,"call_kind":call_kind,"sequence_span":span,"operation_sequence":operation_sequence,
            "operation_sequence_span":operation_span,"reason":null});
        let requested=Self::query("SELECT sequence,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='CooperativeCancellationRequested' ORDER BY sequence LIMIT 1")
            .bind(&run_id).bind(request_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| refusal(refuse(StatusCode::CONFLICT,"cancellation_request_history_missing")))?;
        let request_sequence = DB::number(&requested, "sequence")?;
        let requested = DB::document_row(&requested, "payload")?;
        // `validateRootOperationMembership`: root delivery has no frozen
        // scoped inventory, so a scoped operation in its range needs scope
        // delivery.
        let (range_start, range_span) = match operation_sequence {
            Some(start) => (start, operation_span),
            None => (sequence, span),
        };
        if let Some(reason) = Self::root_operation_membership(&mut tx, &run_id, range_start, range_span).await? {
            return Err(RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: super::cancellation_scopes::enveloped(json!({"delivered":false,"task_id":task_id,"workflow_run_id":run_id,
                    "request_id":null,"sequence":null,"call_kind":null,"sequence_span":null,"operation_sequence":null,
                    "operation_sequence_span":null,"reason":reason})),
            });
        }
        if requested["workflow_command_id"] != request_id
            || requested["cancellation"]["request_id"] != request_id
        {
            return Err(refusal(refuse(
                StatusCode::CONFLICT,
                "cancellation_request_history_missing",
            )));
        }
        if let Some(delivery)=Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' ORDER BY sequence LIMIT 1")
            .bind(&run_id).fetch_optional(&mut *tx).await? {
            let payload=DB::document_row(&delivery,"payload")?;
            if payload["workflow_command_id"]!=request_id || payload["sequence"]!=sequence || payload["call_kind"]!=call_kind
                || payload["sequence_span"].as_i64().unwrap_or(1)!=span
                || payload["operation_sequence"].as_i64()!=operation_sequence
                || payload["operation_sequence_span"].as_i64().unwrap_or(1)!=operation_span
                || payload["cancellation"]!=requested["cancellation"] || DB::optional_number(&run,"cancellation_delivery_sequence")?!=Some(sequence) {
                return Err(refusal(refuse(StatusCode::CONFLICT,"cancellation_delivery_mismatch")));
            }
            Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(self.cancellation_lease_expiry(&run)?))
                .bind(task_id).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(response);
        }
        if DB::optional_number(&run, "cancellation_delivery_sequence")?.is_some() {
            return Err(refusal(refuse(
                StatusCode::CONFLICT,
                "cancellation_delivery_history_missing",
            )));
        }
        // `ServiceOperationCancellation::validateBoundary`: a delivery held
        // for a service call resumes only there, or at the selection handle
        // that held it (Server #1746).
        if let Some(reason) = Self::service_wait_boundary(&mut tx, &run, request_id, sequence, call_kind, operation_sequence, operation_span).await? {
            return Err(delivery_refusal(task_id, &run_id, reason.to_owned()));
        }
        let next = Self::authored_sequence(&mut tx, &run_id)
            .await?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        if sequence > next {
            return Err(refusal(refuse(
                StatusCode::CONFLICT,
                "cancellation_delivery_sequence_mismatch",
            )));
        }
        // Activities whose `wait_cancellation_completed` policy holds this
        // delivery until their workers acknowledge the stop (Server #958).
        let mut waits: Vec<String> = Vec::new();
        let mut waiting_for_child = false;
        let mut waiting_for_service: Option<Value> = None;
        if call_kind == "parallel" {
            // `parallelEligibility`; a boundary at the next sequence has no
            // authored member yet.
            if sequence < next {
                let members = Self::parallel_members(&mut tx, &run_id, sequence, span, request_sequence).await.map_err(refusal)?;
                waits.extend(Self::cancel_members(&mut tx, &run, request_id, task_id, &members).await.map_err(refusal)?);
            }
        } else if call_kind == "selection_handle" {
            // `validateCallBoundary` for a handle: it is awaited at the next
            // sequence, over an operation range already authored. A range of
            // one is eligible unless it resolved before the request; a wider
            // range is a parallel group.
            let start = operation_sequence.expect("a selection handle names its operation");
            if sequence != next || start >= next || operation_span > next - start {
                return Err(refusal(refuse(StatusCode::CONFLICT, "cancellation_delivery_sequence_mismatch")));
            }
            let members = if operation_span > 1 {
                Self::parallel_members(&mut tx, &run_id, start, operation_span, request_sequence).await.map_err(refusal)?
            } else {
                let Some(kind) = Self::member_kind(&mut tx, &run_id, start).await? else {
                    return Err(refusal(refuse(StatusCode::CONFLICT, "cancellation_delivery_sequence_mismatch")));
                };
                if Self::resolved_before(&mut tx, &run_id, start, request_sequence).await? {
                    return Err(refusal(refuse(StatusCode::CONFLICT, "cancellation_delivery_not_eligible")));
                }
                vec![(start, kind)]
            };
            if let [(member, "service_operation")] = members[..] {
                // `cancelOpenWaitAtSequence` for a lone service call, which
                // `callKindAt` names: prepared as a delivery at the call, and
                // a held wait binds this handle so the handle resumes it
                // (Server #1746, slice 8).
                match Self::prepare_service_operation_cancellation(&mut tx, &run, request_id, &requested["cancellation"], member, codec).await? {
                    Ok(wait) => waiting_for_service = wait.map(|mut wait| {
                        wait["boundary"] = super::service_calls::cancellation::held_boundary(sequence, call_kind, operation_sequence, operation_span);
                        wait
                    }),
                    Err(reason) => return Err(delivery_refusal(task_id, &run_id, reason)),
                }
            } else {
                waits.extend(Self::cancel_members(&mut tx, &run, request_id, task_id, &members).await.map_err(refusal)?);
            }
        } else if call_kind == "child" {
            if sequence < next {
                let boundary = Self::validate_child_cancellation_boundary(
                    &mut tx,
                    &run_id,
                    sequence,
                    request_sequence,
                )
                .await
                .map_err(refusal)?;
                // `ChildCancellation::prepare`: a waiting policy holds the
                // delivery and releases the claim until the child closes.
                waiting_for_child = boundary.policy != "abandon"
                    && Self::prepare_child_cancellation(&mut tx, &task, request_id, &requested["cancellation"], sequence, &boundary, codec).await?;
            }
        } else if call_kind == "service_operation" {
            // `validateCallBoundary`, then `ServiceOperationCancellation::prepare`:
            // the target the call started is asked to cancel, and the
            // delivery waits for the call to close (Server #1746).
            Self::validate_call_boundary(&mut tx, &run_id, sequence, call_kind, sequence < next, request_sequence)
                .await
                .map_err(refusal)?;
            if sequence < next {
                match Self::prepare_service_operation_cancellation(&mut tx, &run, request_id, &requested["cancellation"], sequence, codec).await? {
                    Ok(wait) => waiting_for_service = wait,
                    Err(reason) => return Err(delivery_refusal(task_id, &run_id, reason)),
                }
            }
        } else if call_kind == "activity" {
            // `validateCallBoundary`, then `cancelOpenWaitAtSequence` under
            // the activity's own cancellation policy: an open activity at the
            // sequence is cancelled under the request (or left running when
            // abandoned), and one that resolved after the request takes the
            // delivery as it is.
            Self::validate_call_boundary(&mut tx, &run_id, sequence, call_kind, sequence < next, request_sequence)
                .await
                .map_err(refusal)?;
            if sequence < next {
                waits.extend(Self::cancel_activity_member(&mut tx, &run_id, request_id, sequence).await.map_err(refusal)?);
            }
        } else if call_kind == "local_activity" {
            // A local activity runs inside the worker's own claim, and Native
            // records it only when that claim completes (`record_local_activity`).
            // So the boundary is the next sequence, which the call has not yet
            // authored, or a recorded local activity that resolved after the
            // request. Native holds no attempt to stop: the worker stops its
            // own callback, as PHP's `validateCallBoundary` expects.
            Self::validate_call_boundary(&mut tx, &run_id, sequence, call_kind, sequence < next, request_sequence)
                .await
                .map_err(refusal)?;
            // A prepared local attempt is open work under its own policy, as
            // `cancelOpenWaitAtSequence` treats an activity.
            if sequence < next {
                waits.extend(Self::cancel_activity_member(&mut tx, &run_id, request_id, sequence).await.map_err(refusal)?);
            }
        } else if matches!(call_kind, "condition" | "signal") {
            if sequence < next {
                Self::validate_wait_cancellation_boundary(&mut tx, &run_id, sequence, call_kind, request_sequence)
                    .await
                    .map_err(refusal)?;
            }
            // `cancelOpenWaitAtSequence`: a timed wait's pending timeout timer is
            // cancelled, as at a timer boundary.
            if let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(&run_id).bind(sequence).fetch_optional(&mut *tx).await?
                && DB::string(&timer, "status")? == "pending"
            {
                Self::cancel_root_timer(&mut tx, &run, request_id, &timer, Some(task_id), now()).await?;
            }
        } else {
            // A timer: `validateCallBoundary`, then `cancelOpenWaitAtSequence`
            // cancels it while pending. A wait's timeout timer is not a timer
            // boundary, and a timer that fired after the request takes the
            // delivery as it is.
            Self::validate_call_boundary(&mut tx, &run_id, sequence, call_kind, sequence < next, request_sequence)
                .await
                .map_err(refusal)?;
            if let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(&run_id).bind(sequence).fetch_optional(&mut *tx).await?
                && DB::string(&timer, "status")? == "pending"
            {
                Self::cancel_root_timer(&mut tx, &run, request_id, &timer, Some(task_id), now()).await?;
            }
        }
        if waiting_for_child || waiting_for_service.is_some() || !waits.is_empty() {
            let task_payload = DB::optional_document_row(&task, "payload")?;
            let turn = task_payload.as_ref().and_then(|payload| payload[super::workflow_turns::CLAIM_ORDINAL].as_i64());
            let at = now();
            Self::query("UPDATE workflow_runs SET status='waiting',last_progress_at=$1 WHERE id=$2")
                .bind(DB::bind_time(at)).bind(&run_id).execute(&mut *tx).await?;
            let reason = if let Some(wait) = waiting_for_service {
                // The released task holds the call it waits on.
                let mut held = task_payload.filter(Value::is_object).unwrap_or_else(|| json!({}));
                held[super::service_calls::cancellation::SERVICE_WAIT] = wait;
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL,payload=$1 WHERE id=$2")
                    .bind(DB::document(&held)).bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_service_operation"
            } else if waiting_for_child {
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                    .bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_child"
            } else {
                // The released workflow task retains the activity stop wait
                // so the final receipt can resume the run.
                let mut held = task_payload.filter(Value::is_object).unwrap_or_else(|| json!({}));
                held["cancellation_activity_wait"] = json!({"request_id":request_id,
                    "root_request_id":requested["cancellation"]["root_request_id"],
                    "cleanup_deadline_at":requested["cancellation"]["cleanup_deadline_at"],"execution_ids":waits});
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL,payload=$1 WHERE id=$2")
                    .bind(DB::document(&held)).bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_activity"
            };
            // The prerequisite wakes a different task. Close this writer's
            // turn in the same transaction as releasing its claim.
            if let Some(ordinal) = turn {
                Self::advance_workflow_turn(&mut tx, &run_id, ordinal, task_id).await?;
            }
            tx.summary_changed(&run_id);
            tx.commit().await?;
            self.wake.notify_waiters();
            return Ok(json!({"delivered":false,"task_id":task_id,"workflow_run_id":run_id,"request_id":null,
                "sequence":null,"call_kind":null,"sequence_span":null,"operation_sequence":null,
                "operation_sequence_span":null,"reason":reason,"claim_released":true}));
        }
        let at = now();
        let expires = self.cancellation_lease_expiry(&run)?;
        Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(expires))
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        let mut payload = json!({"workflow_command_id":request_id,"workflow_run_id":run_id,"sequence":sequence,"call_kind":call_kind,
            "cancellation":requested["cancellation"],"task":{"id":task_id,"type":"workflow","status":"leased",
                "available_at":DB::optional_instant(&task,"available_at")?,"leased_at":DB::optional_instant(&task,"leased_at")?,
                "lease_owner":DB::optional_string(&task,"lease_owner")?,"lease_expires_at":expires,
                "attempt_count":DB::number(&task,"attempt_count")?}});
        // PHP records `sequence_span` only beyond one sequence, and a
        // selection handle's operation range.
        if span != 1 {
            payload["sequence_span"] = json!(span);
        }
        if let Some(start) = operation_sequence {
            payload["operation_sequence"] = json!(start);
        }
        if operation_span != 1 {
            payload["operation_sequence_span"] = json!(operation_span);
        }
        Self::query("UPDATE workflow_runs SET cancellation_delivery_sequence=$1,cancellation_delivered_at=$2,last_progress_at=$3 WHERE id=$4")
            .bind(sequence).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut *tx).await?;
        // PHP records the delivery with the request's id, not its command,
        // so it carries no command snapshot or principal.
        Self::append_by_command_id(
            &mut tx,
            &run_id,
            "CooperativeCancellationDelivered",
            payload,
            Some(task_id),
            request_id,
        )
        .await?;
        tx.commit().await?;
        Ok(response)
    }

    /// `cancelOpenWaitAtSequence` for an activity under its own
    /// `cancellation_policy` (Server #958), `try_cancel` unless its options
    /// name another:
    /// - `try_cancel` cancels the live attempt and the delivery proceeds;
    /// - `wait_cancellation_completed` cancels it too, and returns the
    ///   execution while its worker has not acknowledged the stop;
    /// - `abandon` leaves the activity running, which needs its finite
    ///   schedule-to-close deadline (`ActivityAbandonment::prepare`).
    async fn cancel_activity_member(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        sequence: i64,
    ) -> Result<Option<String>> {
        let Some(activity) = Self::query("SELECT id,status,activity_options,schedule_to_close_deadline_at FROM activity_executions WHERE workflow_run_id=$1 AND sequence=$2")
            .bind(run_id).bind(sequence).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let execution = DB::string(&activity, "id")?;
        let policy = DB::optional_document_row(&activity, "activity_options")?
            .and_then(|options| options["cancellation_policy"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "try_cancel".to_owned());
        match policy.as_str() {
            "abandon" => {
                if matches!(DB::string(&activity, "status")?.as_str(), "pending" | "running")
                    && DB::optional_instant(&activity, "schedule_to_close_deadline_at")?.is_none()
                {
                    return Err(refuse(StatusCode::CONFLICT, "cancellation_activity_abandon_not_supported"));
                }
                Ok(None)
            }
            "wait_cancellation_completed" => {
                Self::deliver_activity_cancellation(tx, run_id, request_id, sequence, now()).await?;
                Ok((!Self::activity_cancellation_resolved(tx, run_id, request_id, &execution).await?).then_some(execution))
            }
            _ => {
                Self::deliver_activity_cancellation(tx, run_id, request_id, sequence, now()).await?;
                Ok(None)
            }
        }
    }

    /// `ActivityCancellationWait::resume`: after a stop receipt, a whole-run
    /// delivery held for its activities wakes with one ready workflow task,
    /// once every activity it waits on has resolved. Only while the run still
    /// waits on this request, before its cleanup deadline and before any
    /// delivery, and when no workflow task is open. Returns whether it woke.
    pub(super) async fn resume_activity_cancellation_wait(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        execution: &str,
        receipt_event: &str,
    ) -> Result<bool> {
        let Some(run) = Self::query("SELECT status,queue,cancellation_request_command_id,cancellation_deadline_at,cancellation_delivery_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(false);
        };
        if DB::string(&run, "status")? != "waiting"
            || DB::optional_string(&run, "cancellation_request_command_id")?.as_deref() != Some(request_id)
            || DB::optional_number(&run, "cancellation_delivery_sequence")?.is_some()
            || DB::optional_instant(&run, "cancellation_deadline_at")?.is_none_or(|deadline| deadline <= now())
        {
            return Ok(false);
        }
        if Self::turn_open(tx, run_id).await? {
            return Ok(false);
        }
        // The latest held delivery for this request names what it waits on.
        let mut waiting = None;
        for row in Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' ORDER BY created_at DESC,id DESC LIMIT 20")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            if payload["cancellation_activity_wait"]["request_id"] == request_id {
                waiting = Some(payload["cancellation_activity_wait"]["execution_ids"].clone());
                break;
            }
        }
        let Some(executions) = waiting.as_ref().and_then(Value::as_array) else {
            return Ok(false);
        };
        if !executions.iter().any(|id| id == execution) {
            return Ok(false);
        }
        for id in executions.iter().filter_map(Value::as_str) {
            if !Self::activity_cancellation_resolved(tx, run_id, request_id, id).await? {
                return Ok(false);
            }
        }
        let queue = DB::string(&run, "queue")?;
        Self::create_task_dispatched(tx, run_id, &queue, "workflow", json!({"resume_source_kind":"activity_cancellation_acknowledged",
            "resume_source_id":receipt_event,"workflow_command_id":request_id}), false).await?;
        Ok(true)
    }

    /// `ActivityCancellationCompletion::resolved` for one execution under
    /// the request: it resolved before this request cancelled it, it was
    /// cancelled before any attempt started or between two attempts, or the
    /// cancelled attempt's worker acknowledged the stop.
    pub(super) async fn activity_cancellation_resolved(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        execution: &str,
    ) -> Result<bool> {
        let mut attempt = None;
        let mut cancelled = false;
        for row in Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type IN ('ActivityCancelled','ActivityCancellationAcknowledged')")
            .bind(run_id).bind(request_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_execution_id"] != execution {
                continue;
            }
            match DB::string(&row, "event_type")?.as_str() {
                "ActivityCancelled" => {
                    cancelled = true;
                    attempt = payload["activity_attempt_id"].as_str()
                        .filter(|_| !super::cancellation_scopes::attempt_had_ended(&payload)).map(str::to_owned);
                }
                _ => {}
            }
        }
        let Some(attempt) = attempt.filter(|_| cancelled) else {
            return Ok(true);
        };
        let acknowledged = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='ActivityCancellationAcknowledged'")
            .bind(run_id).bind(request_id).fetch_all(&mut **tx).await?
            .iter()
            .filter_map(|row| DB::document_row(row, "payload").ok())
            .any(|payload| payload["activity_execution_id"] == execution && payload["activity_attempt_id"] == attempt.as_str());
        Ok(acknowledged)
    }

    /// `ActivityCancellation::record` for a cooperative request: the open
    /// execution at `sequence`, its current attempt and that attempt's own
    /// task are cancelled, and `ActivityCancelled` names the request. PHP
    /// 2.11.1 picks the execution's first task here, which for a retried
    /// activity is an earlier, closed one (Workflow #923); native cancels the
    /// live attempt's task, so its worker can acknowledge the stop.
    pub(super) async fn deliver_activity_cancellation(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        sequence: i64,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let Some(activity) = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND sequence=$2 AND status IN ('pending','running')")
            .bind(run_id).bind(sequence).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        let activity_id = DB::string(&activity, "id")?;
        let attempt_id = DB::optional_string(&activity, "current_attempt_id")?;
        Self::query("UPDATE activity_executions SET status='cancelled',closed_at=COALESCE(closed_at,$1) WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&activity_id).execute(&mut **tx).await?;
        let mut attempt_snapshot = Value::Null;
        let mut task_id = None;
        let local = DB::optional_document_row(&activity, "activity_options")?
            .is_some_and(|options| options["execution_mode"] == "local");
        if let Some(attempt_id) = &attempt_id {
            // Between two attempts, the last one keeps its own end.
            Self::query("UPDATE activity_attempts SET status='cancelled',lease_expires_at=NULL,closed_at=COALESCE(closed_at,$1) WHERE id=$2 AND activity_execution_id=$3 AND workflow_run_id=$4 AND status='running'")
                .bind(DB::bind_time(at)).bind(attempt_id).bind(&activity_id).bind(run_id).execute(&mut **tx).await?;
            let attempt = Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND activity_execution_id=$2 AND workflow_run_id=$3")
                .bind(attempt_id).bind(&activity_id).bind(run_id).fetch_one(&mut **tx).await?;
            let mut live = DB::string(&attempt, "workflow_task_id")?;
            if DB::string(&attempt, "status")? != "cancelled"
                && let Some(next) = Self::open_activity_tasks(tx, run_id, &activity_id).await?.pop()
            {
                live = next;
            }
            // A prepared local attempt's task is the workflow claim hosting
            // it: PHP cancels only an activity task, so that claim stays.
            // The task keeps its owner and attempt count, as PHP's does.
            if !local {
                Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE id=$1 AND workflow_run_id=$2 AND status IN ('ready','leased')")
                    .bind(&live).bind(run_id).execute(&mut **tx).await?;
            }
            attempt_snapshot = json!({"id":attempt_id,"activity_execution_id":activity_id,"task_id":live,
                "attempt_number":DB::number(&attempt,"attempt_number")?,"status":DB::string(&attempt,"status")?,
                "lease_owner":DB::optional_string(&attempt,"lease_owner")?,
                "started_at":DB::optional_instant(&attempt,"started_at")?,"closed_at":DB::optional_instant(&attempt,"closed_at")?});
            task_id = (!local).then_some(live);
        }
        let cancelled = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(&activity_id).fetch_one(&mut **tx).await?;
        let mut payload = Self::activity_payload(&cancelled)?;
        payload["workflow_command_id"] = json!(request_id);
        payload["activity_attempt_id"] = json!(attempt_id);
        payload["attempt_number"] = json!(DB::number(&cancelled, "attempt_count")?);
        payload["cancelled_at"] = json!(DB::optional_instant(&cancelled, "closed_at")?);
        payload["activity_attempt"] = attempt_snapshot;
        if local {
            payload["execution_mode"] = json!("local");
            payload["local_activity"] = json!(true);
            payload["workflow_task_id"] = Value::Null;
        }
        if let Some(task_id) = &task_id {
            let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_one(&mut **tx).await?;
            payload["task"] = Self::task_snapshot(&task)?;
        }
        // Recorded with the request's id, as the delivery itself is.
        Self::append_by_command_id(tx, run_id, "ActivityCancelled", payload, task_id.as_deref(), request_id).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    /// The members of the parallel group a delivery names, with their call
    /// kinds, under PHP's `parallelEligibility`. Every member must belong to
    /// the group at its index, or the boundary is a shape mismatch. The group
    /// is not eligible when a member failed, was cancelled or timed out
    /// before the request, when its selection resolved before the request,
    /// or when every member resolved before the request. Native authors
    /// timer and activity members only; any other member kind keeps the
    /// earlier refusal. A service call carries no group path, as in the
    /// engine, so a span that covers one is a shape mismatch.
    async fn parallel_members(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sequence: i64,
        span: i64,
        request_sequence: i64,
    ) -> Result<Vec<(i64, &'static str)>> {
        let mismatch = || refuse(StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch");
        let not_eligible = || refuse(StatusCode::CONFLICT, "cancellation_delivery_not_eligible");
        let unavailable = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "cancellation_delivery_boundary_not_available");
        let events = Self::member_events(tx, run_id, sequence, span).await?;
        let mut members = Vec::new();
        let mut group_id = None;
        let mut all_resolved = true;
        for offset in 0..span {
            let member = sequence + offset;
            let mut scheduled = None;
            for (_, event_type, payload) in &events {
                if payload["sequence"].as_i64() != Some(member) {
                    continue;
                }
                match event_type.as_str() {
                    "TimerScheduled" | "ActivityScheduled" if scheduled.is_none() => {
                        let kind = if event_type == "TimerScheduled" { "timer" } else { "activity" };
                        scheduled = Some((kind, payload.clone()));
                    }
                    "ChildWorkflowScheduled" | "ConditionWaitOpened" | "SignalWaitOpened" => return Err(unavailable()),
                    _ => {}
                }
            }
            let (kind, scheduled) = scheduled.ok_or_else(mismatch)?;
            let path = scheduled["parallel_group_path"].as_array().ok_or_else(mismatch)?;
            let group = path
                .iter()
                .find(|group| {
                    group["parallel_group_base_sequence"].as_i64() == Some(sequence)
                        && group["parallel_group_size"].as_i64() == Some(span)
                })
                .ok_or_else(mismatch)?;
            if group["parallel_group_index"].as_i64() != Some(offset)
                || group_id.get_or_insert_with(|| group["parallel_group_id"].clone()) != &group["parallel_group_id"]
            {
                return Err(mismatch());
            }
            all_resolved &= resolved_in(&events, member, request_sequence);
            if events.iter().any(|(at, event_type, payload)| {
                *at < request_sequence
                    && payload["sequence"].as_i64() == Some(member)
                    && matches!(event_type.as_str(), "ActivityFailed" | "ActivityCancelled" | "ActivityTimedOut"
                        | "ChildRunFailed" | "ChildRunCancelled" | "ChildRunTerminated")
            }) {
                return Err(not_eligible());
            }
            members.push((member, kind));
        }
        if events.iter().any(|(at, event_type, payload)| {
            *at < request_sequence && event_type == "SelectionResolved" && payload["selection_group_id"] == group_id.clone().unwrap_or(Value::Null)
        }) || all_resolved
        {
            return Err(not_eligible());
        }
        Ok(members)
    }

    /// The events a statement selects that `keep` wants, as history sequence,
    /// type and payload. A check reads a long history in pages and holds only
    /// what belongs to the step it looks at (Server #2091).
    async fn kept_events(tx: &mut Transaction<'_, DB>, run_id: &str, sql: &'static str, keep: impl Fn(&str, &Value) -> bool)
        -> Result<Vec<(i64, String, Value)>>
    {
        let last = tx.last_history_sequence(run_id).await?;
        let (mut kept, mut after) = (Vec::new(), 0);
        while after < last {
            let rows = Self::query(sql).bind(run_id).bind(after).bind(after + EVENT_PAGE).fetch_all(&mut **tx).await?;
            after += EVENT_PAGE;
            for row in &rows {
                let (kind, payload) = (DB::string(row, "event_type")?, DB::document_row(row, "payload")?);
                if keep(&kind, &payload) {
                    kept.push((DB::number(row, "sequence")?, kind, payload));
                }
            }
        }
        Ok(kept)
    }

    /// The typed history a member check reads: the events of the `span` steps
    /// from `sequence` on, and every selection outcome.
    async fn member_events(tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64, span: i64) -> Result<Vec<(i64, String, Value)>> {
        Self::kept_events(tx, run_id, MEMBER_EVENTS_SQL, |kind, payload| {
            matches!(kind, "SelectionResolved" | "SelectionOperationCancelled")
                || payload["sequence"].as_i64().is_some_and(|step| step >= sequence && step - sequence < span)
        })
        .await
    }

    /// `callKindAt` for a selection handle's lone operation, the first typed
    /// step at the sequence (`handle_member_kind`).
    async fn member_kind(tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64) -> Result<Option<&'static str>> {
        for (_, event_type, payload) in Self::member_events(tx, run_id, sequence, 1).await? {
            if payload["sequence"].as_i64() != Some(sequence) {
                continue;
            }
            match handle_member_kind(&event_type, &payload) {
                Some(Ok(kind)) => return Ok(Some(kind)),
                Some(Err(reason)) => return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, reason)),
                None => {}
            }
        }
        Ok(None)
    }

    /// `resolvedBeforeRequest` for one member.
    async fn resolved_before(tx: &mut Transaction<'_, DB>, run_id: &str, sequence: i64, request_sequence: i64) -> Result<bool> {
        Ok(resolved_in(&Self::member_events(tx, run_id, sequence, 1).await?, sequence, request_sequence))
    }

    /// `cancelOpenWaitAtSequence` for each member, in sequence order: a
    /// pending timer is cancelled, and an open activity is handled under its
    /// own cancellation policy. Returns the activities the delivery waits on.
    async fn cancel_members(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        request_id: &str,
        task_id: &str,
        members: &[(i64, &'static str)],
    ) -> Result<Vec<String>> {
        let run_id = DB::string(run, "id")?;
        let mut waits = Vec::new();
        for (member, kind) in members {
            if *kind == "activity" {
                waits.extend(Self::cancel_activity_member(tx, &run_id, request_id, *member).await?);
            } else if let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(&run_id).bind(*member).fetch_optional(&mut **tx).await?
                && DB::string(&timer, "status")? == "pending"
            {
                Self::cancel_root_timer(tx, run, request_id, &timer, Some(task_id), now()).await?;
            }
        }
        Ok(waits)
    }

    /// `validateCallBoundary` for an activity or timer call. Every typed step
    /// at the sequence must have the call's shape
    /// (`WorkflowStepHistory::assertCompatible`), and an authored sequence
    /// must have typed history (`assertTypedHistoryRecorded`); either fault is
    /// a shape mismatch. Then a call that resolved before the request is not
    /// eligible (`resolvedBeforeRequest`). The next sequence may be a call not
    /// yet authored.
    async fn validate_call_boundary(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sequence: i64,
        call_kind: &str,
        authored: bool,
        request_sequence: i64,
    ) -> Result<()> {
        let events = Self::kept_events(tx, run_id, "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 AND event_type IN ('CancellationScopeOpened','ActivityScheduled','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityCancelled','ActivityTimedOut','ChildWorkflowScheduled','ChildRunStarted','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','WorkflowContinuedAsNew','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalWaitOpened','SignalApplied','MemoUpserted','SearchAttributesUpserted','SideEffectRecorded','VersionMarkerRecorded','TimerScheduled','TimerFired','TimerCancelled','SelectionResolved','SelectionOperationCancelled') ORDER BY sequence",
            |kind, payload| kind == "SelectionOperationCancelled" || payload["sequence"].as_i64() == Some(sequence)).await?;
        let (mut typed, mut conflicting, mut resolved) = (false, false, false);
        for (at_history, kind, payload) in &events {
            let at = payload["sequence"].as_i64() == Some(sequence);
            if at && STEP_EVENTS.contains(&kind.as_str()) {
                typed = true;
                conflicting |= !matches_call_shape(call_kind, kind, payload);
            }
            // A cancelled selection operation resolves each member it spans.
            let covered = at
                || (kind == "SelectionOperationCancelled"
                    && payload["member_base_sequence"].as_i64().zip(payload["member_size"].as_i64())
                        .is_some_and(|(base, size)| base >= 1 && base <= sequence && size > sequence - base));
            resolved |= covered
                && super::step_outcomes::resolves_call(kind)
                && *at_history < request_sequence;
        }
        if conflicting || (authored && !typed) {
            return Err(refuse(StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch"));
        }
        if resolved {
            return Err(refuse(StatusCode::CONFLICT, "cancellation_delivery_not_eligible"));
        }
        Ok(())
    }

    /// `validateCallBoundary` for a condition or signal wait: the authored
    /// step at the sequence must be that wait (a timed wait's timeout timer
    /// belongs to it), and it must not have resolved before the request.
    async fn validate_wait_cancellation_boundary(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sequence: i64,
        call_kind: &str,
        request_sequence: i64,
    ) -> Result<()> {
        let (opened, timeout_kind) = if call_kind == "condition" {
            ("ConditionWaitOpened", "condition_timeout")
        } else {
            ("SignalWaitOpened", "signal_timeout")
        };
        let mismatch = || refuse(StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch");
        let events = Self::kept_events(tx, run_id, "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 AND event_type IN ('TimerScheduled','ActivityScheduled','ChildWorkflowScheduled','ConditionWaitOpened','SignalWaitOpened','VersionMarkerRecorded','SideEffectRecorded','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalApplied','TimerFired','TimerCancelled') ORDER BY sequence",
            |_, payload| payload["sequence"].as_i64() == Some(sequence)).await?;
        let mut found = false;
        for (at_history, kind, payload) in &events {
            match kind.as_str() {
                kind if kind == opened => found = true,
                "TimerScheduled" if payload["timer_kind"] == timeout_kind => {}
                "ConditionWaitSatisfied" | "ConditionWaitTimedOut" | "SignalApplied" | "TimerFired" | "TimerCancelled" => {
                    if *at_history < request_sequence {
                        return Err(refuse(StatusCode::CONFLICT, "cancellation_delivery_not_eligible"));
                    }
                }
                _ => return Err(mismatch()),
            }
        }
        if found { Ok(()) } else { Err(mismatch()) }
    }

    async fn validate_child_cancellation_boundary(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sequence: i64,
        request_sequence: i64,
    ) -> Result<super::child_cancellation::ChildBoundary> {
        let mismatch = || refuse(StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch");
        // One link per run of the call: a retried child
        // (`startChildRetryIfAvailable`) and a child that continues as new each
        // add one, and the call names the current run.
        let mut links = Vec::new();
        loop {
            let after = links.last().map(|link| DB::string(link, "id")).transpose()?.unwrap_or_default();
            let page = Self::query("SELECT * FROM workflow_links WHERE parent_workflow_run_id=$1 AND sequence=$2 AND link_type='child_workflow' AND id>$3 ORDER BY id LIMIT 2000")
                .bind(run_id).bind(sequence).bind(after).fetch_all(&mut **tx).await?;
            let last = page.len() < LINK_PAGE;
            links.extend(page);
            if last {
                break;
            }
        }
        if links.is_empty() {
            return Err(mismatch());
        }
        let call = Self::query("SELECT child_workflow_type,child_workflow_class,resolved_child_run_id,metadata FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2")
            .bind(run_id).bind(sequence).fetch_one(&mut **tx).await?;
        let metadata = DB::document_row(&call, "metadata")?;
        let call_id = metadata["child_call_id"].as_str().map(str::to_owned).ok_or_else(mismatch)?;
        if links.len() > 1 && !Self::child_call_moved(&metadata) {
            return Err(mismatch());
        }
        let current_run = DB::optional_string(&call, "resolved_child_run_id")?.ok_or_else(mismatch)?;
        let mut current = None;
        let mut by_id = HashMap::with_capacity(links.len());
        for link in &links {
            if DB::string(link, "child_workflow_run_id")? == current_run {
                current = Some(link);
            }
            by_id.insert(DB::string(link, "id")?, link);
        }
        let first = by_id.get(&call_id).copied();
        let (current, first) = (current.ok_or_else(mismatch)?, first.ok_or_else(mismatch)?);
        let (parent_close, cancellation) = Self::child_link_policies(tx, current).await?.ok_or_else(mismatch)?;
        let events = Self::kept_events(tx, run_id, "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 AND event_type IN ('ChildWorkflowScheduled','ChildRunStarted','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated') ORDER BY sequence",
            |_, payload| payload["sequence"].as_i64() == Some(sequence)).await?;
        let mut scheduled = false;
        let mut started_links = HashSet::new();
        let mut resolved_before_request = false;
        for (at_history, kind, payload) in events {
            if matches!(kind.as_str(), "ChildWorkflowScheduled" | "ChildRunStarted") {
                // The call's first event names the first link; each started
                // event names its own attempt's link and run.
                let link = if kind == "ChildWorkflowScheduled" {
                    first
                } else {
                    let named = payload["workflow_link_id"].as_str().unwrap_or_default();
                    by_id.get(named).copied().ok_or_else(mismatch)?
                };
                let link_id = DB::string(link, "id")?;
                // The `ChildRunStarted` of a retry, and of a child that
                // continued as new, comes without the call's cancellation policy.
                let later = kind == "ChildRunStarted" && link_id != call_id;
                if payload["workflow_link_id"] != link_id.as_str()
                    || payload["child_call_id"] != call_id.as_str()
                    || payload["child_workflow_instance_id"]
                        != DB::string(link, "child_workflow_instance_id")?
                    || payload["child_workflow_run_id"]
                        != DB::string(link, "child_workflow_run_id")?
                    // A child may continue as another workflow type; the call
                    // keeps the one it started with.
                    || (!later
                        && (payload["child_workflow_type"] != DB::string(&call, "child_workflow_type")?
                            || payload["child_workflow_class"] != DB::string(&call, "child_workflow_class")?))
                    || payload["parent_close_policy"] != parent_close.as_str()
                    || (payload["cancellation_policy"] != cancellation.as_str()
                        && !(later && payload.get("cancellation_policy").is_none()))
                    || payload.get("child_workflow").is_some()
                {
                    return Err(mismatch());
                }
                if payload
                    .get("cancellation_scope_id")
                    .is_some_and(|scope| scope != "root")
                {
                    return Err(refuse(
                        StatusCode::CONFLICT,
                        "cancellation_delivery_requires_scope",
                    ));
                }
                if kind == "ChildWorkflowScheduled" {
                    if scheduled {
                        return Err(mismatch());
                    }
                    scheduled = true;
                } else {
                    if !started_links.insert(link_id) {
                        return Err(mismatch());
                    }
                }
            } else if at_history < request_sequence {
                resolved_before_request = true;
            }
        }
        if !scheduled || !started_links.contains(&DB::string(current, "id")?) {
            return Err(mismatch());
        }
        if resolved_before_request {
            return Err(refuse(
                StatusCode::CONFLICT,
                "cancellation_delivery_not_eligible",
            ));
        }
        Ok(super::child_cancellation::ChildBoundary {
            child_instance: DB::string(current, "child_workflow_instance_id")?,
            child_run: DB::string(current, "child_workflow_run_id")?,
            policy: cancellation,
        })
    }

    async fn root_operation_membership(tx: &mut Transaction<'_, DB>, run_id: &str, start: i64, span: i64) -> Result<Option<&'static str>> {
        for (_, kind, payload) in Self::kept_events(tx, run_id, "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ServiceCallStarted','ConditionWaitOpened','SignalWaitOpened') ORDER BY sequence",
            |_, payload| payload["sequence"].as_i64().is_some_and(|step| step >= start && step - start < span)).await?
        {
            let descriptor = match kind.as_str() {
                "ActivityScheduled" => payload.get("activity"),
                "TimerScheduled" => payload.get("timer"),
                "ChildWorkflowScheduled" => payload.get("child_workflow"),
                "ServiceCallStarted" => payload.get("service_operation"),
                _ => None,
            };
            if descriptor.is_some_and(|descriptor| !descriptor.is_object() && descriptor.as_array().is_none_or(|items| !items.is_empty())) {
                return Ok(Some("cancellation_delivery_scope_membership_invalid"));
            }
            let nested = descriptor.and_then(|descriptor| descriptor.get("cancellation_scope_id"));
            let scope = match (payload.get("cancellation_scope_id"), nested) {
                (Some(flat), _) => flat,
                (None, Some(nested)) => nested,
                (None, None) => continue,
            };
            let Some(scope) = scope.as_str().filter(|scope| !scope.is_empty()) else {
                return Ok(Some("cancellation_delivery_scope_membership_invalid"));
            };
            if nested.is_some_and(|nested| nested != scope) {
                return Ok(Some("cancellation_delivery_scope_membership_invalid"));
            }
            if scope != super::cancellation_scopes::ROOT {
                return Ok(Some("cancellation_delivery_requires_scope"));
            }
        }
        Ok(None)
    }

    async fn cancel_root_timer(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        request_id: &str,
        timer: &DB::Row,
        task_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        let namespace = DB::string(run, "namespace")?;
        let timer_id = DB::string(timer, "id")?;
        Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE id=$1")
            .bind(&timer_id)
            .execute(&mut **tx)
            .await?;
        for timer_task in Self::query(DB::TIMER_TASK_SQL)
            .bind(&run_id)
            .bind(&timer_id)
            .bind(&namespace)
            .fetch_all(&mut **tx)
            .await?
        {
            Self::query(
                "UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE id=$1",
            )
            .bind(DB::string(&timer_task, "id")?)
            .execute(&mut **tx)
            .await?;
        }
        let payload = Self::timer_cancellation_payload(tx, &run_id, timer, at).await?;
        Self::append_by_command_id(tx, &run_id, "TimerCancelled", payload, task_id, request_id).await
    }

    pub(super) async fn finish_root_cancellation(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: Option<&DB::Row>,
    ) -> Result<()> {
        // Deadline-triggered cleanup (Server #1201) always ends timed out,
        // with its outcome beside the timeout; on an opted-in run a user's
        // request still open at the hard deadline loses to the timeout.
        if let Some(closing) = Self::cooperative_timeout_closing(tx, run, now()).await? {
            let control;
            let task = match task {
                Some(task) => task,
                None => {
                    control = Self::timeout_cleanup_control_task(tx, run, "cleanup_deadline_expired").await?;
                    &control
                }
            };
            Self::time_out_run_with(tx, run, task, &Value::Null, Some(closing)).await?;
            return Ok(());
        }
        let run_id = DB::string(run, "id")?;
        let task_id = task.map(|task| DB::string(task, "id")).transpose()?;
        let task_id = task_id.as_deref();
        let request_id = DB::optional_string(run, "cancellation_request_command_id")?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_request_missing"))?;
        let deadline = DB::optional_instant(run, "cancellation_deadline_at")?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_deadline_missing"))?;
        // The cancelled close takes every open activity and timer with it,
        // except an activity that keeps its abandon authority (Server #971):
        // it stays open, with its task, until its own outcome or deadline.
        let mut activities = Vec::new();
        let mut abandoned_tasks = Vec::new();
        for activity in Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND status IN ('pending','running') ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?
        {
            if !Self::abandoned_activity_allowed(&mut **tx, run, &activity).await? {
                activities.push(activity);
                continue;
            }
            if let Some(task) = Self::query(DB::ACTIVITY_OPEN_TASK_SQL).bind(&run_id).bind(DB::string(&activity, "id")?)
                .fetch_optional(&mut **tx).await?
            {
                abandoned_tasks.push(DB::string(&task, "id")?);
            }
        }
        let timers=Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        let delivery=Self::query("SELECT id,workflow_command_id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' ORDER BY sequence LIMIT 1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let mut delivery_id = None;
        let mut delivery_sequence = None;
        if let Some(delivery) = delivery {
            let payload = DB::document_row(&delivery, "payload")?;
            let sequence = payload["sequence"].as_i64();
            if DB::optional_string(&delivery, "workflow_command_id")?.as_deref()
                == Some(request_id.as_str())
                && payload["workflow_command_id"] == request_id
                && sequence.is_some()
                && sequence == DB::optional_number(run, "cancellation_delivery_sequence")?
            {
                delivery_id = Some(DB::string(&delivery, "id")?);
                delivery_sequence = sequence;
            }
        }
        let at = now();
        let expired = at >= deadline;
        let outcome = if expired {
            "deadline_expired"
        } else if delivery_id.is_some() {
            "completed"
        } else if DB::optional_number(run, "cancellation_delivery_sequence")?.is_none() {
            "not_delivered"
        } else {
            "unavailable"
        };
        let reason = if expired {
            "Cooperative cancellation cleanup deadline expired."
        } else {
            "Cooperative cancellation completed."
        };
        if abandoned_tasks.is_empty() {
            Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE workflow_run_id=$1 AND status IN ('ready','leased')")
                .bind(&run_id).execute(&mut **tx).await?;
        } else {
            for task in Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased') ORDER BY id")
                .bind(&run_id).fetch_all(&mut **tx).await?
            {
                let task_id = DB::string(&task, "id")?;
                if !abandoned_tasks.contains(&task_id) {
                    Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE id=$1")
                        .bind(&task_id).execute(&mut **tx).await?;
                }
            }
        }
        Self::query("UPDATE workflow_tasks SET lease_expires_at=NULL WHERE workflow_run_id=$1 AND status='completed'")
            .bind(&run_id).execute(&mut **tx).await?;
        Self::query("UPDATE activity_attempts SET lease_expires_at=NULL WHERE workflow_run_id=$1 AND status='completed'")
            .bind(&run_id).execute(&mut **tx).await?;
        Self::cancel_open_activities(tx, &run_id, Some(&request_id), activities, at, None).await?;
        for timer in timers {
            Self::cancel_root_timer(tx, run, &request_id, &timer, task_id, at).await?;
        }
        let failure_id = id();
        let message = format!("Workflow cancelled: {reason}");
        Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,'cancelled','cancelled',FALSE,'',$4,'',0,'',$5,$6)")
            .bind(&failure_id).bind(&run_id).bind(&run_id).bind(super::workflow_failures::stored_message(&message).as_ref())
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET status='cancelled',closed_reason='cancelled',output=NULL,closed_at=$1,last_progress_at=$2 WHERE id=$3")
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        let terminal = json!({"workflow_command_id":request_id,
            "workflow_instance_id":DB::string(run,"workflow_instance_id")?,"workflow_run_id":run_id,"failure_id":failure_id,
            "failure_category":"cancelled","closed_reason":"cancelled","exception_type":super::failure_commands::WORKFLOW_CANCELLED,"message":message,"reason":reason,
            "cancellation_cleanup":{"request_id":request_id,"outcome":outcome,"cleanup_deadline_at":timestamp(deadline),
                "delivery_history_event_id":delivery_id,"delivery_sequence":delivery_sequence,"finished_at":timestamp(at)}});
        Self::append_by_command_id(tx, &run_id, "WorkflowCancelled", terminal.clone(), task_id, &request_id).await?;
        Self::close_pending_updates(tx, &run_id, task).await?;
        Self::enforce_parent_close_policies(tx, run, "cancelled", 0).await?;
        Self::resolve_child(
            tx,
            run,
            super::children::ChildResolution::Cancelled(&terminal),
            at,
        )
        .await
    }

    pub(super) async fn expire_cooperative_deadlines(&self) -> Result<()> {
        if Self::query(COOPERATIVE_DEADLINES_EXPIRED)
            .bind(DB::bind_time(now()))
            .fetch_optional(&self.pool)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let mut tx = self.begin().await?;
        for run in Self::query(COOPERATIVE_DEADLINES_EXPIRED)
            .bind(DB::bind_time(now()))
            .fetch_all(&mut *tx)
            .await?
        {
            if DB::optional_instant(&run, "cancellation_deadline_at")?
                .is_some_and(|deadline| deadline <= now())
            {
                Self::finish_root_cancellation(&mut tx, &run, None).await?;
                tx.summary_changed(&DB::string(&run, "id")?);
            }
        }
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(())
    }

    /// `CooperativeCancellationPolicy::resumeUndeliveredRequest`: after a
    /// cooperative claim completes, an undelivered request gets a workflow
    /// task when none is open. The new task is reported with the tasks the
    /// completion created.
    pub(super) async fn resume_undelivered_cancellation(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        queue: &str,
    ) -> Result<Option<String>> {
        if !Self::claim_supports_cancellation(task)? {
            return Ok(None);
        }
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(run_id)
            .fetch_one(&mut **tx)
            .await?;
        if !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) || DB::optional_number(&run, "cancellation_delivery_sequence")?.is_some()
            || DB::optional_instant(&run, "cancellation_deadline_at")?
                .is_none_or(|deadline| deadline <= now())
        {
            return Ok(None);
        }
        let Some(request_id) = DB::optional_string(&run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        // An update's task doesn't deliver the request (Server #2063).
        if !Self::turn_open(tx, run_id).await? {
            return Self::create_task(tx,run_id,queue,"workflow",json!({"resume_source_kind":"cancellation_request",
                "resume_source_id":request_id,"workflow_command_id":request_id})).await.map(Some);
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_cancellation(
        &self,
        workflow_id: &str,
        selected_run: Option<&str>,
        reason: Option<String>,
        budget: i64,
        codec: Arc<Semaphore>,
        context: Option<Value>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let mut tx = self.begin().await?;
        let instance = Self::query(
            "SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2",
        )
        .bind(workflow_id)
        .bind(self.namespace.as_ref())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let current = DB::string(&instance, "current_run_id")?;
        let run_id = selected_run.unwrap_or(&current);
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
            .bind(run_id).bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND,"run_not_found"))?;
        if run_id != current {
            return Err(refuse(StatusCode::CONFLICT, "selected_run_not_current"));
        }
        // A Waterline v1 projection is read-only; its v1 runtime owns execution.
        if DB::optional_string(&run, "import_source")?.as_deref() == Some(super::waterline_import::IMPORT_SOURCE) {
            return Err(super::RuntimeError::Protocol { status: StatusCode::CONFLICT, response: json!({
                "reason": "legacy_v1_operation_not_supported",
                "message": "Imported legacy workflows do not support cooperative cancellation."}) });
        }
        let run_status = DB::string(&run, "status")?;
        let response = |duplicate: bool, pending: Value| {
            json!({"workflow_id":workflow_id,"run_id":run_id,
            "accepted":true,"duplicate":duplicate,"run_status":run_status,
            "cancellation_request":pending})
        };
        // Read the original durable receipt before checking terminal state or
        // current registrations. A duplicate never creates a new budget.
        if let Some(pending) = Self::cancellation_request(&run)? {
            // During timeout cleanup (Server #1201) the user's request is
            // audited beside the engine's, which it neither replaces nor
            // renews.
            if matches!(run_status.as_str(), "pending" | "running" | "waiting")
                && Self::active_timeout_cleanup(&mut tx, &run).await?.is_some()
            {
                self.audit_timeout_cleanup_request(&mut tx, &run, reason, codec, context, if selected_run.is_some() { "run" } else { "instance" }).await?;
                tx.commit().await?;
            }
            return Ok((StatusCode::OK, response(true, pending)));
        }
        if !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) {
            return Err(refuse(StatusCode::CONFLICT, "run_not_active"));
        }
        // The Server's `NexusCooperativeCancellationPolicy::requestUnavailable`
        // (Server #1746): an open sync service call must be able to carry the
        // request to the target it started.
        if let Some((status, mut response)) = self.nexus_request_unavailable(&mut tx, &run).await? {
            response["message"] = json!(if status == StatusCode::SERVICE_UNAVAILABLE {
                "The original Nexus target has no eligible live workflow Worker. Retry after its Worker becomes available. No cancellation was accepted."
            } else {
                "The original Nexus call requires an installed cooperative runtime and a capable workflow Worker. See the call and Worker diagnostics."
            });
            return Err(RuntimeError::Protocol { status, response });
        }
        let claims = Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='leased' AND lease_expires_at>$2 ORDER BY id LIMIT 1001")
            .bind(run_id).bind(DB::bind_time(now())).fetch_all(&mut *tx).await?;
        if claims.len() > 1000 {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "cancellation_inventory_exceeds_budget",
            ));
        }
        for claim in claims {
            if !Self::claim_supports_cancellation(&claim)? {
                return Err(RuntimeError::Protocol {
                    status: StatusCode::CONFLICT,
                    response: json!({
                    "reason":"active_claim_cancellation_not_supported","task_id":DB::string(&claim,"id")?,
                    "workflow_task_attempt":DB::number(&claim,"attempt_count")?}),
                });
            }
        }
        // Parent-child links only: the link between a run and the run it
        // continued as, or was redriven into, propagates no cancellation
        // (Server #2088).
        // A child call has a link per run of the child. The latest stands for
        // the call.
        let (mut links, mut after) = (BTreeMap::new(), String::new());
        loop {
            let page = Self::query("SELECT * FROM workflow_links WHERE link_type='child_workflow' AND (parent_workflow_run_id=$1 OR child_workflow_run_id=$2) AND id>$3 ORDER BY id LIMIT 2000")
                .bind(run_id).bind(run_id).bind(&after).fetch_all(&mut *tx).await?;
            let last = page.len() < LINK_PAGE;
            for link in page {
                after = DB::string(&link, "id")?;
                links.insert((DB::string(&link, "parent_workflow_run_id")?, DB::optional_number(&link, "sequence")?), link);
            }
            if last {
                break;
            }
        }
        let mut unsupported_child = false;
        // The run's own calls, read together: one query each would hold the
        // transition lock for long in a run with thousands of children.
        let (mut checked, mut after) = (HashSet::new(), 0);
        let mut more = links.keys().any(|(parent, _)| parent == run_id);
        while more && !unsupported_child {
            let calls = Self::query("SELECT * FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND id>$2 ORDER BY id LIMIT 2000")
                .bind(run_id).bind(after).fetch_all(&mut *tx).await?;
            for call in &calls {
                after = DB::number(call, "id")?;
                let sequence = DB::number(call, "sequence")?;
                // A second call at a sequence leaves neither to rely on.
                unsupported_child |= checked.contains(&sequence);
                if let Some(link) = links.remove(&(run_id.to_owned(), Some(sequence))) {
                    checked.insert(sequence);
                    unsupported_child |= DB::string(&link, "child_workflow_run_id")? == run_id
                        || Self::child_call_policies(&link, call)?.is_none();
                }
            }
            more = calls.len() == LINK_PAGE;
        }
        // What is left is the call that started this run, or a link of the
        // run without a call.
        for link in links.values() {
            if unsupported_child {
                break;
            }
            unsupported_child = DB::string(link, "parent_workflow_run_id")? == DB::string(link, "child_workflow_run_id")?
                || Self::child_link_policies(&mut tx, link).await?.is_none();
        }
        // Open activities no longer block a request: the workflow delivers it
        // to each activity it awaits (`call_kind: activity`), as PHP's does.
        if unsupported_child {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "cooperative_cancellation_propagation_not_available",
            ));
        }
        let request_id = id();
        let at = now();
        // An opted-in run's hard deadline caps every cleanup budget.
        let deadline = Self::timeout_cleanup_capped_deadline(&mut tx, &run, at + chrono::Duration::seconds(budget)).await?;
        // The authenticated request's context; a direct call records the
        // legacy administrator.
        let command_context = context.unwrap_or_else(|| json!({"caller":{"type":"server","label":"Standalone Server"},
            "auth":{"status":"authorized","method":"token","role":"admin"},
            "principal":{"type":"auth:token","id":"legacy-token","label":"Admin"}}));
        // `WorkflowStub`: the requester is the context's principal, or else
        // its caller.
        let source = if command_context["principal"].is_object() { &command_context["principal"] } else { &command_context["caller"] };
        let mut requester = serde_json::Map::new();
        for field in ["type", "id", "label"] {
            if let Some(value) = source.get(field) {
                requester.insert(field.into(), value.clone());
            }
        }
        let requester = Value::Object(requester);
        let context = json!({"schema":"durable-workflow.cancellation-context/v1", "request_id":request_id,
            "root_request_id":request_id,"root_workflow_instance_id":workflow_id,"root_workflow_run_id":run_id,
            "parent_request_id":null,"reason":reason,"requester":requester,"source":"control_plane",
            "requested_at":timestamp(at),"cleanup_deadline_at":timestamp(deadline),
            "lineage":[{"request_id":request_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id}]});
        let blob = encode_command(json!({"reason":reason,"cleanup_deadline_at":timestamp(deadline),"cancellation":context}),codec).await?;
        let sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let target_scope = if selected_run.is_some() {
            "run"
        } else {
            "instance"
        };
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,context,status,outcome,workflow_type,workflow_class,payload_codec,payload,command_sequence,accepted_at,applied_at) VALUES ($1,$2,$3,$4,$5,'request_cancellation',$6,'control_plane',$7,'accepted','cancellation_requested',$8,$9,'avro',$10,$11,$12,$13)")
            .bind(&request_id).bind(workflow_id).bind(run_id).bind(selected_run).bind(run_id).bind(target_scope).bind(DB::document(&command_context))
            .bind(DB::string(&run,"workflow_type")?).bind(DB::string(&run,"workflow_class")?).bind(&blob).bind(sequence)
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut *tx).await?;
        if let Some(parent) = trace_parent {
            Self::retain_command_trace(&mut tx, &request_id, parent).await?;
        }
        Self::query("UPDATE workflow_runs SET cancellation_request_command_id=$1,cancellation_requested_at=$2,cancellation_deadline_at=$3,last_progress_at=$4,last_command_sequence=$5 WHERE id=$6")
            .bind(&request_id).bind(DB::bind_time(at)).bind(DB::bind_time(deadline)).bind(DB::bind_time(at)).bind(sequence).bind(run_id).execute(&mut *tx).await?;
        let mut payload = json!({"workflow_command_id":request_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id,
            "command_type":"request_cancellation","cleanup_deadline_at":timestamp(deadline),"cancellation":context});
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
        Self::append(
            &mut tx,
            run_id,
            "CooperativeCancellationRequested",
            payload,
            None,
            Some(&request_id),
        )
        .await?;
        // The unshielded scope subtree is requested in the same transaction;
        // the first request leaves a scope-request task when none is open.
        self.request_scope_descendants(&mut tx, run_id, super::cancellation_scopes::ROOT).await?;
        // An update's task doesn't deliver the request (Server #2063).
        if !Self::turn_open(&mut tx, run_id).await? {
            Self::create_task(&mut tx,run_id,&DB::string(&run,"queue")?,"workflow",json!({
                "resume_source_kind":"cancellation_request","resume_source_id":request_id,"workflow_command_id":request_id})).await?;
        }
        let refreshed = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(run_id)
            .fetch_one(&mut *tx)
            .await?;
        let mut receipt = response(
            false,
            Self::cancellation_request(&refreshed)?.expect("authored request"),
        );
        receipt["reason"] = Value::Null;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok((StatusCode::ACCEPTED, receipt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_converts_the_member_events_statement() {
        assert_eq!(sqlx::MySql::statement(MEMBER_EVENTS_SQL).matches('?').count(), 3);
    }

    #[test]
    fn a_selection_handle_names_a_service_call_as_call_kind_at_does() {
        // `callKindAt` maps a service call's admission to `service_operation`
        // (Server #1746, slice 8).
        assert_eq!(handle_member_kind("ServiceCallStarted", &json!({"sequence": 1})), Some(Ok("service_operation")));
        assert_eq!(handle_member_kind("ServiceOperationScheduled", &json!({"sequence": 1})), Some(Ok("service_operation")));
        assert_eq!(handle_member_kind("ActivityScheduled", &json!({})), Some(Ok("activity")));
        assert_eq!(handle_member_kind("TimerScheduled", &json!({})), Some(Ok("timer")));
        assert_eq!(handle_member_kind("TimerScheduled", &json!({"timer_kind": "timer"})), Some(Ok("timer")));
        // A wait's timeout timer, and kinds Native does not prepare at a handle.
        for (event, payload) in [("TimerScheduled", json!({"timer_kind": "signal_timeout"})), ("ChildWorkflowScheduled", json!({})),
            ("ConditionWaitOpened", json!({})), ("SignalWaitOpened", json!({}))]
        {
            assert_eq!(handle_member_kind(event, &payload), Some(Err("cancellation_delivery_boundary_not_available")), "{event}");
        }
        // A terminal event names no kind.
        assert_eq!(handle_member_kind("ServiceCallCompleted", &json!({})), None);
        // The member check reads a service call's admission.
        assert!(MEMBER_EVENTS_SQL.contains("'ServiceCallStarted'") && MEMBER_EVENTS_SQL.contains("'ServiceOperationScheduled'"));
    }
}
