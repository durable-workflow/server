//! Root cancellation keeps one durable request, budget and claim-time proof.
//! Unsupported propagation remains explicit while the wider corpus is pending.
use super::background_rows::Due;
use super::cancellation_scopes::{cancellation_facts, stop_deadline, stop_limit};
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

pub(super) use super::claims::{CLAIM_HISTORY_CUT, CLAIM_KEY, CLAIM_STARTED_AT};
/// Open runs whose cooperative cleanup deadline passed, earliest first. The
/// planner can seek `dw_workflow_runs_status_deadline` by status and
/// deadline (server#1256), so runs cancelled long ago are not read.
pub(super) const COOPERATIVE_DEADLINES_EXPIRED: &str = "SELECT id FROM workflow_runs WHERE status IN ('pending','running','waiting') AND cancellation_request_command_id IS NOT NULL AND cancellation_deadline_at<=$1 ORDER BY cancellation_deadline_at,id LIMIT $2";

/// How many runs one tick closes.
const DEADLINES_AT_ONCE: usize = 50;

/// `closed_reason` of a cancelled run whose cleanup wasn't finished in time.
pub(super) const CLEANUP_TIMED_OUT: &str = "cleanup_timed_out";
/// `closed_reason` of a cancelled run whose cleanup ended with an error (Server #2195).
const CLEANUP_FAILED: &str = "cleanup_failed";
/// Why a run whose history leaves no room for a cleanup closes at once
/// (Server #2091).
pub(super) const NO_ROOM: &str = "No cleanup ran: the history has more than 10,000 events.";

/// Whether the claim of the workflow task with this payload told its worker
/// about the run's cancellation.
pub(super) fn carried(payload: &Value) -> bool {
    payload[CLAIM_KEY]["carried_cancellation"] == true
}

/// Holds up to fifty waiting activities of a run at once. The caller fills
/// slots that it doesn't need with an ID it has already bound.
const HOLD_MANY: &str = "UPDATE workflow_tasks SET available_at=$1 WHERE status='ready' AND id IN ($2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,\
    $27,$28,$29,$30,$31,$32,$33,$34,$35,$36,$37,$38,$39,$40,$41,$42,$43,$44,$45,$46,$47,$48,$49,$50,$51)";
const HOLD_SLOTS: usize = 50;

/// How often the maintenance loop looks for forgotten holds.
const FORGOTTEN_HOLDS_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// What the history says after the run's cancellation request about the scopes
/// it reached, and which workflow tasks scheduled an activity.
const SINCE_REQUEST: &str = "SELECT e.event_type,e.payload,t.payload AS task_payload FROM workflow_history_events e LEFT JOIN workflow_tasks t ON t.id=e.workflow_task_id \
    WHERE e.workflow_run_id=$1 AND e.event_type IN ('ActivityScheduled','CancellationScopeRequested','CancellationScopeDelivered') \
    AND e.sequence>(SELECT MIN(sequence) FROM workflow_history_events WHERE workflow_run_id=$2 AND event_type='CooperativeCancellationRequested') ORDER BY e.sequence";

/// How long a cancelled workflow has for its cleanup when the request doesn't say.
pub(super) const DEFAULT_CLEANUP_SECONDS: i64 = 600;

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
        .map_or(Some(DEFAULT_CLEANUP_SECONDS), Value::as_i64)
        .filter(|value| (1..=3600).contains(value))
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cleanup_timeout"))?;
    Ok((reason, budget))
}

/// Why a run can't be cancelled, for a person as well.
fn not_requested(workflow_id: &str, run_id: &str, reason: &str, message: &str) -> RuntimeError {
    RuntimeError::Protocol { status: StatusCode::CONFLICT,
        response: json!({"workflow_id": workflow_id, "run_id": run_id, "reason": reason, "message": message}) }
}

pub(super) fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

pub(super) fn supports(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|items| items.iter().any(|item| item == "cooperative_cancellation"))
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

/// The run's cancellation arrives where the error of a cancelled scope leaves
/// the outermost scope (durable-workflow/.github#904). The workflow makes no
/// call there, so this is always the next sequence.
const SCOPE_EXIT: &str = "cancellation_scope";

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

/// Where a workflow got a cancellation, in a scope or outside.
const DELIVERIES_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CancellationScopeDelivered','CooperativeCancellationDelivered') ORDER BY sequence";
/// The first event of every step that the workflow took after an event.
const STEPS_AFTER_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND event_type IN ('CancellationScopeOpened','ActivityScheduled','ChildWorkflowScheduled','ServiceOperationScheduled','ServiceCallStarted','ConditionWaitOpened','SignalWaitOpened','MemoUpserted','SearchAttributesUpserted','SideEffectRecorded','VersionMarkerRecorded','TimerScheduled','ExternalSignalRequested','ScopeCancellationRequested')";
/// What a delivery's boundary check reads: every step with its outcome, and
/// what decides a selection. Activity starts and heartbeats are left out:
/// they stand at their activity's sequence, and heartbeats are unbounded.
const BOUNDARY_EVENTS_SQL: &str = "SELECT id,sequence,event_type,payload,workflow_command_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CancellationScopeOpened','ActivityScheduled','ActivityRetryScheduled','ActivityCompleted','ActivityFailed','ActivityCancelled','ActivityTimedOut','ChildWorkflowScheduled','ChildRunStarted','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','WorkflowContinuedAsNew','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalWaitOpened','SignalApplied','MemoUpserted','SearchAttributesUpserted','SideEffectRecorded','VersionMarkerRecorded','TimerScheduled','TimerFired','TimerCancelled','SelectionResolved','SelectionOperationCancelled') ORDER BY sequence LIMIT 10001";

const RECEIPT_EVENTS_SQL: &str = "SELECT id,sequence,event_type,payload,workflow_command_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence<$2 AND event_type IN ('ActivityScheduled','ActivityCancelled','TimerScheduled','TimerFired','TimerCancelled','SignalWaitOpened','SignalReceived','SignalApplied','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','SelectionOperationCancelled','ChildWorkflowScheduled','ChildRunStarted','ChildCancellationRequested','ChildCancellationResolved') ORDER BY sequence LIMIT 10001";

#[derive(Default)]
struct DeliveryReceipts {
    activities: Vec<Value>,
    timers: Vec<Value>,
    waits: Vec<Value>,
    children: Vec<Value>,
}

fn attach_delivery_receipts(response: &mut Value, delivery_history_sequence: i64, receipts: DeliveryReceipts) {
    response["delivery_history_sequence"] = json!(delivery_history_sequence);
    response["activity_cancellations"] = json!(receipts.activities);
    response["timer_cancellations"] = json!(receipts.timers);
    response["wait_cancellations"] = json!(receipts.waits);
    response["child_cancellations"] = json!(receipts.children);
}

fn selection_cancelled_step(event: &super::cancellation_scopes::Event, step: i64) -> bool {
    event.kind == "SelectionOperationCancelled"
        && event.payload["member_base_sequence"]
            .as_i64()
            .zip(event.payload["member_size"].as_i64())
            .is_some_and(|(base, size)| base >= 1 && step >= base && size > step - base)
}

fn build_delivery_receipts(
    events: &[super::cancellation_scopes::Event],
    request_id: &str,
    steps: &[i64],
    delivery_event_id: &str,
) -> DeliveryReceipts {
    let mut receipts = DeliveryReceipts::default();
    for &step in steps {
        let stands_at = super::cancellation_scopes::stands_at(events, step);
        if let Some(scheduled) = events
            .iter()
            .find(|event| event.kind == "ActivityScheduled" && event.payload["sequence"] == step)
            && let Some(execution_id) = scheduled.payload["activity_execution_id"].as_str().filter(|id| !id.is_empty())
        {
            let abandoned = scheduled.payload["activity"]["cancellation_policy"] == "abandon";
            let cancelled = (!abandoned).then(|| {
                events.iter().find(|event| {
                    event.kind == "ActivityCancelled"
                        && event.command_id.as_deref() == Some(request_id)
                        && event.payload["activity_execution_id"] == execution_id
                })
            }).flatten();
            receipts.activities.push(json!({
                "sequence": step,
                "activity_execution_id": execution_id,
                "fenced": cancelled.is_some(),
                "abandoned": abandoned,
                "waiting_for_stop": false,
                "history_event_id": cancelled.map(|event| event.id.as_str()),
            }));
        }
        if let Some(scheduled) = events
            .iter()
            .find(|event| event.kind == "TimerScheduled" && event.payload["sequence"] == stands_at)
            && let Some(timer_id) = scheduled.payload["timer_id"].as_str().filter(|id| !id.is_empty())
        {
            let cancelled = events.iter().find(|event| {
                event.kind == "TimerCancelled"
                    && event.command_id.as_deref() == Some(request_id)
                    && event.payload["timer_id"] == timer_id
            });
            receipts.timers.push(json!({
                "sequence": step,
                "timer_id": timer_id,
                "fenced": cancelled.is_some(),
                "history_event_id": cancelled.map(|event| event.id.as_str()),
            }));
        }
        if let Some(opened) = events.iter().find(|event| {
            matches!(event.kind.as_str(), "SignalWaitOpened" | "ConditionWaitOpened")
                && event.payload["sequence"] == stands_at
        }) {
            let signal = opened.kind == "SignalWaitOpened";
            let (kind, id_key) = if signal {
                ("signal", "signal_wait_id")
            } else {
                ("condition", "condition_wait_id")
            };
            if let Some(wait_id) = opened.payload[id_key].as_str().filter(|id| !id.is_empty()) {
                let timer_id = events
                    .iter()
                    .find(|event| event.kind == "TimerScheduled" && event.payload[id_key] == wait_id)
                    .and_then(|event| event.payload["timer_id"].as_str());
                let terminal = events.iter().find(|event| {
                    let direct_outcome = if signal {
                        matches!(event.kind.as_str(), "SignalReceived" | "SignalApplied")
                            && event.payload["signal_wait_id"] == wait_id
                    } else {
                        matches!(event.kind.as_str(), "ConditionWaitSatisfied" | "ConditionWaitTimedOut")
                            && event.payload["condition_wait_id"] == wait_id
                    };
                    let timer_outcome = timer_id.is_some_and(|tid| {
                        event.payload["timer_id"] == tid
                            && (event.kind == "TimerFired"
                                || (signal && event.kind == "TimerCancelled" && event.command_id.is_none()))
                    });
                    direct_outcome || timer_outcome || selection_cancelled_step(event, step)
                });
                let (cancelled, history_event_id) = match terminal {
                    Some(event) => (false, event.id.as_str()),
                    None => (true, delivery_event_id),
                };
                receipts.waits.push(json!({
                    "kind": kind,
                    "sequence": step,
                    "wait_id": wait_id,
                    "cancelled": cancelled,
                    "history_event_id": history_event_id,
                }));
            }
        }
        if let Some(scheduled) = events
            .iter()
            .find(|event| event.kind == "ChildWorkflowScheduled" && event.payload["sequence"] == step)
            && let Some(child_call_id) = scheduled.payload["child_call_id"].as_str().filter(|id| !id.is_empty())
        {
            let child_workflow_run_id = events
                .iter()
                .rev()
                .find(|event| event.kind == "ChildRunStarted" && event.payload["sequence"] == step)
                .and_then(|event| event.payload["child_workflow_run_id"].as_str())
                .or_else(|| scheduled.payload["child_workflow_run_id"].as_str())
                .filter(|id| !id.is_empty());
            if let Some(child_workflow_run_id) = child_workflow_run_id {
                let policy = scheduled.payload["cancellation_policy"]
                    .as_str()
                    .filter(|policy| matches!(*policy, "try_cancel" | "wait_cancellation_completed" | "abandon"))
                    .unwrap_or("abandon");
                let requested = events.iter().find(|event| {
                    event.kind == "ChildCancellationRequested"
                        && event.command_id.as_deref() == Some(request_id)
                        && event.payload["sequence"] == step
                });
                let resolved = events.iter().find(|event| {
                    event.kind == "ChildCancellationResolved"
                        && event.command_id.as_deref() == Some(request_id)
                        && event.payload["sequence"] == step
                });
                receipts.children.push(json!({
                    "sequence": step,
                    "child_call_id": child_call_id,
                    "child_workflow_run_id": child_workflow_run_id,
                    "cancelled": requested.is_some(),
                    "history_event_id": requested.map(|event| event.id.as_str()),
                    "resolution_history_event_id": resolved.map(|event| event.id.as_str()),
                    "request_id": requested.and_then(|event| event.payload["child_request_id"].as_str()),
                    "policy": policy,
                    "ready": true,
                }));
            }
        }
    }
    receipts
}

/// What a run's cancellation may still end: the workflow has the request before
/// it, and hasn't answered it yet.
pub(super) struct Reach {
    /// The scopes that have the request and haven't been delivered.
    scopes: HashSet<String>,
    delivered: HashSet<String>,
    /// Activities of the cleanup: the worker that scheduled them knew of the request.
    cleanup: HashSet<String>,
}

impl Reach {
    fn may_end(&self, activity_id: &str, options: &Value) -> bool {
        if options["cancellation_policy"] == "abandon" || self.cleanup.contains(activity_id) {
            return false;
        }
        // The request passes no shield, and a scope can have it before the run.
        match options["cancellation_scope_id"].as_str().filter(|scope| *scope != super::cancellation_scopes::ROOT) {
            None => true,
            Some(scope) => self.scopes.contains(scope) && !self.delivered.contains(scope),
        }
    }
}

/// What a delivery still waits for at its boundary.
#[derive(Default)]
struct Held {
    /// Activities whose `wait_cancellation_completed` policy holds the
    /// delivery until they have stopped (Server #958, #2095).
    activities: Vec<String>,
    /// Until when it waits for a child workflow under the same policy that is
    /// still open.
    child: Option<DateTime<Utc>>,
}

fn parse_awaited(
    body: &Value,
    call_kind: &str,
    range_start: i64,
    range_span: i64,
) -> Result<Option<Vec<i64>>> {
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery");
    let Some(raw) = body.get("awaited").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if call_kind == SCOPE_EXIT {
        return Err(invalid());
    }
    let items = raw.as_array().ok_or_else(invalid)?;
    if items.is_empty() || items.len() > PARALLEL_SPAN_LIMIT as usize {
        return Err(invalid());
    }
    let mut awaited = Vec::with_capacity(items.len());
    let mut prev = 0_i64;
    for item in items {
        let seq = item.as_i64().filter(|seq| *seq >= 1).ok_or_else(invalid)?;
        if seq <= prev {
            return Err(invalid());
        }
        prev = seq;
        awaited.push(seq);
    }
    for seq in range_start..range_start + range_span {
        if awaited.binary_search(&seq).is_err() {
            return Err(invalid());
        }
    }
    Ok(Some(awaited))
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
        Self::lease_expiry(run, self.workflow_task_lease_seconds)
    }

    /// The lease of a workflow task that its worker renews. If it had the task
    /// before the request, the lease is short until it has delivered the
    /// cancellation: a worker that gives the task up says nothing.
    pub(super) fn renewed_workflow_lease(&self, run: &DB::Row, task: &DB::Row) -> Result<DateTime<Utc>> {
        if DB::optional_instant(run, "cancellation_delivered_at")?.is_some() || Self::carried_cancellation(task)? {
            return self.cancellation_lease_expiry(run);
        }
        let ordinary = self.workflow_task_lease_seconds;
        let cancelled = DB::optional_string(run, "cancellation_request_command_id")?.is_some();
        Self::lease_expiry(run, if cancelled { ordinary.min(super::cleanup_lease::SHORTEST_SECONDS) } else { ordinary })
    }

    /// `ordinary` is the lease in seconds of a run that nobody cancelled.
    pub(super) fn lease_expiry(run: &DB::Row, ordinary: i64) -> Result<DateTime<Utc>> {
        if DB::optional_string(run, "cancellation_request_command_id")?.is_some() {
            let deadline = DB::optional_instant(run, "cancellation_deadline_at")?
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_deadline_missing"))?;
            Ok(super::cleanup_lease::expiry(now(), deadline, ordinary))
        } else {
            // PHP leases a workflow task for its configured DW_WORKFLOW_TASK_TIMEOUT.
            Ok(now() + chrono::Duration::seconds(ordinary))
        }
    }

    /// What the run's cancellation may still end, or `None` once the workflow
    /// has it. A request always comes with an open workflow task. Once that task
    /// is done, the workflow has answered, and what it left open may start.
    async fn cancellation_reach(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<Option<Reach>> {
        let run_id = DB::string(run, "id")?;
        if !matches!(DB::string(run, "status")?.as_str(), "pending" | "running" | "waiting")
            || Self::cancellation_request(run)?.is_none()
            || DB::optional_instant(run, "cancellation_delivered_at")?.is_some()
            || !Self::turn_open(tx, &run_id).await?
        {
            return Ok(None);
        }
        let mut reach = Reach { scopes: HashSet::new(), delivered: HashSet::new(), cleanup: HashSet::new() };
        for event in Self::query(SINCE_REQUEST).bind(&run_id).bind(&run_id).fetch_all(&mut **tx).await? {
            let payload = DB::document_row(&event, "payload")?;
            let scope = payload["scope_id"].as_str().unwrap_or_default().to_owned();
            match DB::string(&event, "event_type")?.as_str() {
                "ActivityScheduled" => {
                    let task = DB::optional_document_row(&event, "task_payload")?.unwrap_or(Value::Null);
                    if carried(&task) && let Some(activity) = payload["activity_execution_id"].as_str() {
                        reach.cleanup.insert(activity.to_owned());
                    }
                }
                "CancellationScopeRequested" => { reach.scopes.insert(scope); }
                "CancellationScopeDelivered" => { reach.delivered.insert(scope); }
                _ => {}
            }
        }
        Ok(Some(reach))
    }

    /// Whether the run's cancellation may still end this activity.
    pub(super) async fn cancellation_may_end(tx: &mut Transaction<'_, DB>, run: &DB::Row, activity: &DB::Row) -> Result<bool> {
        let options = DB::optional_document_row(activity, "activity_options")?.unwrap_or(Value::Null);
        if options["cancellation_policy"] == "abandon" {
            return Ok(false);
        }
        let id = DB::string(activity, "id")?;
        Ok(Self::cancellation_reach(tx, run).await?.is_some_and(|reach| reach.may_end(&id, &options)))
    }

    /// Takes a waiting activity out of its queue until the workflow has
    /// answered the cancellation. A held activity is available again at the
    /// very end of the cleanup time, and that's how one is known.
    pub(super) async fn hold_activity_back(tx: &mut Transaction<'_, DB>, task_id: &str, run: &DB::Row) -> Result<()> {
        Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE id=$2 AND status='ready'")
            .bind(DB::bind_time(Self::held_until(run)?)).bind(task_id).execute(&mut **tx).await?;
        tx.summary_changed(&DB::string(run, "id")?);
        Ok(())
    }

    /// The end of the cleanup time. Once that has come, the run is about to be
    /// closed, and a short wait is enough.
    fn held_until(run: &DB::Row) -> Result<DateTime<Utc>> {
        let soon = now() + chrono::Duration::seconds(2);
        Ok(DB::optional_instant(run, "cancellation_deadline_at")?.map_or(soon, |deadline| deadline.max(soon)))
    }

    /// Holds what the new request may end, so that no poll has to look at it.
    /// An activity that waits for its next attempt keeps its pause; a poll
    /// holds it when the pause is over.
    async fn hold_waiting_activities(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        let tasks = Self::query("SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='activity' AND status='ready' AND available_at<=$2")
            .bind(run_id).bind(DB::bind_time(now())).fetch_all(&mut **tx).await?;
        if tasks.is_empty() {
            return Ok(());
        }
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
        let Some(reach) = Self::cancellation_reach(tx, &run).await? else {
            return Ok(());
        };
        let mut options = HashMap::new();
        for activity in Self::query("SELECT id,activity_options FROM activity_executions WHERE workflow_run_id=$1 AND status='pending'")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            options.insert(DB::string(&activity, "id")?, DB::optional_document_row(&activity, "activity_options")?.unwrap_or(Value::Null));
        }
        let mut held = Vec::new();
        for task in &tasks {
            let payload = DB::optional_document_row(task, "payload")?.unwrap_or(Value::Null);
            if let Some(activity) = payload["activity_execution_id"].as_str()
                && options.get(activity).is_some_and(|options| reach.may_end(activity, options))
            {
                held.push(DB::string(task, "id")?);
            }
        }
        let until = Self::held_until(&run)?;
        for some in held.chunks(HOLD_SLOTS) {
            let mut update = Self::query(HOLD_MANY).bind(DB::bind_time(until));
            for slot in 0..HOLD_SLOTS {
                update = update.bind(some.get(slot).unwrap_or(&some[0]).as_str());
            }
            update.execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// Puts the run's held activities back into their queues, in their old
    /// places. Whatever ends a workflow task without another one, or gives the
    /// workflow or a scope its cancellation, calls this. If the cancellation may
    /// still end one of them, the next poll holds it again.
    pub(super) async fn release_held_activities(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<u64> {
        if Self::cancellation_request(run)?.is_none() {
            return Ok(0);
        }
        let Some(until) = DB::optional_instant(run, "cancellation_deadline_at")? else {
            return Ok(0);
        };
        let run_id = DB::string(run, "id")?;
        let released = DB::affected(Self::query("UPDATE workflow_tasks SET available_at=COALESCE(ready_origin_at,created_at) \
                WHERE workflow_run_id=$1 AND task_type='activity' AND status='ready' AND available_at=$2")
            .bind(&run_id).bind(DB::bind_time(until)).execute(&mut **tx).await?);
        if released > 0 {
            tx.summary_changed(&run_id);
        }
        Ok(released)
    }

    /// The safety net: finds held activities whose run has answered, puts them
    /// back, and says so in the log. Each is a fault of the Server.
    pub(super) async fn release_forgotten_holds(&self, throttled: bool) -> Result<()> {
        {
            let mut last = self.holds_checked_at.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if throttled && last.elapsed() < FORGOTTEN_HOLDS_EVERY {
                return Ok(());
            }
            *last = std::time::Instant::now();
        }
        for row in Self::query(DB::FORGOTTEN_HOLDS_SQL).bind(DB::bind_time(now())).fetch_all(&self.pool).await? {
            let run_id = DB::string(&row, "id")?;
            let mut tx = self.begin().await?;
            let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_one(&mut *tx).await?;
            let released = Self::release_held_activities(&mut tx, &run).await?;
            tx.commit().await?;
            if released > 0 {
                eprintln!("{}", json!({"event": "held_activities_forgotten", "run_id": run_id, "activities": released}));
                self.wake.notify_waiters();
            }
        }
        Ok(())
    }

    /// Whether the claim of this workflow task told its worker about the
    /// run's cancellation.
    pub(super) fn carried_cancellation(task: &DB::Row) -> Result<bool> {
        Ok(carried(&DB::document_row(task, "payload")?))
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

    /// The delivery of a run's request to a workflow that waited inside a
    /// scope: the event's ID and its place in the workflow.
    pub(super) async fn delivered_in_scope(tx: &mut Transaction<'_, DB>, run_id: &str, request_id: &str) -> Result<Option<(String, Option<i64>)>> {
        for scope in Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CancellationScopeDelivered' ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&scope, "payload")?;
            if super::cancellation_scopes::delivers_run_request(&payload, run_id, request_id) {
                return Ok(Some((DB::string(&scope, "id")?, payload["sequence"].as_i64())));
            }
        }
        Ok(None)
    }

    /// How many steps a run recorded after its workflow first got this
    /// request, in a scope or outside. `None` if it never got it.
    pub(super) async fn steps_after_delivery(tx: &mut Transaction<'_, DB>, run_id: &str, request_id: &str) -> Result<Option<usize>> {
        for delivery in Self::query(DELIVERIES_SQL).bind(run_id).fetch_all(&mut **tx).await? {
            let payload = DB::document_row(&delivery, "payload")?;
            let delivers = if DB::string(&delivery, "event_type")? == "CancellationScopeDelivered" {
                super::cancellation_scopes::delivers_run_request(&payload, run_id, request_id)
            } else {
                payload["workflow_command_id"] == request_id
            };
            if delivers {
                let steps = Self::query(STEPS_AFTER_SQL).bind(run_id).bind(DB::number(&delivery, "sequence")?).fetch_all(&mut **tx).await?
                    .iter().map(|step| Ok(DB::document_row(step, "payload")?["sequence"].as_i64())).collect::<Result<HashSet<_>>>()?;
                return Ok(Some(steps.len()));
            }
        }
        Ok(None)
    }

    /// The completion guard for an explicit child or activity cancellation
    /// policy: a cooperative claim, else PHP's 409 naming what is unavailable.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn cancellation_policy_guard(
        task: &DB::Row,
        task_id: &str,
        body: &Value,
        protocol: Option<&str>,
        reason: &'static str,
        remediation: &'static str,
    ) -> Result<()> {
        if Self::claim_supports_cancellation(task)? {
            return Ok(());
        }
        Err(RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id": task_id, "workflow_task_attempt": body["workflow_task_attempt"],
                "worker_id": DB::optional_string(task, "lease_owner")?, "outcome": "rejected", "recorded": false,
                "reason": reason, "required_capability": "cooperative_cancellation",
                "minimum_protocol_version": "1.20", "requested_version": protocol, "unavailable": ["worker_claim_capability"],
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
            ))
    }

    /// Not an `async fn`: builds and boxes the cancellation-delivery future so
    /// callers do not carry its state on debug test threads' 2 MiB stacks (Server #2075).
    pub(crate) fn deliver_cancellation<'a>(
        &'a self,
        task_id: &'a str,
        body: Value,
        codec: Arc<Semaphore>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.deliver_cancellation_inner(task_id, body, codec))
    }

    pub(super) async fn deliver_cancellation_inner(
        &self,
        task_id: &str,
        body: Value,
        codec: Arc<Semaphore>,
    ) -> Result<Value> {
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
                "awaited",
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
        if !matches!(call_kind, "timer" | "child" | "parallel" | "selection_handle" | "condition" | "signal" | "activity" | "local_activity" | "service_operation" | SCOPE_EXIT) {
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
        let (range_start, range_span) = match operation_sequence {
            Some(start) => (start, operation_span),
            None => (sequence, span),
        };
        let awaited = parse_awaited(&body, call_kind, range_start, range_span)?;
        let steps: Vec<i64> = match &awaited {
            Some(list) => list.clone(),
            None => (range_start..range_start + range_span).collect(),
        };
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
        if let Some(reason) = Self::lease_owner_refusal(
            &mut tx,
            &DB::string(&task, "namespace")?,
            owner,
            self.worker_stale_after_seconds,
            &body,
        ).await? {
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
        let mut response = json!({"delivered":true,"task_id":task_id,"workflow_run_id":run_id,"request_id":request_id,
            "sequence":sequence,"call_kind":call_kind,"sequence_span":span,"operation_sequence":operation_sequence,
            "operation_sequence_span":operation_span,"reason":null});
        if let Some(ref awaited) = awaited {
            response["awaited"] = json!(awaited);
        }
        let requested=Self::query("SELECT sequence,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='CooperativeCancellationRequested' ORDER BY sequence LIMIT 1")
            .bind(&run_id).bind(request_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| refusal(refuse(StatusCode::CONFLICT,"cancellation_request_history_missing")))?;
        let request_sequence = DB::number(&requested, "sequence")?;
        let requested = DB::document_row(&requested, "payload")?;
        // `validateRootOperationMembership`: root delivery has no frozen
        // scoped inventory, so a scoped operation in its range or `awaited`
        // list needs scope delivery.
        if call_kind != SCOPE_EXIT && let Some(reason) = Self::root_operation_membership(&mut tx, &run_id, &steps).await? {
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
        if let Some(delivery)=Self::query("SELECT id,sequence,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' ORDER BY sequence LIMIT 1")
            .bind(&run_id).fetch_optional(&mut *tx).await? {
            let delivery_event_id = DB::string(&delivery, "id")?;
            let delivery_history_sequence = DB::number(&delivery, "sequence")?;
            let payload=DB::document_row(&delivery,"payload")?;
            let recorded_awaited: Option<Vec<i64>> = payload
                .get("awaited")
                .filter(|value| !value.is_null())
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_i64).collect());
            if payload["workflow_command_id"]!=request_id || payload["sequence"]!=sequence || payload["call_kind"]!=call_kind
                || payload["sequence_span"].as_i64().unwrap_or(1)!=span
                || payload["operation_sequence"].as_i64()!=operation_sequence
                || payload["operation_sequence_span"].as_i64().unwrap_or(1)!=operation_span
                || recorded_awaited != awaited
                || payload["cancellation"]!=requested["cancellation"] || DB::optional_number(&run,"cancellation_delivery_sequence")?!=Some(sequence) {
                return Err(refusal(refuse(StatusCode::CONFLICT,"cancellation_delivery_mismatch")));
            }
            let receipts = Self::delivery_receipts(
                &mut tx,
                &run_id,
                request_id,
                &steps,
                delivery_history_sequence,
                &delivery_event_id,
            )
            .await?;
            attach_delivery_receipts(&mut response, delivery_history_sequence, receipts);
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
        if sequence > next || call_kind == SCOPE_EXIT && sequence != next {
            return Err(refusal(refuse(
                StatusCode::CONFLICT,
                "cancellation_delivery_sequence_mismatch",
            )));
        }
        if call_kind == SCOPE_EXIT && Self::delivered_in_scope(&mut tx, &run_id, request_id).await?.is_none() {
            return Err(refusal(refuse(StatusCode::CONFLICT, "cancellation_delivery_not_eligible")));
        }
        // The same check as for a scope (`CooperativeCancellationDelivery::
        // validateCallBoundary`), whatever stands at the boundary.
        let events = Box::pin(Self::boundary_events(&mut tx, &run_id)).await?;
        let boundary = super::cancellation_scopes::Boundary::new(sequence, call_kind, span, operation_sequence, operation_span);
        let known = super::claims::known_history(&DB::document_row(&task, "payload")?);
        if let Some(reason) = super::cancellation_scopes::call_boundary(&events, next, request_sequence, known, &boundary) {
            return Err(refusal(refuse(StatusCode::CONFLICT, reason)));
        }
        if let Some(ref awaited) = awaited
            && let Some(reason) = super::cancellation_scopes::awaited_boundary(
                &events,
                next,
                request_sequence,
                known,
                range_start,
                range_span,
                awaited,
            )
        {
            return Err(refusal(refuse(StatusCode::CONFLICT, reason)));
        }
        let mut held = Held::default();
        let mut waiting_for_service: Option<Value> = None;
        let lone_service = steps.len() == 1 && events.iter().any(|event| event.payload["sequence"] == steps[0]
            && matches!(event.kind.as_str(), "ServiceOperationScheduled" | "ServiceCallStarted"));
        if lone_service {
            // The target the call started is asked to cancel, and the
            // delivery waits for the call to close (Server #1746). A selection
            // handle that holds the wait is the one that resumes it.
            match Box::pin(Self::prepare_service_operation_cancellation(&mut tx, &run, request_id, &requested["cancellation"], steps[0], codec)).await? {
                Ok(wait) => waiting_for_service = wait.map(|mut wait| {
                    if operation_sequence.is_some() {
                        wait["boundary"] = super::service_calls::cancellation::held_boundary(sequence, call_kind, operation_sequence, operation_span);
                    }
                    wait
                }),
                Err(reason) => return Err(delivery_refusal(task_id, &run_id, reason)),
            }
        } else {
            // Everything still open at the boundary ends, whatever its kind.
            // A step that isn't scheduled yet has nothing to end.
            for &step in &steps {
                Box::pin(Self::cancel_step(&mut tx, &run, &task, request_id, &requested["cancellation"], step, &events, request_sequence, &codec, &mut held))
                    .await
                    .map_err(refusal)?;
            }
        }
        if held.child.is_some() || waiting_for_service.is_some() || !held.activities.is_empty() {
            let task_payload = DB::optional_document_row(&task, "payload")?;
            let turn = task_payload.as_ref().and_then(|payload| payload[super::workflow_turns::CLAIM_ORDINAL].as_i64());
            let at = now();
            Self::query("UPDATE workflow_runs SET status='waiting',last_progress_at=$1 WHERE id=$2")
                .bind(DB::bind_time(at)).bind(&run_id).execute(&mut *tx).await?;
            let reason = if let Some(wait) = waiting_for_service {
                // The released task holds the call it waits on.
                let mut payload = task_payload.filter(Value::is_object).unwrap_or_else(|| json!({}));
                payload[super::service_calls::cancellation::SERVICE_WAIT] = wait;
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL,payload=$1 WHERE id=$2")
                    .bind(DB::document(&payload)).bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_service_operation"
            } else if held.activities.is_empty() {
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                    .bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_child"
            } else {
                // The released workflow task retains the activity stop wait
                // so the final receipt can resume the run.
                let mut payload = task_payload.filter(Value::is_object).unwrap_or_else(|| json!({}));
                payload["cancellation_activity_wait"] = json!({"request_id":request_id,
                    "root_request_id":requested["cancellation"]["root_request_id"],
                    "cleanup_deadline_at":requested["cancellation"]["cleanup_deadline_at"],"execution_ids":held.activities});
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL,payload=$1 WHERE id=$2")
                    .bind(DB::document(&payload)).bind(task_id).execute(&mut *tx).await?;
                "cancellation_waiting_for_activity"
            };
            Self::release_held_activities(&mut tx, &run).await?;
            if let Some(limit) = held.child {
                Self::look_again(&mut tx, &run_id, limit).await?;
            }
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
        if let Some(ref awaited) = awaited {
            payload["awaited"] = json!(awaited);
        }
        Self::query("UPDATE workflow_runs SET cancellation_delivery_sequence=$1,cancellation_delivered_at=$2,last_progress_at=$3 WHERE id=$4")
            .bind(sequence).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut *tx).await?;
        // PHP records the delivery with the request's id, not its command,
        // so it carries no command snapshot or principal.
        let delivery_history_sequence = Self::allocate_history_sequence(&mut tx, &run_id).await?;
        let delivery_event_id = Self::record_allocated(
            &mut tx,
            &run_id,
            delivery_history_sequence,
            "CooperativeCancellationDelivered",
            payload,
            Some(task_id),
            Some(request_id),
            None,
            false,
        )
        .await?;
        let receipts = Self::delivery_receipts(
            &mut tx,
            &run_id,
            request_id,
            &steps,
            delivery_history_sequence,
            &delivery_event_id,
        )
        .await?;
        attach_delivery_receipts(&mut response, delivery_history_sequence, receipts);
        Self::release_held_activities(&mut tx, &run).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(response)
    }

    async fn delivery_receipts(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        request_id: &str,
        steps: &[i64],
        delivery_history_sequence: i64,
        delivery_event_id: &str,
    ) -> Result<DeliveryReceipts> {
        let rows = Self::query(RECEIPT_EVENTS_SQL)
            .bind(run_id)
            .bind(delivery_history_sequence)
            .fetch_all(&mut **tx)
            .await?;
        if rows.len() > 10000 {
            return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "cancellation_inventory_exceeds_budget"));
        }
        let events: Vec<super::cancellation_scopes::Event> = rows
            .iter()
            .map(Self::scope_event)
            .collect::<Result<Vec<_>>>()?;
        Ok(build_delivery_receipts(&events, request_id, steps, delivery_event_id))
    }

    /// `cancelOpenWaitAtSequence` for an activity under its own
    /// `cancellation_policy` (Server #958), `try_cancel` unless its options
    /// name another:
    /// - `try_cancel` cancels the live attempt and the delivery proceeds;
    /// - `wait_cancellation_completed` cancels it too, and returns the
    ///   execution until it has stopped (`end_stop_waits`);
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
                Self::end_stop_waits(tx, run_id).await?;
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
    /// history has the stop of the cancelled attempt.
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
            let waits = DB::optional_document_row(&activity, "activity_options")?
                .is_some_and(|options| options["cancellation_policy"] == "wait_cancellation_completed");
            Self::query("UPDATE activity_attempts SET status='cancelled',lease_expires_at=CASE WHEN $1=1 THEN COALESCE(lease_expires_at,$2) ELSE NULL END,closed_at=COALESCE(closed_at,$3) WHERE id=$4 AND activity_execution_id=$5 AND workflow_run_id=$6 AND status='running'")
                .bind(i64::from(waits)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(attempt_id).bind(&activity_id).bind(run_id).execute(&mut **tx).await?;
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

    async fn boundary_events(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Vec<super::cancellation_scopes::Event>> {
        let rows = Self::query(BOUNDARY_EVENTS_SQL).bind(run_id).fetch_all(&mut **tx).await?;
        if rows.len() > 10000 {
            return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "cancellation_inventory_exceeds_budget"));
        }
        rows.iter().map(Self::scope_event).collect()
    }

    /// `cancelOpenWaitAtSequence` for the step at `sequence`: an activity or a
    /// child workflow under its own cancellation policy, and a pending timer,
    /// which is also a wait's time limit. The delivery itself ends a wait
    /// (`Waits::cancellation_delivered`). What had ended stays as it is.
    #[allow(clippy::too_many_arguments)]
    async fn cancel_step(
        tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, request_id: &str, context: &Value, sequence: i64,
        events: &[super::cancellation_scopes::Event], request_sequence: i64, codec: &Arc<Semaphore>, held: &mut Held,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        if events.iter().any(|event| event.kind == "ChildWorkflowScheduled" && event.payload["sequence"] == sequence) {
            if !super::cancellation_scopes::resolved_before(events, sequence, request_sequence) {
                let boundary = Self::validate_child_cancellation_boundary(tx, &run_id, sequence, request_sequence).await?;
                if boundary.policy != "abandon" {
                    held.child = held.child.max(
                        Self::prepare_child_cancellation(tx, task, request_id, context, sequence, &boundary, codec.clone()).await?);
                }
            }
            return Ok(());
        }
        held.activities.extend(Self::cancel_activity_member(tx, &run_id, request_id, sequence).await?);
        if let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2 AND status='pending'")
            .bind(&run_id).bind(super::cancellation_scopes::stands_at(events, sequence)).fetch_optional(&mut **tx).await?
        {
            Self::cancel_root_timer(tx, run, request_id, &timer, Some(&DB::string(task, "id")?), now()).await?;
        }
        Ok(())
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
        let links = Self::query(
            "SELECT * FROM workflow_links WHERE parent_workflow_run_id=$1 AND sequence=$2 AND link_type='child_workflow' ORDER BY id LIMIT 10001",
        )
        .bind(run_id)
        .bind(sequence)
        .fetch_all(&mut **tx)
        .await?;
        if links.is_empty() {
            return Err(mismatch());
        }
        if links.len() > 10000 {
            return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "cancellation_inventory_exceeds_budget"));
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
        let events = Self::query("SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ChildWorkflowScheduled','ChildRunStarted','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated') ORDER BY sequence LIMIT 10001")
            .bind(run_id).fetch_all(&mut **tx).await?;
        if events.len() > 10000 {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "cancellation_inventory_exceeds_budget",
            ));
        }
        let mut scheduled = false;
        let mut started_links = HashSet::new();
        let mut resolved_before_request = false;
        for event in events {
            let payload = DB::document_row(&event, "payload")?;
            if payload["sequence"] != sequence {
                continue;
            }
            let kind = DB::string(&event, "event_type")?;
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
            } else if DB::number(&event, "sequence")? < request_sequence {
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

    async fn root_operation_membership(tx: &mut Transaction<'_, DB>, run_id: &str, steps: &[i64]) -> Result<Option<&'static str>> {
        for event in Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityScheduled','TimerScheduled','ChildWorkflowScheduled','ServiceCallStarted','ConditionWaitOpened','SignalWaitOpened') ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&event, "payload")?;
            let Some(sequence) = payload["sequence"].as_i64() else {
                continue;
            };
            if steps.binary_search(&sequence).is_err() {
                continue;
            }
            let descriptor = match DB::string(&event, "event_type")?.as_str() {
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
        note: Option<&str>,
        failure: Option<Value>,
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
        // A workflow that waits inside a scope gets the run's cancellation there.
        if delivery_id.is_none() && DB::optional_number(run, "cancellation_delivery_sequence")?.is_none()
            && let Some((event_id, sequence)) = Self::delivered_in_scope(tx, &run_id, &request_id).await?
        {
            (delivery_id, delivery_sequence) = (Some(event_id), sequence);
        }
        // An error before the workflow got the cancellation isn't its cleanup's.
        let failure = failure.filter(|_| delivery_id.is_some());
        let at = now();
        let expired = at >= deadline;
        let outcome = if expired {
            "deadline_expired"
        } else if delivery_id.is_some() {
            if failure.is_some() { "failed" } else { "completed" }
        } else if DB::optional_number(run, "cancellation_delivery_sequence")?.is_none() {
            "not_delivered"
        } else {
            "unavailable"
        };
        let failed = failure.as_ref().filter(|_| outcome == "failed");
        let closed_reason = if expired { CLEANUP_TIMED_OUT } else if failed.is_some() { CLEANUP_FAILED } else { "cancelled" };
        let context = Self::current_cancellation_context(tx, &run_id).await?.unwrap_or(Value::Null);
        let given = context["reason"].as_str();
        const TIME_OVER: &str = "The time for the cleanup was over.";
        let failed = failed.map(super::workflow_failures::cleanup_failure_note);
        let reason = if failed.is_some() { given } else if expired { given.or(Some(TIME_OVER)) } else { given.or(note) };
        let note = if expired { Some(TIME_OVER) } else { failed.as_deref().or(note) };
        let said = match (given, note) {
            (Some(given), Some(note)) => Some(format!("{given} ({note})")),
            _ => given.or(note).map(str::to_owned),
        };
        let message = super::cancellation::closed_message("cancelled", said.as_deref());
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
        Self::query("UPDATE activity_attempts SET lease_expires_at=NULL WHERE workflow_run_id=$1 AND status IN ('completed','cancelled')")
            .bind(&run_id).execute(&mut **tx).await?;
        Self::cancel_open_activities(tx, &run_id, Some(&request_id), activities, at, None).await?;
        for timer in timers {
            Self::cancel_root_timer(tx, run, &request_id, &timer, task_id, at).await?;
        }
        let failure_id = id();
        Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,'cancelled','cancelled',FALSE,'',$4,'',0,'',$5,$6)")
            .bind(&failure_id).bind(&run_id).bind(&run_id).bind(super::report_columns::text(&message).as_ref())
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET status='cancelled',closed_reason=$1,output=NULL,closed_at=$2,last_progress_at=$3 WHERE id=$4")
            .bind(closed_reason).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        let mut terminal = json!({"workflow_command_id":request_id,
            "workflow_instance_id":DB::string(run,"workflow_instance_id")?,"workflow_run_id":run_id,"failure_id":failure_id,
            "failure_category":"cancelled","closed_reason":closed_reason,"exception_type":super::failure_commands::WORKFLOW_CANCELLED,"message":message,
            "cancellation_cleanup":{"request_id":request_id,"outcome":outcome,"cleanup_deadline_at":timestamp(deadline),
                "delivery_history_event_id":delivery_id,"delivery_sequence":delivery_sequence,"finished_at":timestamp(at)}});
        if let Some(reason) = reason {
            terminal["reason"] = json!(reason);
        }
        if let Some(failure) = failure {
            terminal["cancellation_cleanup"]["failure"] = failure;
        }
        if let Some(steps) = Self::steps_after_delivery(tx, &run_id, &request_id).await? {
            terminal["cancellation_cleanup"]["steps"] = json!(steps);
        }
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
        use super::background_rows::one_by_one;
        const PASS: &str = "cancellation_deadlines";
        let due = Self::query(COOPERATIVE_DEADLINES_EXPIRED)
            .bind(DB::bind_time(now()))
            .bind(self.failed_rows.limit(PASS, DEADLINES_AT_ONCE))
            .fetch_all(&self.pool).await?
            .iter().map(|run| DB::string(run, "id").map(Due::run)).collect::<Result<Vec<_>>>()?;
        let due = self.failed_rows.select(PASS, due, DEADLINES_AT_ONCE);
        if due.is_empty() {
            return Ok(());
        }
        if one_by_one(self.finish_expired_cancellations(&due).await)? {
            for run in &due {
                self.failed_rows.settle(PASS, run, self.finish_expired_cancellations(std::slice::from_ref(run)).await)?;
            }
        }
        self.wake.notify_waiters();
        Ok(())
    }

    /// Closes these runs in one transaction, if their cleanup time is over.
    async fn finish_expired_cancellations(&self, due: &[Due]) -> Result<()> {
        let mut tx = self.begin().await?;
        for Due { id: run_id, .. } in due {
            let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND status IN ('pending','running','waiting') AND cancellation_request_command_id IS NOT NULL")
                .bind(run_id).fetch_optional(&mut *tx).await?;
            if let Some(run) = run
                && DB::optional_instant(&run, "cancellation_deadline_at")?.is_some_and(|deadline| deadline <= now())
            {
                Self::finish_root_cancellation(&mut tx, &run, None, None, None).await?;
                tx.summary_changed(run_id);
            }
        }
        tx.commit().await
    }

    /// `CooperativeCancellationPolicy::resumeUndeliveredRequest`: after a
    /// claim completes, an undelivered request gets a workflow
    /// task when none is open. The new task is reported with the tasks the
    /// completion created. `run` is the row this transaction read before the
    /// commands. A run without a request needs no further read.
    pub(super) async fn resume_undelivered_cancellation(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        queue: &str,
    ) -> Result<Option<String>> {
        if DB::optional_string(run, "cancellation_request_command_id")?.is_none() {
            return Ok(None);
        }
        let run_id = &DB::string(run, "id")?;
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

    /// Whether the run's cancellation was requested after the task with
    /// `payload` was handed out, so that its worker doesn't know of it.
    pub(super) async fn cancellation_requested_since_claim(tx: &mut Transaction<'_, DB>, run: &DB::Row, payload: &Value) -> Result<bool> {
        let (Some(request_id), Some(cut)) =
            (DB::optional_string(run, "cancellation_request_command_id")?, payload[CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64()) else {
            return Ok(false);
        };
        Ok(Self::query("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2
            AND event_type='CooperativeCancellationRequested' AND workflow_command_id=$3")
            .bind(DB::string(run, "id")?).bind(cut).bind(request_id).fetch_optional(&mut **tx).await?.is_some())
    }

    /// Shorten any live leased workflow task of `run_id` so it ends no later
    /// than `expiry` (Server #2247).
    pub(super) async fn shorten_open_workflow_leases(
        tx: &mut Transaction<'_, DB>, run_id: &str, expiry: DateTime<Utc>,
    ) -> Result<()> {
        let open = Self::query("SELECT id,lease_expires_at FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='leased' ORDER BY id")
            .bind(run_id).fetch_all(&mut **tx).await?;
        let current = now();
        for task in &open {
            if DB::optional_instant(task, "lease_expires_at")?.is_some_and(|lease| current < lease && expiry < lease) {
                Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
                    .bind(DB::bind_time(expiry)).bind(DB::string(task, "id")?)
                    .execute(&mut **tx).await?;
            }
        }
        Ok(())
    }

    /// Every cancellation of a run comes here, whoever asks for it: the client,
    /// the run's time limit, its parent, or a service call. It records the
    /// request, passes it on to the open scopes, and leaves the workflow task
    /// that delivers it when none is open. A run whose history is too long for
    /// a cleanup closes at once instead.
    pub(super) async fn announce_cancellation(
        tx: &mut Transaction<'_, DB>, run_id: &str, queue: &str, request_id: &str, payload: Value,
    ) -> Result<()> {
        Self::append(tx, run_id, "CooperativeCancellationRequested", payload, None, Some(request_id)).await?;
        // A scope that waits for its steps to stop waits less long now.
        let run = Self::query("SELECT cancellation_scope_recovery_until,cancellation_request_command_id,cancellation_deadline_at FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut **tx).await?;
        if DB::optional_instant(&run, "cancellation_scope_recovery_until")?.is_some()
            && let Some(deadline) = DB::optional_instant(&run, "cancellation_deadline_at")?
        {
            Self::look_again(tx, run_id, super::cleanup_lease::wait_limit(now(), deadline)).await?;
        }
        match Self::request_scope_descendants(tx, run_id, super::cancellation_scopes::ROOT, super::cleanup_lease::SHORTEST_SECONDS).await {
            // The time is over already, as it can be for a parent's request.
            // The run's deadline closes it.
            Err(RuntimeError::Refused { reason: "cancellation_scope_authority_expired", .. }) => {}
            Err(RuntimeError::Refused { reason: super::claim_faults::TOO_LONG, .. }) => {
                let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
                return Self::finish_without_cleanup(tx, &run, NO_ROOM).await;
            }
            requested => requested?,
        }
        // Server #2247: shorten any live workflow task lease in every run, not
        // only runs with open scopes, so losing a worker that just renewed its
        // task doesn't consume a short cleanup window.
        let expiry = Self::lease_expiry(&run, super::cleanup_lease::SHORTEST_SECONDS)?;
        Self::shorten_open_workflow_leases(tx, run_id, expiry).await?;
        // A task that couldn't be handed out gets one more try now. If that fails
        // too, no cleanup can run, and the poll closes the run.
        Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE workflow_run_id=$2 AND task_type='workflow' AND status='ready' AND last_claim_error IS NOT NULL")
            .bind(DB::bind_time(now())).bind(run_id).execute(&mut **tx).await?;
        // An update's task doesn't deliver the request (Server #2063).
        if !Self::turn_open(tx, run_id).await? {
            Self::create_task(tx, run_id, queue, "workflow", json!({"resume_source_kind":"cancellation_request",
                "resume_source_id":request_id,"workflow_command_id":request_id})).await?;
        }
        Self::hold_waiting_activities(tx, run_id).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    /// A cancelled run whose cleanup can't be handed out closes at once.
    pub(super) async fn close_without_hand_out(&self, run_id: &str, why: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND status IN ('pending','running','waiting') AND cancellation_request_command_id IS NOT NULL")
            .bind(run_id).fetch_optional(&mut *tx).await?;
        let Some(run) = run else { return Ok(()) };
        Self::finish_without_cleanup(&mut tx, &run, &format!("The cleanup couldn't run: the Server can't hand out the workflow task. {why}")).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(())
    }

    /// Closes a cancelled run whose cleanup can't run, with the reason.
    pub(super) async fn finish_without_cleanup(tx: &mut Transaction<'_, DB>, run: &DB::Row, reason: &str) -> Result<()> {
        if !Box::pin(Self::time_out_without_cleanup(tx, run, reason)).await? {
            Box::pin(Self::finish_root_cancellation(tx, run, None, Some(reason), None)).await?;
        }
        tx.summary_changed(&DB::string(run, "id")?);
        Ok(())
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
        let answer = self.request_cancellation_in(&mut tx, workflow_id, selected_run, reason, budget, codec, context, trace_parent).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(answer)
    }

    /// Whether the run has nothing to clean up: a standalone activity has no
    /// workflow code, and a run that no worker has ever picked up hasn't done
    /// anything. A run that continues another one, or was redriven from it,
    /// can hold what the earlier run did, and an imported run what it did
    /// elsewhere.
    pub(super) async fn nothing_to_clean_up(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<bool> {
        if DB::string(run, "workflow_type")? == super::standalone_activities::HOST_TYPE {
            return Ok(true);
        }
        let run_id = DB::string(run, "id")?;
        Ok(DB::optional_string(run, "import_source")?.is_none()
            && !Self::turn_since(tx, &run_id, None).await?
            && Self::query("SELECT id FROM workflow_links WHERE child_workflow_run_id=$1 AND link_type IN ('continue_as_new','redrive') LIMIT 1")
                .bind(&run_id).fetch_optional(&mut **tx).await?.is_none())
    }

    /// [`request_cancellation`](Self::request_cancellation) in the caller's
    /// transaction, in this store's namespace: also for a schedule's
    /// `cancel_other` and a cancelled service call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_cancellation_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        workflow_id: &str,
        selected_run: Option<&str>,
        reason: Option<String>,
        budget: i64,
        codec: Arc<Semaphore>,
        context: Option<Value>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let instance = Self::query(
            "SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2",
        )
        .bind(workflow_id)
        .bind(self.namespace.as_ref())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let current = DB::string(&instance, "current_run_id")?;
        let run_id = selected_run.unwrap_or(&current);
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
            .bind(run_id).bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "run_not_found"))?;
        if run_id != current {
            return Err(not_requested(workflow_id, run_id, "selected_run_not_current", "The workflow goes on in a later run."));
        }
        let run_status = DB::string(&run, "status")?;
        let response = |duplicate: bool, pending: Value| {
            json!({"workflow_id":workflow_id,"run_id":run_id,
            "accepted":true,"duplicate":duplicate,"outcome":"cancellation_requested","run_status":run_status,
            "cancellation_request":pending})
        };
        // Read the original durable receipt before checking terminal state or
        // current registrations. A duplicate never creates a new budget.
        if let Some(pending) = Self::cancellation_request(&run)? {
            // During timeout cleanup (Server #1201) the user's request is
            // audited beside the engine's, which it neither replaces nor
            // renews.
            if matches!(run_status.as_str(), "pending" | "running" | "waiting")
                && Self::active_timeout_cleanup(tx, &run).await?.is_some()
            {
                self.audit_timeout_cleanup_request(tx, &run, reason, codec, context, if selected_run.is_some() { "run" } else { "instance" }).await?;
            }
            return Ok((StatusCode::OK, response(true, pending)));
        }
        if !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) {
            return Err(not_requested(workflow_id, run_id, "run_not_active", "The workflow is already closed."));
        }
        if Self::nothing_to_clean_up(tx, &run).await? {
            let blob = reason.as_ref().map(|reason| encode_command_now(json!({"reason": reason}))).transpose()?;
            self.close_workflow_in(tx, super::cancellation::TerminalCommand::Cancel, workflow_id, selected_run, reason, blob, context).await?;
            return Ok((StatusCode::OK, json!({"workflow_id":workflow_id,"run_id":run_id,
                "accepted":true,"duplicate":false,"outcome":"cancelled","run_status":"cancelled","cancellation_request":null})));
        }
        // The Server's `NexusCooperativeCancellationPolicy::requestUnavailable`
        // (Server #1746): an open sync service call must be able to carry the
        // request to the target it started.
        if let Some((status, mut response)) = self.nexus_request_unavailable(tx, &run).await? {
            response["message"] = json!(if status == StatusCode::SERVICE_UNAVAILABLE {
                "The original Nexus target has no eligible live workflow Worker. Retry after its Worker becomes available. No cancellation was accepted."
            } else {
                "The original Nexus call requires an installed cooperative runtime and a capable workflow Worker. See the call and Worker diagnostics."
            });
            return Err(RuntimeError::Protocol { status, response });
        }
        // Parent-child links only: the link between a run and the run it
        // continued as, or was redriven into, propagates no cancellation
        // (Server #2088).
        let links = Self::query("SELECT * FROM workflow_links WHERE link_type='child_workflow' AND (parent_workflow_run_id=$1 OR child_workflow_run_id=$2) ORDER BY id LIMIT 10001")
            .bind(run_id).bind(run_id).fetch_all(&mut **tx).await?;
        if links.len() > 10000 {
            return Err(refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "cancellation_inventory_exceeds_budget",
            ));
        }
        // A child call has a link per run of the child. The latest stands for
        // the call.
        let mut calls = BTreeMap::new();
        for link in links {
            let call = (DB::string(&link, "parent_workflow_run_id")?, DB::optional_number(&link, "sequence")?);
            calls.insert(call, link);
        }
        let mut unsupported_child = false;
        for link in calls.values() {
            if DB::string(link, "parent_workflow_run_id")? == DB::string(link, "child_workflow_run_id")?
                || Self::child_link_policies(tx, link).await?.is_none()
            {
                unsupported_child = true;
                break;
            }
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
        let deadline = Self::timeout_cleanup_capped_deadline(tx, &run, at + chrono::Duration::seconds(budget)).await?;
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
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        if let Some(parent) = trace_parent {
            Self::retain_command_trace(tx, &request_id, parent).await?;
        }
        Self::query("UPDATE workflow_runs SET cancellation_request_command_id=$1,cancellation_requested_at=$2,cancellation_deadline_at=$3,last_progress_at=$4,last_command_sequence=$5 WHERE id=$6")
            .bind(&request_id).bind(DB::bind_time(at)).bind(DB::bind_time(deadline)).bind(DB::bind_time(at)).bind(sequence).bind(run_id).execute(&mut **tx).await?;
        let mut payload = json!({"workflow_command_id":request_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id,
            "command_type":"request_cancellation","cleanup_deadline_at":timestamp(deadline),"cancellation":context});
        if let Some(reason) = reason {
            payload["reason"] = json!(reason);
        }
        Self::announce_cancellation(tx, run_id, &DB::string(&run, "queue")?, &request_id, payload).await?;
        let refreshed = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(run_id)
            .fetch_one(&mut **tx)
            .await?;
        if !matches!(DB::string(&refreshed, "status")?.as_str(), "pending" | "running" | "waiting") {
            return Ok((StatusCode::OK, json!({"workflow_id":workflow_id,"run_id":run_id,"accepted":true,"duplicate":false,
                "outcome":"cancelled","run_status":DB::string(&refreshed, "status")?,"cancellation_request":null,"message":NO_ROOM})));
        }
        let mut receipt = response(
            false,
            Self::cancellation_request(&refreshed)?.expect("authored request"),
        );
        receipt["reason"] = Value::Null;
        Ok((StatusCode::ACCEPTED, receipt))
    }
}

// How long a cancellation waits for the steps that it stopped (Server #2095).
//
// An activity or a child with the policy `wait_cancellation_completed` holds
// the cancellation of its run or scope until it has stopped. Its worker can be
// gone, or never notice. So every wait has an end, and what comes first counts:
//
// - the stop: the worker's confirmation or the late result of the attempt, or
//   the end of the child
// - for an activity, the end of the attempt's lease or of one of its time
//   limits, because nobody works on it with the Server's knowledge any more
// - the limit of the wait (`cleanup_lease::wait_limit`)
//
// The Server writes down the end of an activity's wait as the stop, in the
// transaction that lets the delivery go on. SDK Go replays no delivery without
// it. Until then, a cancelled attempt keeps `lease_expires_at`, and
// `cancellation_scope_recovery_until` of its run says when to look again.
const WAITING_STOPS: &str = "SELECT p.id AS attempt_id,p.lease_owner,p.lease_expires_at,p.workflow_task_id,e.id AS execution_id,e.sequence,e.heartbeat_deadline_at,e.close_deadline_at,e.schedule_to_close_deadline_at FROM activity_attempts p JOIN activity_executions e ON e.id=p.activity_execution_id WHERE p.workflow_run_id=$1 AND p.status='cancelled' AND p.lease_expires_at IS NOT NULL ORDER BY e.sequence";

/// Runs whose cancellation waits for a step, and where a wait has ended. Only a
/// cancelled run has a `cancellation_deadline_at`, so the scan reads no others.
/// Scopes of other runs have time until the next repair pass.
pub(super) const CANCELLATION_WAITS_ENDED: &str = "SELECT id FROM workflow_runs WHERE status='waiting' AND cancellation_deadline_at>$1 AND cancellation_scope_recovery_until<=$2 AND cancellation_delivery_sequence IS NULL AND NOT EXISTS (SELECT 1 FROM workflow_tasks t WHERE t.workflow_run_id=workflow_runs.id AND t.task_type='workflow' AND t.status IN ('ready','leased')) ORDER BY cancellation_deadline_at,id LIMIT $3";

store_methods! {
    /// The scheduler tick's part of the repair pass's `deadline_expired_task`:
    /// a cleanup can be too short to wait for that pass.
    pub(super) async fn resume_ended_waits(&self) -> Result<()> {
        const PASS: &str = "cancellation_waits";
        const BATCH: usize = 50;
        let at = now();
        let due = Self::query(CANCELLATION_WAITS_ENDED).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(self.failed_rows.limit(PASS, BATCH)).fetch_all(&self.pool).await?
            .iter().map(|run| DB::string(run, "id").map(Due::run)).collect::<Result<Vec<_>>>()?;
        let mut woke = false;
        for run in &self.failed_rows.select(PASS, due, BATCH) {
            let resumed = self.failed_rows.settle(PASS, run, self.deadline_expired_task(&run.id).await)?;
            woke |= resumed.is_some_and(|(woke, _)| woke);
        }
        if woke {
            self.wake.notify_waiters();
        }
        Ok(())
    }

    /// Records the stop of every cancelled activity of an open run whose wait
    /// is over, and wakes the delivery that it held. Returns whether it woke,
    /// and when the next wait ends.
    pub(super) async fn end_stop_waits(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<(bool, Option<DateTime<Utc>>)> {
        let mut woke = false;
        let mut next: Option<DateTime<Utc>> = None;
        for wait in Self::query(WAITING_STOPS).bind(run_id).fetch_all(&mut **tx).await? {
            let (attempt, execution) = (DB::string(&wait, "attempt_id")?, DB::string(&wait, "execution_id")?);
            let (run, facts) = Self::scope_run(tx, run_id).await?;
            let events = Self::scope_events(tx, run_id).await?;
            let Some(cancelled) = events.iter().find(|event| event.kind == "ActivityCancelled"
                && event.payload["activity_execution_id"] == execution.as_str() && event.payload["activity_attempt_id"] == attempt.as_str())
            else {
                continue;
            };
            let (Some((request_id, root_request_id, requested_end)), Some(cleanup_ends), Some(limit)) = (cancellation_facts(&events, &facts, cancelled),
                stop_deadline(&events, &facts, cancelled), stop_limit(&events, &facts, cancelled))
            else {
                continue;
            };
            let mut ends = (limit, "wait_limit");
            for (column, evidence) in [
                ("schedule_to_close_deadline_at", "schedule_to_close_timeout"),
                ("close_deadline_at", "start_to_close_timeout"),
                ("heartbeat_deadline_at", "heartbeat_timeout"),
                ("lease_expires_at", "lease_expired"),
            ] {
                if let Some(at) = DB::optional_instant(&wait, column)? && at <= ends.0 {
                    ends = (at, evidence);
                }
            }
            let at = now();
            if at < ends.0 {
                next = Some(next.map_or(ends.0, |next| next.min(ends.0)));
                continue;
            }
            let task_id = DB::string(&wait, "workflow_task_id")?;
            let mut payload = json!({"sequence":DB::number(&wait,"sequence")?,"activity_execution_id":execution,
                "activity_attempt_id":attempt,"lease_owner":DB::optional_string(&wait,"lease_owner")?,
                "cancellation_history_event_id":cancelled.id,"request_id":request_id,"root_request_id":root_request_id,
                "cleanup_deadline_at":requested_end,"callback_state":"stopped","evidence_source":ends.1,
                "wait_ended_at":timestamp(ends.0),"acknowledged_at":timestamp(at),
                "cleanup_ends_at":timestamp(cleanup_ends),"received_after_deadline":at >= cleanup_ends});
            payload["task"] = cancelled.payload["task"].clone();
            if cancelled.payload["local_activity"] == true {
                // As in the worker's own receipt: the claim that ran it.
                payload["task"] = events.iter().find(|event| event.kind == "ActivityStarted" && event.payload["activity_attempt_id"] == attempt.as_str())
                    .map_or(Value::Null, |started| started.payload["task"].clone());
                payload["execution_mode"] = json!("local");
                payload["local_activity"] = json!(true);
                payload["workflow_task_id"] = json!(task_id);
            }
            Self::append_by_command_id(tx, run_id, "ActivityCancellationAcknowledged", payload, Some(&task_id), &request_id).await?;
            Self::stop_wait_ended(tx, &attempt).await?;
            let receipt = Self::query("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1")
                .bind(run_id).fetch_one(&mut **tx).await?;
            woke |= Self::resume_after_stop(tx, &run, &facts, &request_id, &execution, &DB::string(&receipt, "id")?).await?;
            tx.summary_changed(run_id);
        }
        if let Some(next) = next {
            Self::look_again(tx, run_id, next).await?;
        }
        Ok((woke, next))
    }

    /// History has the stop of this attempt.
    pub(super) async fn stop_wait_ended(tx: &mut Transaction<'_, DB>, attempt_id: &str) -> Result<()> {
        Self::query("UPDATE activity_attempts SET lease_expires_at=NULL WHERE id=$1 AND status='cancelled'")
            .bind(attempt_id).execute(&mut **tx).await?;
        Ok(())
    }

    /// The repair pass looks at a waiting run at this time, or earlier.
    pub(super) async fn look_again(tx: &mut Transaction<'_, DB>, run_id: &str, at: DateTime<Utc>) -> Result<()> {
        Self::query("UPDATE workflow_runs SET cancellation_scope_recovery_until=$1 WHERE id=$2 AND (cancellation_scope_recovery_until IS NULL OR cancellation_scope_recovery_until>$3)")
            .bind(DB::bind_time(at)).bind(run_id).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    /// Ends the waits of a waiting run that are over, and wakes what they held.
    /// Returns whether it woke, and when to look again.
    pub(super) async fn resume_after_waits(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<(bool, Option<DateTime<Utc>>)> {
        let (stopped, next_stop) = Self::end_stop_waits(tx, run_id).await?;
        let (scope, next_scope) = Self::resume_overdue_scope_delivery(tx, run_id).await?;
        let (child, next_child) = Self::resume_after_child_wait(tx, run_id).await?;
        Ok((stopped || scope || child, [next_stop, next_scope, next_child].into_iter().flatten().min()))
    }

    /// The same for a run whose cancellation waits for a child to end.
    async fn resume_after_child_wait(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<(bool, Option<DateTime<Utc>>)> {
        let (run, facts) = Self::scope_run(tx, run_id).await?;
        let (Some(request_id), Some(deadline)) = (facts.request_id.as_deref(), DB::optional_instant(&run, "cancellation_deadline_at")?) else {
            return Ok((false, None));
        };
        if facts.status != "waiting" || DB::optional_number(&run, "cancellation_delivery_sequence")?.is_some() || Self::turn_open(tx, run_id).await? {
            return Ok((false, None));
        }
        let limit = Self::scope_events(tx, run_id).await?.iter()
            .filter(|event| event.kind == "ChildCancellationRequested" && event.command_id.as_deref() == Some(request_id)
                && event.payload["policy"] == "wait_cancellation_completed")
            .filter_map(|event| Some(super::cleanup_lease::wait_limit(event.recorded_at?, deadline)))
            .max();
        match limit {
            Some(limit) if now() < limit => Ok((false, Some(limit))),
            Some(_) => Ok((Self::resume_undelivered_cancellation(tx, &run, &DB::string(&run, "queue")?).await?.is_some(), None)),
            None => Ok((false, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_converts_the_boundary_events_statement() {
        assert_eq!(sqlx::MySql::statement(BOUNDARY_EVENTS_SQL).matches('?').count(), 1);
    }
}
