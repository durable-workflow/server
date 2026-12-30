//! Workflow-task cancellation scopes, as published Server 2.11 serves them
//! (`CancellationScopeController` over Workflow 2.10's portable scope opening
//! and delivery, `CancellationScopeRequests` and `CancellationScopeDelivery`).
//!
//! A scope is a node of a per-run tree rooted at the implicit `root` scope,
//! kept only in history: `CancellationScopeOpened` records it at a durable
//! command sequence, completion commands join it by `cancellation_scope_id`,
//! a run cancellation request records `CancellationScopeRequested` for every
//! unshielded descendant of root, and a worker holding a claim prepares a
//! scope's delivery (freezing its subtree inventory) and delivers it (fencing
//! every member, then recording the barrier). Scope delivery never closes the
//! run, releases the claim or creates a task.
//!
//! Native delivers activity, timer, child, prepared local activity, signal
//! wait and condition wait members (`ScopedWaitCancellation`, Server #1808).
//! A parallel boundary below the next sequence, and a selection handle over a
//! range below it, are checked as PHP's `validateCallBoundary` does.
use super::scope_cleanup_time as cleanup_time;
use super::store::{capabilities_slot, id, now};
use super::transaction::Transaction;
use super::{RuntimeError, refuse};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;

pub(super) const ROOT: &str = "root";
/// The resume source of the task left when the cleanup time of a held
/// delivery is over, so that the worker delivers it (Server #1991, #2054).
pub(super) const CLEANUP_ENDED_RESUME: &str = "cancellation_scope_cleanup_ended";
const SCOPE_SCHEMA: &str = "durable-workflow.cancellation-scope/v1";
const REQUEST_SCHEMA: &str = "durable-workflow.cancellation-scope-request/v1";
const PREPARATION_SCHEMA: &str = "durable-workflow.cancellation-scope-preparation/v5";
const DELIVERY_SCHEMA: &str = "durable-workflow.cancellation-scope-delivery/v1";
const SCOPED_CONTEXT_SCHEMA: &str = "durable-workflow.scoped-cancellation-context/v1";
const ACTIVITY_SCOPE_SCHEMA: &str = "durable-workflow.activity-scope-cancellation/v1";
const TIMER_SCOPE_SCHEMA: &str = "durable-workflow.scoped-timer-cancellation/v1";
const CHILD_SCOPE_SCHEMA: &str = "durable-workflow.scoped-child-cancellation/v1";
const WAIT_SCOPE_SCHEMA: &str = "durable-workflow.scoped-wait-cancellation/v1";
/// Server #1800: workflow code requests a scope's cancellation.
pub(super) const REQUEST_COMMAND: &str = "request_scope_cancellation";
/// The command's step event, at its authored sequence.
pub(super) const REQUEST_STEP_EVENT: &str = "ScopeCancellationRequested";
const REQUEST_STEP_SCHEMA: &str = "durable-workflow.scope-cancellation-request/v1";
const CONFLICT_EVENT: &str = "CancellationScopeRequestConflicted";
/// `CancellationScopeRequests::request`'s default and bounds.
const DEFAULT_CLEANUP_SECONDS: i64 = 30;
const MAX_CLEANUP_SECONDS: i64 = 3600;
const MAX_REASON_CHARACTERS: usize = 1000;
/// Server #1800: the advertised scope execution capability.
pub(super) const CAPABILITY: &str = "cancellation_scopes";

/// `server_capabilities.cancellation_scopes`, version 1.
pub(super) fn capability() -> Value {
    json!({"supported": true, "version": 1, "minimum_protocol_version": "1.20", "worker_capability": "cooperative_cancellation",
        "request_command": REQUEST_COMMAND, "routes": ["open", "checkpoint", "prepare", "deliver"],
        "checkpoint_local_activities": true, "late_delivery": true,
        "member_kinds": member_kinds(), "refused_member_kinds": refused_member_kinds(), "delivery_call_kinds": DELIVERY_CALL_KINDS,
        "activity_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
        "child_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
        "child_request_context": "durable-workflow.cancellation-context/v1", "competing_roots": "conflict_recorded"})
}
/// A prepared local activity joins a scope only while prepared local
/// activities are served (Server #1808).
/// Signal and condition waits join a scope too (Server #1808).
fn member_kinds() -> Vec<&'static str> {
    let mut kinds = vec!["activity", "timer", "child_workflow"];
    if super::prepared_local::ADVERTISED {
        kinds.push("local_activity");
    }
    kinds.extend(["signal_wait", "condition_wait"]);
    kinds
}

fn refused_member_kinds() -> Vec<&'static str> {
    let mut kinds = Vec::new();
    if !super::prepared_local::ADVERTISED {
        kinds.push("local_activity");
    }
    kinds
}

/// The boundary kinds scope delivery accepts (Server #1808). An SDK that
/// finds no such list assumes every kind but `selection_handle`.
const DELIVERY_CALL_KINDS: &[&str] =
    &["activity", "local_activity", "timer", "condition", "signal", "child", "parallel", "selection_handle"];
use super::memo_limits::COMMAND_BATCH_SIZE as SPAN_LIMIT;
/// The command types whose `cancellation_scope_id` records membership.
const MEMBER_COMMANDS: &[&str] = &["schedule_activity", "start_timer", "start_child_workflow", "open_signal_wait", "open_condition_wait"];
/// The command types the admission guard lets carry a scope.
const SCOPED_COMMANDS: &[&str] =
    &["schedule_activity", "start_timer", "start_child_workflow", "prepare_local_activity", "open_signal_wait", "open_condition_wait"];
/// `WorkflowStepHistory::WORKFLOW_STEP_EVENT_TYPES`.
const STEP_EVENTS: &[&str] = &[
    "CancellationScopeOpened", "ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded", "ActivityRetryScheduled",
    "ActivityCompleted", "ActivityFailed", "ActivityCancelled", "ActivityTimedOut", "ChildWorkflowScheduled", "ChildRunStarted",
    "ChildRunCompleted", "ChildRunFailed", "ChildRunCancelled", "ChildRunTerminated", "ServiceCallStarted", "ServiceCallCompleted",
    "ServiceCallFailed", "ServiceCallCancelled", "WorkflowContinuedAsNew", "ConditionWaitOpened", "ConditionWaitSatisfied",
    "ConditionWaitTimedOut", "SignalWaitOpened", "SignalApplied", "MemoUpserted", "SearchAttributesUpserted", "SideEffectRecorded",
    "VersionMarkerRecorded", "TimerScheduled", "TimerFired", "TimerCancelled",
    // Native's signal-external command owns its sequence (Server #1134).
    "ExternalSignalRequested",
    // Native's scope cancellation request owns its sequence (Server #1800).
    "ScopeCancellationRequested",
];
/// The commands that are no step of the workflow and take no sequence.
const NO_STEP: [&str; 4] =
    ["complete_update", "fail_update", super::condition_waits::RESOLVE, super::selection_cancellation::COMMAND];
const OPERATION_EVENTS: &[&str] =
    &["ActivityScheduled", "TimerScheduled", "ChildWorkflowScheduled", "SignalWaitOpened", "ConditionWaitOpened"];

type Result<T> = std::result::Result<T, RuntimeError>;

/// A scope engine refusal; the routes answer it with their refusal shape.
fn no(reason: &'static str) -> RuntimeError {
    refuse(StatusCode::CONFLICT, reason)
}

/// PHP's `toISOString`: UTC with microseconds.
pub(super) fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn instant(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|at| at.with_timezone(&Utc))
}

/// PHP's default `json_encode`, as its descriptor hashes read it: `/` and
/// every non-ASCII character escaped. Objects keep the order given.
fn php_json(value: &Value, out: &mut String) {
    use std::fmt::Write;
    match value {
        Value::String(text) => {
            out.push('"');
            for character in text.chars() {
                match character {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '/' => out.push_str("\\/"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    character if character.is_ascii() && (character as u32) >= 0x20 => out.push(character),
                    character => {
                        for unit in character.encode_utf16(&mut [0; 2]) {
                            write!(out, "\\u{unit:04x}").expect("string write");
                        }
                    }
                }
            }
            out.push('"');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                php_json(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// `hash('sha256', json_encode($facts))` over a list of facts. Parallel
/// metadata objects arrive pre-encoded in PHP's key order.
fn descriptor_hash(facts: &[Value], encoded_tail: Option<&str>) -> String {
    let mut encoded = String::from("[");
    for (index, fact) in facts.iter().enumerate() {
        if index > 0 {
            encoded.push(',');
        }
        php_json(fact, &mut encoded);
    }
    if let Some(tail) = encoded_tail {
        encoded.push(',');
        encoded.push_str(tail);
    }
    encoded.push(']');
    Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `ParallelChildGroup::metadataPathFromPayload`, encoded as PHP's
/// `json_encode` writes it (each entry's keys in PHP's order).
fn parallel_path_json(payload: &Value) -> String {
    fn single(payload: &Value) -> Option<Vec<(&'static str, Value)>> {
        let group = payload["parallel_group_id"].as_str()?;
        let kind = payload["parallel_group_kind"].as_str().map(str::to_owned).or_else(|| {
            [("parallel-activities:", "activity"), ("parallel-calls:", "mixed"), ("parallel-timers:", "timer"),
                ("parallel-children:", "child"), ("select-calls:", "mixed")]
                .iter()
                .find(|(prefix, _)| group.starts_with(prefix))
                .map(|(_, kind)| (*kind).to_owned())
        })?;
        let mode = payload["parallel_group_mode"]
            .as_str()
            .filter(|mode| !mode.is_empty())
            .map(str::to_owned)
            .or_else(|| group.starts_with("select-calls:").then(|| "select".to_owned()));
        let base = payload["parallel_group_base_sequence"].as_i64()?;
        let size = payload["parallel_group_size"].as_i64().filter(|size| *size >= 1)?;
        let index = payload["parallel_group_index"].as_i64()?;
        let select = mode.as_deref() == Some("select");
        let key = &payload["selection_member_key"];
        if select && !(key.is_string() && key.as_str() != Some("") || key.is_i64()) {
            return None;
        }
        let mut fields = vec![("parallel_group_id", json!(group)), ("parallel_group_kind", json!(kind))];
        if select {
            fields.push(("parallel_group_mode", json!("select")));
        } else if let Some(policy) = super::activity_metadata::recorded_policy(payload) {
            // Workflow's `singleMetadataFromPayload` keeps an all-group
            // policy in this position.
            fields.push(("parallel_group_policy", json!(policy)));
        }
        fields.extend([("parallel_group_base_sequence", json!(base)), ("parallel_group_size", json!(size)),
            ("parallel_group_index", json!(index))]);
        if select {
            fields.push(("selection_member_key", key.clone()));
        }
        for field in ["selection_member_index", "selection_member_base_sequence", "selection_member_size"] {
            if let Some(value) = payload[field].as_i64() {
                fields.push((field, json!(value)));
            }
        }
        if let Some(kind) = payload["selection_member_kind"].as_str().filter(|kind| !kind.is_empty()) {
            fields.push(("selection_member_kind", json!(kind)));
        }
        Some(fields)
    }
    let mut path: Vec<Vec<(&'static str, Value)>> =
        payload["parallel_group_path"].as_array().into_iter().flatten().filter_map(single).collect();
    if path.is_empty() {
        path.extend(single(payload));
    }
    let mut encoded = String::from("[");
    for (index, entry) in path.iter().enumerate() {
        if index > 0 {
            encoded.push(',');
        }
        encoded.push('{');
        for (position, (key, value)) in entry.iter().enumerate() {
            if position > 0 {
                encoded.push(',');
            }
            php_json(&json!(key), &mut encoded);
            encoded.push(':');
            php_json(value, &mut encoded);
        }
        encoded.push('}');
    }
    encoded.push(']');
    encoded
}

/// One history event of a run, as the scope engine reads it. The payload
/// is shared, so a cached history is cheap to hand out again.
#[derive(Clone, Debug)]
pub(super) struct Event {
    pub(super) id: String,
    pub(super) sequence: i64,
    pub(super) kind: String,
    pub(super) payload: Arc<Value>,
    pub(super) command_id: Option<String>,
    /// Absent only in a row that this Server did not write.
    pub(super) recorded_at: Option<DateTime<Utc>>,
}

/// The history one transaction has read for one run. It lives in the
/// transaction, which holds the transition lock, so it ends with the commit
/// or rollback. History in a transaction only grows by appended sequences:
/// the in-place payload update (`attribute_worker_terminal`) and the deletes
/// (retention pruning, namespace deletion) clear this, so a later read only
/// fetches rows past the last sequence.
#[derive(Clone)]
pub(super) struct HistoryCache {
    run_id: String,
    events: Arc<Vec<Event>>,
}

/// The run's cancellation request, its scopes, and how far each scope's own
/// cancellation has come. Most checks need no more than that.
const SCOPE_MARKERS: [&str; 5] = ["CancellationScopeOpened", "CancellationScopeRequested", "CancellationScopeDeliveryPrepared",
    "CancellationScopeDelivered", "CooperativeCancellationRequested"];
const SCOPE_MARKERS_SQL: &str = "SELECT id,sequence,event_type,payload,workflow_command_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CancellationScopeOpened','CancellationScopeRequested','CancellationScopeDeliveryPrepared','CancellationScopeDelivered','CooperativeCancellationRequested') ORDER BY sequence";

/// One page of `scope_events`. With only a lower end and a limit, PostgreSQL
/// may sort the whole rest of the history for each page.
const SCOPE_EVENTS_SQL: &str = "SELECT id,sequence,event_type,payload,workflow_command_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND sequence<=$3 ORDER BY sequence";
const SCOPE_PAGE: i64 = 2000;
const NEXT_EVENT_SQL: &str = "SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 ORDER BY sequence LIMIT 1";

/// The run whose history [`begin_with_history`](super::store::Store::begin_with_history)
/// reads: that of a task.
pub(super) const TASK_RUN: &str = "SELECT workflow_run_id AS id FROM workflow_tasks WHERE id=$1";
/// The run of a task, if it's cancelled. No other end needs the history.
pub(super) const CANCELLED_TASK_RUN: &str = "SELECT r.id FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1 AND r.cancellation_request_command_id IS NOT NULL";
/// The current run of a workflow, if it's open: the Server can deliver a
/// cancellation with the request.
pub(super) const OPEN_RUN: &str = "SELECT r.id FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1 AND r.status IN ('pending','running','waiting')";

/// What a workflow or an activity passed on. No check reads it, and it can be
/// large, so a history in memory goes without.
const USER_DATA: [&str; 13] = ["arguments", "result", "input", "output", "entries", "attributes", "exception", "failure", "details",
    "progress", "value", "message", "command"];

/// Drops the user data of a recorded step. The events of a cancellation are
/// compared whole and keep everything.
fn drop_user_data(event: &mut Event) {
    if event.kind.contains("Cancel") {
        return;
    }
    let Some(payload) = Arc::get_mut(&mut event.payload).and_then(Value::as_object_mut) else {
        return;
    };
    payload.retain(|key, _| !USER_DATA.contains(&key.as_str()));
    for descriptor in ["activity", "activity_attempt", "child_workflow"] {
        if let Some(descriptor) = payload.get_mut(descriptor).and_then(Value::as_object_mut) {
            descriptor.retain(|key, _| !USER_DATA.contains(&key.as_str()));
        }
    }
}

/// A recorded scope, from its `CancellationScopeOpened` event.
#[derive(Clone, Debug)]
pub(super) struct Scope {
    pub(super) id: String,
    pub(super) parent: String,
    pub(super) shield: bool,
    pub(super) sequence: i64,
    pub(super) event_id: String,
}

/// The run columns the engine reads.
#[derive(Clone, Debug)]
pub(super) struct RunFacts {
    pub(super) id: String,
    pub(super) instance: String,
    pub(super) status: String,
    pub(super) request_id: Option<String>,
    pub(super) execution_deadline: Option<DateTime<Utc>>,
    pub(super) run_deadline: Option<DateTime<Utc>>,
}

impl RunFacts {
    fn terminal(&self) -> bool {
        !matches!(self.status.as_str(), "pending" | "running" | "waiting")
    }
}

/// `CancellationScopeHistory::forRun`: the run's scopes in sequence order.
/// A parent is recorded before its child, so the tree has no cycles.
pub(super) fn scopes(events: &[Event], run_id: &str) -> Result<Vec<Scope>> {
    let mut found: Vec<Scope> = Vec::new();
    for event in events.iter().filter(|event| event.kind == "CancellationScopeOpened") {
        let payload: &Value = &event.payload;
        let (Some(id), Some(parent), Some(shield), Some(sequence)) = (
            payload["scope_id"].as_str(),
            payload["parent_scope_id"].as_str(),
            payload["shield_parent"].as_bool(),
            payload["sequence"].as_i64(),
        ) else {
            return Err(no("cancellation_scope_history_invalid"));
        };
        let parent_scope = found.iter().find(|scope| scope.id == parent);
        if payload["schema"] != SCOPE_SCHEMA
            || payload["workflow_run_id"] != run_id
            || id.is_empty()
            || id == ROOT
            || found.iter().any(|scope| scope.id == id || scope.sequence == sequence)
            || parent.is_empty()
            || sequence < 1
            || (parent != ROOT && parent_scope.is_none_or(|scope| scope.sequence >= sequence))
        {
            return Err(no("cancellation_scope_history_invalid"));
        }
        found.push(Scope { id: id.to_owned(), parent: parent.to_owned(), shield, sequence, event_id: event.id.clone() });
    }
    Ok(found)
}

fn find<'a>(scopes: &'a [Scope], id: &str) -> Option<&'a Scope> {
    scopes.iter().find(|scope| scope.id == id)
}

/// `CancellationScopeHistory::ancestry`: root first.
fn ancestry(scopes: &[Scope], scope_id: &str) -> Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut current = scope_id.to_owned();
    while current != ROOT {
        let scope = find(scopes, &current).ok_or_else(|| no("cancellation_scope_not_recorded"))?;
        chain.push(current.clone());
        current = scope.parent.clone();
    }
    chain.push(ROOT.to_owned());
    chain.reverse();
    Ok(chain)
}

/// `CancellationScopeHistory::isRecordedBefore`: a scope owns only later
/// operations; omission means root.
pub(super) fn recorded_before(scopes: &[Scope], scope_id: &str, sequence: i64) -> bool {
    sequence >= 1 && (scope_id == ROOT || find(scopes, scope_id).is_some_and(|scope| scope.sequence < sequence))
}

fn assert_scope(scopes: &[Scope], scope_id: &str) -> Result<()> {
    if scope_id == ROOT {
        return Err(no("root_scope_requires_run_cancellation"));
    }
    find(scopes, scope_id).map(|_| ()).ok_or_else(|| no("cancellation_scope_not_recorded"))
}

/// The scope's accepted `CancellationScopeRequested` event.
fn accepted<'a>(events: &'a [Event], scope_id: &str) -> Result<Option<&'a Event>> {
    let mut matching = events.iter().filter(|event| event.kind == "CancellationScopeRequested" && event.payload["scope_id"] == scope_id);
    let first = matching.next();
    if matching.next().is_some() {
        return Err(no("cancellation_scope_request_history_invalid"));
    }
    Ok(first)
}

/// `CancellationScopeRequests::context`: the accepted scoped context.
fn context(events: &[Event], scopes: &[Scope], run_id: &str, scope_id: &str) -> Result<Option<Value>> {
    assert_scope(scopes, scope_id)?;
    let Some(event) = accepted(events, scope_id)? else {
        return Ok(None);
    };
    let payload: &Value = &event.payload;
    let context = &payload["cancellation"];
    if payload["schema"] != REQUEST_SCHEMA
        || payload["workflow_run_id"] != run_id
        || !context.is_object()
        || payload.get("parent_scope_id").is_none()
        || context_request(context) != payload["request_id"].as_str()
        || last_lineage(context)["scope_id"] != scope_id
    {
        return Err(no("cancellation_scope_request_history_invalid"));
    }
    Ok(Some(context.clone()))
}

fn last_lineage(context: &Value) -> &Value {
    context["lineage"].as_array().and_then(|lineage| lineage.last()).unwrap_or(&Value::Null)
}

fn context_request(context: &Value) -> Option<&str> {
    last_lineage(context)["request_id"].as_str()
}

/// Whether a `CancellationScopeDelivered` gave the workflow the run's own
/// cancellation, and not one that the workflow asked for itself (Server #2195).
pub(super) fn delivers_run_request(payload: &Value, run_id: &str, request_id: &str) -> bool {
    payload["cancellation"]["lineage"].as_array().into_iter().flatten().any(|entry| {
        entry["scope_id"] == ROOT && entry["workflow_run_id"] == run_id && entry["request_id"] == request_id
    })
}

fn context_deadline(context: &Value) -> Option<DateTime<Utc>> {
    instant(&last_lineage(context)["cleanup_deadline_at"])
}

/// The run request's `CancellationContext`, from its requested event.
fn run_context<'a>(events: &'a [Event], run: &RunFacts) -> Option<&'a Value> {
    run_request(events, run).map(|event| &event.payload["cancellation"]).filter(|context| context.is_object())
}

fn run_request<'a>(events: &'a [Event], run: &RunFacts) -> Option<&'a Event> {
    let request = run.request_id.as_deref()?;
    events.iter().find(|event| event.kind == "CooperativeCancellationRequested" && event.command_id.as_deref() == Some(request))
}

/// `ScopedCancellationContext::fromRunContext` for a root request.
fn scoped_from_run(context: &Value) -> Value {
    let deadline = context["cleanup_deadline_at"].clone();
    let mut root = context.clone();
    root["request_id"] = context["root_request_id"].clone();
    root["parent_request_id"] = Value::Null;
    root["lineage"] = json!([context["lineage"][0].clone()]);
    let lineage: Vec<Value> = context["lineage"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let mut entry = entry.clone();
            entry["scope_id"] = json!(ROOT);
            entry["cleanup_deadline_at"] = deadline.clone();
            entry
        })
        .collect();
    json!({"schema": SCOPED_CONTEXT_SCHEMA, "root_context": root, "lineage": lineage})
}

/// `ScopedCancellationContext::forDescendant`.
fn for_descendant(parent: &Value, request_id: &str, run: &RunFacts, scope_id: &str) -> Value {
    let mut context = parent.clone();
    let deadline = last_lineage(parent)["cleanup_deadline_at"].clone();
    if let Some(lineage) = context["lineage"].as_array_mut() {
        lineage.push(json!({"request_id": request_id, "workflow_instance_id": run.instance, "workflow_run_id": run.id,
            "scope_id": scope_id, "cleanup_deadline_at": deadline}));
    }
    context
}

/// A validated `request_scope_cancellation` command (Server #1800).
pub(super) struct ScopeCancellationRequest {
    pub(super) scope_id: String,
    pub(super) reason: Option<String>,
    pub(super) cleanup_timeout_seconds: i64,
}

/// The command's own fields, before anything is written: a scope id, an
/// optional reason and an optional cleanup budget, and nothing else. A
/// scope id that names no earlier scope is the membership guard's refusal.
pub(super) fn request_command(command: &Value) -> Result<ScopeCancellationRequest> {
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_scope_cancellation_request");
    let fields = command.as_object().ok_or_else(invalid)?;
    if fields.keys().any(|field| !matches!(field.as_str(), "type" | "scope_id" | "reason" | "cleanup_timeout_seconds")) {
        return Err(invalid());
    }
    let scope_id = command["scope_id"].as_str().filter(|scope| !scope.trim().is_empty() && scope.chars().count() <= 255)
        .ok_or_else(invalid)?.to_owned();
    let reason = match command.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(reason)) if reason.chars().count() <= MAX_REASON_CHARACTERS => Some(reason.clone()),
        Some(_) => return Err(invalid()),
    };
    let cleanup_timeout_seconds = match command.get("cleanup_timeout_seconds") {
        None | Some(Value::Null) => DEFAULT_CLEANUP_SECONDS,
        Some(seconds) => seconds.as_i64().filter(|seconds| (1..=MAX_CLEANUP_SECONDS).contains(seconds)).ok_or_else(invalid)?,
    };
    Ok(ScopeCancellationRequest { scope_id, reason, cleanup_timeout_seconds })
}

/// `CancellationScopeRequests::directContext` with the workflow as the
/// requester: a new root at this run, its one lineage entry addressed to
/// the scope. Its deadline is the far date: the cleanup time starts with the
/// delivery (Server #2054).
fn direct_context(run: &RunFacts, scope_id: &str, request_id: &str, request: &ScopeCancellationRequest) -> Value {
    let requested_at = now();
    let deadline = iso(cleanup_time::far(requested_at, [run.execution_deadline, run.run_deadline]));
    let root = json!({"schema": "durable-workflow.cancellation-context/v1", "request_id": request_id, "root_request_id": request_id,
        "root_workflow_instance_id": run.instance, "root_workflow_run_id": run.id, "parent_request_id": null,
        "reason": request.reason, "requester": {"type": "workflow", "id": run.instance, "label": "Workflow"}, "source": "workflow",
        "requested_at": iso(requested_at), "cleanup_deadline_at": deadline,
        "lineage": [{"request_id": request_id, "workflow_instance_id": run.instance, "workflow_run_id": run.id}]});
    json!({"schema": SCOPED_CONTEXT_SCHEMA, "root_context": root, "lineage": [{"request_id": request_id,
        "workflow_instance_id": run.instance, "workflow_run_id": run.id, "scope_id": scope_id, "cleanup_deadline_at": deadline}]})
}

/// The request a scope holds after `request`: its event, or the conflict
/// event that kept it, and whether this call created it.
pub(super) struct Accepted {
    event_id: String,
    request_id: String,
    created: bool,
}

/// `CancellationScopeRequests::authority`: the earliest of the run's
/// deadlines, its request's budget and every requested ancestor's deadline.
/// Only the run's own dates end it. A scope's date from an older Server may
/// have passed: its cancellation is delivered all the same (Server #2054).
#[derive(Clone, Copy, Debug)]
pub(super) struct Authority {
    active: bool,
    deadline: Option<DateTime<Utc>>,
    /// The earliest of the run's own dates.
    run_ends: Option<DateTime<Utc>>,
}

impl Authority {
    fn deadline_at(&self) -> Option<String> {
        self.deadline.map(iso)
    }
    fn usable(&self) -> Result<String> {
        match (self.active, self.deadline_at()) {
            (true, Some(deadline)) => Ok(deadline),
            _ => Err(no("cancellation_scope_authority_expired")),
        }
    }
}

fn authority(run: &RunFacts, events: &[Event], scopes: &[Scope], scope_id: &str) -> Result<Authority> {
    let chain = ancestry(scopes, scope_id)?;
    assert_scope(scopes, scope_id)?;
    let run_ends = run_ends(events, run);
    let mut ceilings = vec![run_ends];
    for ancestor in chain.iter().filter(|ancestor| *ancestor != ROOT) {
        ceilings.push(context(events, scopes, &run.id, ancestor)?.as_ref().and_then(context_deadline));
    }
    let deadline = ceilings.into_iter().flatten().min();
    Ok(Authority { active: !run.terminal() && run_ends.is_none_or(|ends| now() < ends), deadline, run_ends })
}

/// The earliest of the run's deadlines and its own cancellation's.
fn run_ends(events: &[Event], run: &RunFacts) -> Option<DateTime<Utc>> {
    let cancelled = run_context(events, run).and_then(|context| instant(&context["cleanup_deadline_at"]));
    [run.execution_deadline, run.run_deadline, cancelled].into_iter().flatten().min()
}

/// When the cleanup time of a prepared scope ends. It started with the
/// preparation; without a time of its own it counts as over, so the run goes on.
fn cleanup_end(events: &[Event], run: &RunFacts, preparation: &Event) -> DateTime<Utc> {
    instant(&preparation.payload[cleanup_time::ENDS]).unwrap_or_else(|| {
        let request = preparation.payload["scope_id"].as_str().and_then(|scope| accepted(events, scope).ok().flatten());
        cleanup_time::end(request.map_or(&Value::Null, |request| &request.payload), preparation.recorded_at.unwrap_or_default(), run_ends(events, run))
    })
}

/// Until when a prepared scope waits for its steps to stop, at the latest: as
/// long as its cleanup time lasts, and in a cancelled run no longer than the
/// run itself waits, so that the run still gets its cleanup (Server #2095).
fn wait_end(events: &[Event], run: &RunFacts, preparation: &Event) -> DateTime<Utc> {
    let own = cleanup_end(events, run, preparation);
    let Some(request) = run_request(events, run) else {
        return own;
    };
    let begun = preparation.recorded_at.max(request.recorded_at).unwrap_or_default();
    instant(&request.payload["cancellation"]["cleanup_deadline_at"])
        .map_or(own, |ends| own.min(super::cleanup_lease::wait_limit(begun, ends)))
}

/// The same for the preparation with this ID.
fn cleanup_end_of(events: &[Event], run: &RunFacts, preparation_id: &str) -> Option<DateTime<Utc>> {
    events.iter().find(|event| event.kind == "CancellationScopeDeliveryPrepared" && event.id == preparation_id)
        .map(|preparation| cleanup_end(events, run, preparation))
}

/// The unshielded transitive descendants of a scope, in sequence order.
fn descendants<'a>(scopes: &'a [Scope], scope_id: &str) -> Result<Vec<&'a Scope>> {
    if scope_id != ROOT && find(scopes, scope_id).is_none() {
        return Err(no("cancellation_scope_not_recorded"));
    }
    let mut included: BTreeSet<&str> = BTreeSet::from([scope_id]);
    let mut found = Vec::new();
    for scope in scopes {
        if scope.id == scope_id || scope.shield || !included.contains(scope.parent.as_str()) {
            continue;
        }
        included.insert(scope.id.as_str());
        found.push(scope);
    }
    Ok(found)
}

/// An operation event's scope: the flat key, else its descriptor's, else
/// root. `None` when the two disagree or are not strings.
fn membership(event: &Event) -> Option<String> {
    let nested = match event.kind.as_str() {
        "ActivityScheduled" => Some("activity"),
        "TimerScheduled" => Some("timer"),
        "ChildWorkflowScheduled" => Some("child_workflow"),
        _ => None,
    };
    let descriptor = nested.and_then(|key| event.payload.get(key)).cloned().unwrap_or_else(|| json!({}));
    let flat = event.payload.get("cancellation_scope_id");
    let inner = descriptor.get("cancellation_scope_id");
    let address = match (flat, inner) {
        (Some(flat), _) => flat.as_str()?.to_owned(),
        (None, Some(inner)) => inner.as_str()?.to_owned(),
        (None, None) => ROOT.to_owned(),
    };
    if inner.is_some_and(|inner| inner != address.as_str()) {
        return None;
    }
    Some(address)
}

/// The proof that a scheduled local activity is a scope's cleanup. One on its
/// own has it with its preparation, a group's member with the group's admission.
fn scoped_cleanup_proof(scheduled: &Value) -> Option<&Value> {
    ["local_preparation", "local_group_admission"].into_iter()
        .map(|admitted| &scheduled[admitted]["cancellation_cleanup"])
        .find(|proof| proof.get("scope_id").is_some())
}

/// `CancellationScopeDelivery::activityMembers`: each scheduled activity of
/// the scope itself, with its cancellation descriptor hash.
fn activity_members(events: &[Event], scope_id: &str) -> Result<Vec<Value>> {
    let mut members = Vec::new();
    let mut ids = BTreeSet::new();
    let mut sequences = BTreeSet::new();
    for event in events.iter().filter(|event| event.kind == "ActivityScheduled") {
        let payload: &Value = &event.payload;
        let activity = &payload["activity"];
        let nested = activity["cancellation_scope_id"].as_str().unwrap_or(ROOT);
        let flat = payload["cancellation_scope_id"].as_str().unwrap_or(nested);
        if flat != scope_id && nested != scope_id {
            continue;
        }
        if flat != scope_id || nested != scope_id {
            return Err(no("cancellation_scope_delivery_membership_mismatch"));
        }
        let (Some(id), Some(sequence)) = (payload["activity_execution_id"].as_str(), payload["sequence"].as_i64()) else {
            return Err(no("cancellation_scope_activity_history_invalid"));
        };
        if id.is_empty() || activity["id"] != id || sequence < 1 || !ids.insert(id.to_owned()) || !sequences.insert(sequence) {
            return Err(no("cancellation_scope_activity_history_invalid"));
        }
        // `PortableLocalActivityCleanup::isScopedScheduled`: cleanup run
        // inside a delivered scope is not one of its members.
        if let Some(stored) = scoped_cleanup_proof(payload) {
            let delivered = events.iter().find(|delivery| delivery.kind == "CancellationScopeDelivered"
                && stored["delivery_history_event_id"] == delivery.id.as_str());
            if payload["local_activity"] != true || delivered.is_none_or(|delivery| delivery.sequence >= event.sequence) {
                return Err(no("cancellation_scope_cleanup_history_invalid"));
            }
            continue;
        }
        let hash = descriptor_hash(
            &[json!(scope_id), json!(event.id), activity.get("cancellation_policy").cloned().unwrap_or(json!("try_cancel")),
                payload.get("local_activity").cloned().unwrap_or(json!(false)), payload.get("execution_mode").cloned().unwrap_or(Value::Null),
                activity.get("schedule_to_close_deadline_at").cloned().unwrap_or(Value::Null)],
            None,
        );
        members.push(json!({"sequence": sequence, "activity_execution_id": id, "descriptor_hash": hash}));
    }
    Ok(members)
}

/// `ScopedTimerCancellation::members`: each timer of the scope, fired or
/// cancelled ones included, without shielded cleanup timers.
fn timer_members(events: &[Event], scope_id: &str) -> Result<Vec<Value>> {
    let mut members = Vec::new();
    let mut ids = BTreeSet::new();
    let mut sequences: Vec<(i64, Option<String>)> = Vec::new();
    for event in events.iter().filter(|event| event.kind == "TimerScheduled") {
        let payload: &Value = &event.payload;
        let descriptor = payload.get("timer").cloned().unwrap_or_else(|| json!({}));
        if !descriptor.is_object() {
            return Err(no("cancellation_scope_timer_history_invalid"));
        }
        let nested = descriptor["cancellation_scope_id"].as_str().unwrap_or(ROOT);
        let address = payload["cancellation_scope_id"].as_str().unwrap_or(nested);
        if address != scope_id && nested != scope_id {
            continue;
        }
        if address != scope_id || (descriptor.get("cancellation_scope_id").is_some() && nested != scope_id) {
            return Err(no("cancellation_scope_delivery_membership_mismatch"));
        }
        let kind = payload["timer_kind"].as_str().map(str::to_owned);
        let (Some(id), Some(sequence), Some(delay), Some(fire_at)) = (
            payload["timer_id"].as_str(),
            payload["sequence"].as_i64(),
            payload["delay_seconds"].as_i64(),
            payload["fire_at"].as_str(),
        ) else {
            return Err(no("cancellation_scope_timer_history_invalid"));
        };
        let repeated = sequences.iter().find(|(seen, _)| *seen == sequence);
        if id.is_empty() || sequence < 1 || delay < 0 || fire_at.is_empty() || !ids.insert(id.to_owned())
            || repeated.is_some_and(|(_, seen)| !matches!(kind.as_deref(), Some("signal_timeout" | "condition_timeout")) || seen != &kind)
            || instant(&payload["fire_at"]).is_none_or(|at| iso(at) != fire_at)
        {
            return Err(no("cancellation_scope_timer_history_invalid"));
        }
        sequences.push((sequence, kind));
        if payload.get("cancellation_cleanup").is_some() {
            continue;
        }
        let field = |key: &str| payload.get(key).cloned().unwrap_or(Value::Null);
        let hash = descriptor_hash(
            &[json!(scope_id), json!(event.id), json!(sequence), json!(id), json!(delay), json!(fire_at), field("timer_kind"),
                field("condition_wait_id"), field("condition_wait_occurrence_id"), field("signal_wait_id")],
            Some(&parallel_path_json(payload)),
        );
        members.push(json!({"sequence": sequence, "timer_id": id, "descriptor_hash": hash}));
    }
    Ok(members)
}

/// `ScopedChildCancellation::members`: each child of the scope, at its
/// latest run started before preparation, with its descriptor hash.
fn child_members(events: &[Event], run: &RunFacts, scope_id: &str) -> Result<Vec<Value>> {
    let invalid = || no("cancellation_scope_child_history_invalid");
    let text = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    let mut members = Vec::new();
    let mut calls = BTreeSet::new();
    let mut sequences = BTreeSet::new();
    for event in events.iter().filter(|event| event.kind == "ChildWorkflowScheduled") {
        let payload: &Value = &event.payload;
        let descriptor = payload.get("child_workflow").cloned().unwrap_or_else(|| json!({}));
        if !descriptor.is_object() {
            return Err(invalid());
        }
        let nested = descriptor["cancellation_scope_id"].as_str().unwrap_or(ROOT);
        let address = payload["cancellation_scope_id"].as_str().unwrap_or(nested);
        if address != scope_id && nested != scope_id {
            continue;
        }
        if address != scope_id || (descriptor.get("cancellation_scope_id").is_some() && nested != scope_id) {
            return Err(no("cancellation_scope_delivery_membership_mismatch"));
        }
        let sequence = payload["sequence"].as_i64().filter(|sequence| *sequence >= 1).ok_or_else(invalid)?;
        let policy = payload.get("cancellation_policy").cloned().unwrap_or(json!("abandon"));
        let (call, instance) = (&payload["child_call_id"], &payload["child_workflow_instance_id"]);
        let mut child_run = payload["child_workflow_run_id"].clone();
        if !text(call) || !text(instance) || !text(&child_run) || child_run == run.id.as_str()
            || !policy.as_str().is_some_and(|policy| matches!(policy, "try_cancel" | "wait_cancellation_completed" | "abandon"))
            || !calls.insert(call.as_str().unwrap_or_default().to_owned()) || !sequences.insert(sequence)
        {
            return Err(invalid());
        }
        // A retried child is selected only from history committed before
        // preparation, never from its mutable call row.
        let mut last_started = Value::Null;
        for started in events.iter().filter(|candidate| candidate.kind == "ChildRunStarted" && candidate.payload["sequence"] == sequence) {
            let next: &Value = &started.payload;
            if started.sequence <= event.sequence || next["child_call_id"] != *call || next["child_workflow_instance_id"] != *instance
                || !text(&next["child_workflow_run_id"]) || next["child_workflow_run_id"] == run.id.as_str()
                || next.get("cancellation_scope_id").is_some_and(|scope| scope != address)
                || next.get("cancellation_policy").is_some_and(|next| *next != policy)
            {
                return Err(invalid());
            }
            child_run = next["child_workflow_run_id"].clone();
            last_started = json!(started.id);
        }
        let field = |key: &str| payload.get(key).cloned().unwrap_or(Value::Null);
        let hash = descriptor_hash(
            &[json!(scope_id), json!(event.id), json!(sequence), call.clone(), instance.clone(), child_run.clone(), policy.clone(),
                field("parent_close_policy"), field("child_workflow_type"), last_started],
            Some(&parallel_path_json(payload)),
        );
        members.push(json!({"sequence": sequence, "child_call_id": call, "child_workflow_instance_id": instance,
            "child_workflow_run_id": child_run, "cancellation_policy": policy, "descriptor_hash": hash}));
    }
    Ok(members)
}

/// `ScopedWaitCancellation::members` (Server #1808): each signal and
/// condition wait of the scope itself, resolved ones included, with its one
/// timeout timer and its descriptor hash.
fn wait_members(events: &[Event], scope_id: &str) -> Result<Vec<Value>> {
    let invalid = || no("cancellation_scope_wait_history_invalid");
    let mut members = Vec::new();
    let mut ids = BTreeSet::new();
    for event in events {
        let kind = match event.kind.as_str() {
            "SignalWaitOpened" => "signal",
            "ConditionWaitOpened" => "condition",
            _ => continue,
        };
        let payload: &Value = &event.payload;
        if payload["cancellation_scope_id"].as_str().unwrap_or(ROOT) != scope_id {
            continue;
        }
        let key = format!("{kind}_wait_id");
        let id = payload[key.as_str()].as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?;
        let sequence = payload["sequence"].as_i64().filter(|sequence| *sequence >= 1).ok_or_else(invalid)?;
        if !ids.insert(id.to_owned()) {
            return Err(invalid());
        }
        let mut timers = events.iter().filter(|timer| timer.kind == "TimerScheduled" && timer.payload[key.as_str()] == id);
        let timer = timers.next();
        if timers.next().is_some() {
            return Err(invalid());
        }
        if let Some(timer) = timer
            && (timer.payload["timer_kind"] != format!("{kind}_timeout").as_str()
                || timer.payload["sequence"] != sequence
                || timer.sequence <= event.sequence
                || timer.payload["cancellation_scope_id"].as_str().unwrap_or(ROOT) != scope_id
                || !timer.payload["timer_id"].as_str().is_some_and(|id| !id.is_empty()))
        {
            return Err(invalid());
        }
        let timer_id = timer.map_or(Value::Null, |timer| timer.payload["timer_id"].clone());
        let field = |key: &str| payload.get(key).cloned().unwrap_or(Value::Null);
        let hash = descriptor_hash(
            &[json!(scope_id), json!(event.id), json!(kind), json!(sequence), json!(id), timer.map_or(Value::Null, |timer| json!(timer.id)),
                timer_id.clone(), field("timeout_seconds"), field("signal_name"), field("condition_wait_occurrence_id"),
                field("condition_key"), field("condition_definition_fingerprint")],
            Some(&parallel_path_json(payload)),
        );
        members.push(json!({"kind": kind, "sequence": sequence, "wait_id": id, "timer_id": timer_id, "descriptor_hash": hash}));
    }
    Ok(members)
}

/// A wait's cancellation by a scope: the engine's `SignalWaitCancelled` or
/// `ConditionWaitCancelled` with its scope block. A condition wait cancelled
/// by a failed `all()` group carries the group cause instead, and is an
/// outcome like any other.
fn wait_cancelled(event: &Event) -> bool {
    matches!(event.kind.as_str(), "SignalWaitCancelled" | "ConditionWaitCancelled") && event.payload.get("cancellation_scope").is_some()
}

/// `ScopedWaitCancellation::terminal`: the wait's first outcome in history.
fn wait_terminal<'a>(events: &'a [Event], member: &Value) -> Result<Option<&'a Event>> {
    let signal = member["kind"] == "signal";
    let key = if signal { "signal_wait_id" } else { "condition_wait_id" };
    let names = |event: &Event| event.payload[key] == member["wait_id"];
    let times = |event: &Event| !member["timer_id"].is_null() && event.payload["timer_id"] == member["timer_id"];
    let mut cancellations = events.iter().filter(|event| wait_cancelled(event) && names(event));
    let cancelled = cancellations.next();
    if cancellations.next().is_some()
        || cancelled.is_some() && events.iter().any(|event| {
            names(event) && matches!(event.kind.as_str(), "SignalReceived" | "SignalApplied" | "ConditionWaitSatisfied" | "ConditionWaitTimedOut")
                || times(event) && event.kind == "TimerFired"
        })
    {
        return Err(no("cancellation_scope_wait_history_invalid"));
    }
    let outcomes: &[&str] = if signal {
        &["SignalReceived", "SignalApplied", "SignalWaitCancelled"]
    } else {
        &["ConditionWaitSatisfied", "ConditionWaitTimedOut", "ConditionWaitCancelled"]
    };
    let sequence = member["sequence"].as_i64().unwrap_or_default();
    Ok(events.iter().find(|event| {
        names(event) && outcomes.contains(&event.kind.as_str())
            || times(event) && (event.kind == "TimerFired" || signal && event.kind == "TimerCancelled")
            || event.kind == "SelectionOperationCancelled"
                && event.payload["member_base_sequence"].as_i64().zip(event.payload["member_size"].as_i64())
                    .is_some_and(|(base, size)| sequence >= base && size > sequence - base)
    }))
}

/// `ScopedWaitCancellation::assertReceipt`: a wait cancellation recorded for
/// this preparation, with the opening's identity.
fn wait_receipt(events: &[Event], run: &RunFacts, reference: &Reference, terminal: &Event, member: &Value) -> Result<()> {
    let refused = || no("cancellation_scope_wait_fence_not_established");
    let snapshot = &terminal.payload["cancellation_scope"];
    let opening = if member["kind"] == "signal" { ("SignalWaitOpened", "signal_wait_id") } else { ("ConditionWaitOpened", "condition_wait_id") };
    let opened = events.iter().find(|event| event.kind == opening.0 && event.payload[opening.1] == member["wait_id"]).ok_or_else(refused)?;
    let cancelled_at = instant(&terminal.payload["cancelled_at"]);
    if snapshot["schema"] != WAIT_SCOPE_SCHEMA
        || snapshot["workflow_run_id"] != run.id.as_str()
        || snapshot["scope_id"] != reference.scope_id.as_str()
        || snapshot["request_id"] != reference.request_id.as_str()
        || snapshot["request_history_event_id"] != reference.request_event_id.as_str()
        || snapshot["preparation_history_event_id"] != reference.event_id.as_str()
        || snapshot["authority_deadline_at"] != reference.authority_deadline_at.as_str()
        || snapshot["cancellation"] != reference.context
        || terminal.payload["sequence"] != member["sequence"]
        || terminal.payload["timer_id"] != member["timer_id"]
        || terminal.sequence <= reference.history_sequence
        || ["signal_name", "condition_wait_occurrence_id", "condition_key", "condition_definition_fingerprint", "timeout_seconds"]
            .iter().any(|field| terminal.payload[*field] != opened.payload[*field])
        || parallel_path_json(&terminal.payload) != parallel_path_json(&opened.payload)
        || cancelled_at.is_none_or(|at| terminal.payload["cancelled_at"] != iso(at).as_str())
        || accepted(events, &reference.scope_id)?.is_none_or(|request| request.id != reference.request_event_id)
    {
        return Err(refused());
    }
    Ok(())
}

/// `ScopedWaitCancellation::assertReady` for one reference: every wait has
/// an outcome, and a scope cancellation is this preparation's.
fn waits_ready(events: &[Event], run: &RunFacts, reference: &Reference) -> Result<()> {
    for member in &reference.wait_members {
        let terminal = wait_terminal(events, member)?.ok_or_else(|| no("cancellation_scope_wait_fence_not_established"))?;
        if wait_cancelled(terminal) {
            wait_receipt(events, run, reference, terminal, member)?;
        }
    }
    Ok(())
}

/// `ScopedWaitCancellation::hasTimerWaitProof`: the timer is a frozen wait's
/// timeout and that wait has an outcome.
fn timer_wait_proof(events: &[Event], run: &RunFacts, reference: &Reference, timer_id: &str) -> Result<bool> {
    let Some(member) = reference.wait_members.iter().find(|member| member["timer_id"] == timer_id) else {
        return Ok(false);
    };
    let Some(terminal) = wait_terminal(events, member)? else {
        return Ok(false);
    };
    if wait_cancelled(terminal) {
        wait_receipt(events, run, reference, terminal, member)?;
    }
    Ok(true)
}

/// The receipt a wait's outcome gives.
fn wait_cancellation(member: &Value, terminal: &Event) -> Value {
    json!({"kind": member["kind"], "wait_id": member["wait_id"], "sequence": member["sequence"], "cancelled": wait_cancelled(terminal),
        "history_event_id": terminal.id})
}

/// `CancellationScopeDescendants::members`: each unshielded descendant's
/// request and own members, frozen with the preparation.
fn descendant_members(events: &[Event], scopes: &[Scope], run: &RunFacts, scope_id: &str, authority_deadline: DateTime<Utc>) -> Result<Vec<Value>> {
    let mut members = Vec::new();
    for scope in descendants(scopes, scope_id)? {
        let request = accepted(events, &scope.id)?;
        let context = context(events, scopes, &run.id, &scope.id)?;
        let parent = context_parent(events, scopes, run, &scope.parent)?;
        let (Some(request), Some(context), Some(parent)) = (request, context, parent) else {
            return Err(no("cancellation_scope_descendant_request_history_invalid"));
        };
        let propagation = propagation(events, run, scope, request, &context, &parent)?;
        let mut deadline = authority_deadline;
        for ancestor in ancestry(scopes, &scope.id)? {
            if let Some(ceiling) = accepted(events, &ancestor)?.and_then(|event| context_deadline(&event.payload["cancellation"])) {
                deadline = deadline.min(ceiling);
            }
        }
        members.push(json!({"scope_id": scope.id, "parent_scope_id": scope.parent, "scope_history_event_id": scope.event_id,
            "request_history_event_id": request.id, "request_id": context_request(&context),
            "propagation_history_event_id": propagation, "authority_deadline_at": iso(deadline), "cancellation": context,
            "activity_members": activity_members(events, &scope.id)?, "timer_members": timer_members(events, &scope.id)?,
            "wait_members": wait_members(events, &scope.id)?, "child_members": child_members(events, run, &scope.id)?}));
    }
    Ok(members)
}

/// `CancellationScopeDescendants::propagation`: the event that carried the
/// parent's request to the descendant. That is its own request when the
/// roots agree, else the conflict recorded when a competing root arrived.
fn propagation(events: &[Event], run: &RunFacts, scope: &Scope, request: &Event, accepted: &Value, parent: &Value) -> Result<String> {
    let invalid = || no("cancellation_scope_descendant_request_history_invalid");
    let parent_root = &parent["root_context"]["root_request_id"];
    if accepted["root_context"]["root_request_id"] == *parent_root {
        if request.payload["parent_scope_id"] != scope.parent.as_str() {
            return Err(invalid());
        }
        return Ok(request.id.clone());
    }
    events.iter()
        .find(|event| {
            let incoming = &event.payload["incoming_cancellation"];
            event.kind == CONFLICT_EVENT && event.payload["scope_id"] == scope.id.as_str()
                && event.payload["parent_scope_id"] == scope.parent.as_str()
                && incoming["root_context"]["root_request_id"] == *parent_root
                && event.payload["accepted_cancellation"] == *accepted
                && *incoming == for_descendant(parent, context_request(incoming).unwrap_or_default(), run, &scope.id)
        })
        .map(|event| event.id.clone())
        .ok_or_else(invalid)
}

/// A descendant's parent context; a root parent has none here, since a
/// descendant of a prepared scope always has a scoped parent.
fn context_parent(events: &[Event], scopes: &[Scope], run: &RunFacts, parent: &str) -> Result<Option<Value>> {
    context(events, scopes, &run.id, parent)
}

/// `CancellationScopeDelivery::prepared` and `recorded`: the scope's one
/// preparation or delivery marker.
fn marker<'a>(events: &'a [Event], scopes: &[Scope], scope_id: &str, kind: &str) -> Result<Option<&'a Event>> {
    assert_scope(scopes, scope_id)?;
    let mut matching = events.iter().filter(|event| event.kind == kind && event.payload["scope_id"] == scope_id);
    let first = matching.next();
    if matching.next().is_some() || first.is_some() && accepted(events, scope_id)?.is_none() {
        return Err(no("cancellation_scope_delivery_history_invalid"));
    }
    Ok(first)
}

fn prepared<'a>(events: &'a [Event], scopes: &[Scope], scope_id: &str) -> Result<Option<&'a Event>> {
    marker(events, scopes, scope_id, "CancellationScopeDeliveryPrepared")
}

fn recorded<'a>(events: &'a [Event], scopes: &[Scope], scope_id: &str) -> Result<Option<&'a Event>> {
    marker(events, scopes, scope_id, "CancellationScopeDelivered")
}

fn same_boundary(payload: &Value, boundary: &Boundary) -> bool {
    payload["sequence"] == boundary.sequence
        && payload["call_kind"] == boundary.kind.as_str()
        && payload["sequence_span"] == boundary.span
        && payload["operation_sequence"] == json!(boundary.operation_sequence)
        && payload["operation_sequence_span"] == boundary.operation_span
}

/// `replaysOriginalOperation`: the command at this sequence was recorded in
/// this scope before the preparation.
fn replays_original(events: &[Event], preparation: &Event, scope_id: &str, sequence: i64) -> bool {
    events.iter().any(|event| {
        event.sequence < preparation.sequence
            && OPERATION_EVENTS.contains(&event.kind.as_str())
            && event.payload["sequence"] == sequence
            && membership(event).as_deref() == Some(scope_id)
    })
}

/// `positionReserved`: an undelivered preparation owns its exact boundary.
fn position_reserved(events: &[Event], scopes: &[Scope], sequence: i64, scope_id: Option<&str>) -> Result<bool> {
    for event in events.iter().filter(|event| event.kind == "CancellationScopeDeliveryPrepared") {
        let scope = event.payload["scope_id"].as_str().filter(|scope| !scope.is_empty())
            .ok_or_else(|| no("cancellation_scope_preparation_history_invalid"))?;
        let preparation = prepared(events, scopes, scope)?.ok_or_else(|| no("cancellation_scope_preparation_history_invalid"))?;
        if preparation.payload["sequence"] == sequence
            && recorded(events, scopes, scope)?.is_none()
            && scope_id.is_none_or(|scope_id| !replays_original(events, preparation, scope_id, sequence))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `CancellationScopeDelivery::admissionRefusal`: a prepared scope, or an
/// unshielded scope under one, admits no new member; an undelivered
/// preparation reserves its boundary for every command. Cleanup proving the
/// prepared scope's delivery is admitted at an unreserved position.
/// `run` is needed only to prove a `cleanup`; callers without one skip the
/// run read.
pub(super) fn admission_refusal(events: &[Event], scopes: &[Scope], run: Option<&RunFacts>, scope_id: &str, sequence: i64, cleanup: Option<&Value>)
    -> Result<Option<&'static str>>
{
    if scope_id != ROOT {
        let mut address = scope_id.to_owned();
        while let Some(scope) = find(scopes, &address) {
            if let Some(preparation) = prepared(events, scopes, &address)? {
                if let (Some(proof), Some(run)) = (cleanup, run)
                    && proof["scope_id"] == address.as_str()
                    && scoped_cleanup(events, scopes, run, proof, sequence, scope_id).is_some()
                {
                    break;
                }
                return Ok((!replays_original(events, preparation, scope_id, sequence)).then_some("operation_scope_cancellation_prepared"));
            }
            if scope.shield {
                break;
            }
            address = scope.parent.clone();
        }
    }
    Ok(position_reserved(events, scopes, sequence, Some(scope_id))?.then_some("operation_cancellation_delivery_reserved"))
}

/// `PortableLocalActivityCleanup::scopedSnapshot`: the cleanup snapshot a
/// proof of a scope's recorded delivery grants an operation in
/// `operation_scope` at `sequence`, or None when the proof does not hold.
pub(super) fn scoped_cleanup(events: &[Event], scopes: &[Scope], run: &RunFacts, proof: &Value, sequence: i64, operation_scope: &str)
    -> Option<Value>
{
    let keys = ["scope_id", "request_id", "delivery_history_event_id"];
    if proof.as_object()?.len() != keys.len() || keys.iter().any(|key| !proof[*key].is_string()) || proof["scope_id"] == ROOT {
        return None;
    }
    let delivery = recorded(events, scopes, proof["scope_id"].as_str()?).ok()??;
    if delivery.id != proof["delivery_history_event_id"].as_str()? || delivery.payload["request_id"] != proof["request_id"] {
        return None;
    }
    let preparation = delivery.payload["preparation_history_event_id"].as_str()?;
    let reference = reference(events, scopes, run, operation_scope, Some(preparation)).ok()??;
    let context = &delivery.payload["cancellation"];
    if reference.context["root_context"] != context["root_context"] {
        return None;
    }
    let end = delivery.payload["sequence"].as_i64()?.checked_add(delivery.payload["sequence_span"].as_i64()?)?;
    if sequence < end {
        return None;
    }
    Some(json!({"scope_id": proof["scope_id"], "operation_scope_id": operation_scope, "request_id": context_request(context)?,
        "root_request_id": context["root_context"]["root_request_id"], "delivery_history_event_id": delivery.id,
        "preparation_history_event_id": reference.event_id, "cleanup_deadline_at": iso(context_deadline(context)?),
        "authority_deadline_at": reference.authority_deadline_at}))
}

/// `validateCancellationScopeMembership` over a batch starting at `start`.
pub(super) fn membership_refusal(events: &[Event], scopes: &[Scope], run: Option<&RunFacts>, commands: &[&Value], start: i64)
    -> Result<Option<&'static str>>
{
    for command in commands {
        if let Some(scope) = command["cancellation_scope_id"].as_str()
            && command["type"].as_str().is_some_and(|kind| MEMBER_COMMANDS.contains(&kind))
            && !recorded_before(scopes, scope, start)
        {
            return Ok(Some("operation_scope_not_recorded"));
        }
    }
    let steps = commands.iter().filter(|command| !command["type"].as_str().is_some_and(|kind| NO_STEP.contains(&kind)));
    for (sequence, command) in (start..).zip(steps) {
        let scope = command["cancellation_scope_id"].as_str().unwrap_or(ROOT);
        if let Some(refusal) = admission_refusal(events, scopes, run, scope, sequence, command.get("cancellation_cleanup"))? {
            return Ok(Some(refusal));
        }
    }
    Ok(None)
}

/// Whether a command carries a scope the admission guard reads.
pub(super) fn guard_reason(commands: &[Value]) -> Option<&'static str> {
    let mut reason = None;
    for command in commands {
        if command.get("cancellation_scope_id").is_some()
            && !command["type"].as_str().is_some_and(|kind| SCOPED_COMMANDS.contains(&kind))
        {
            reason = Some("invalid_cancellation_scope_command");
        }
    }
    reason
}

/// Server #1800: a request names a scope other than root, opened before
/// the batch. Scopes open through their own route, never inside a batch.
fn request_refusal(scopes: &[Scope], requests: &[&Value], start: i64) -> Option<&'static str> {
    requests.iter().find_map(|request| {
        let scope = request["scope_id"].as_str().unwrap_or_default();
        if scope == ROOT {
            Some("root_scope_requires_run_cancellation")
        } else if !recorded_before(scopes, scope, start) {
            Some("operation_scope_not_recorded")
        } else {
            None
        }
    })
}

/// A delivery boundary named by a worker.
#[derive(Clone, Debug)]
pub(super) struct Boundary {
    sequence: i64,
    kind: String,
    span: i64,
    operation_sequence: Option<i64>,
    operation_span: i64,
    /// A local member's control prepares without renewing its claim.
    renew_hosting: bool,
    /// Whether the worker reads the end of the cleanup time from the event.
    cleanup_ends: bool,
}

impl Boundary {
    /// The boundary of a run's own cancellation.
    pub(super) fn new(sequence: i64, kind: &str, span: i64, operation_sequence: Option<i64>, operation_span: i64) -> Self {
        Self { sequence, kind: kind.to_owned(), span, operation_sequence, operation_span, renew_hosting: true, cleanup_ends: false }
    }
}

/// `CooperativeCancellationDelivery::validateBoundarySyntax`.
fn boundary_syntax(boundary: &Boundary) -> Option<&'static str> {
    let shaped = matches!(
        boundary.kind.as_str(),
        "activity" | "local_activity" | "timer" | "condition" | "signal" | "child" | "service_operation" | "parallel" | "selection_handle"
    );
    (boundary.sequence < 1
        || boundary.span < 1
        || boundary.operation_span < 1
        || boundary.sequence > i64::MAX - boundary.span
        || boundary.span > SPAN_LIMIT
        || boundary.operation_span > SPAN_LIMIT
        || !shaped
        || (boundary.kind != "parallel" && boundary.span != 1)
        || ((boundary.kind == "selection_handle") != boundary.operation_sequence.is_some())
        || (boundary.kind != "selection_handle" && boundary.operation_span != 1))
        .then_some("invalid_cancellation_delivery")
}

fn local_activity(event: &Event) -> bool {
    event.payload["local_activity"] == true || event.payload["execution_mode"] == "local"
}

/// `WorkflowStepHistory::eventMatchesShape` for a call kind.
fn matches_shape(event: &Event, kind: &str) -> bool {
    let timer_kind = event.payload["timer_kind"].as_str();
    let timer = matches!(event.kind.as_str(), "TimerScheduled" | "TimerFired" | "TimerCancelled");
    match kind {
        "activity" | "local_activity" => {
            event.kind.starts_with("Activity")
                && STEP_EVENTS.contains(&event.kind.as_str())
                && local_activity(event) == (kind == "local_activity")
        }
        "timer" => timer && !matches!(timer_kind, Some("condition_timeout" | "signal_timeout")),
        "condition" => {
            matches!(event.kind.as_str(), "ConditionWaitOpened" | "ConditionWaitSatisfied" | "ConditionWaitTimedOut")
                || timer && timer_kind == Some("condition_timeout")
        }
        "signal" => matches!(event.kind.as_str(), "SignalWaitOpened" | "SignalApplied") || timer && timer_kind == Some("signal_timeout"),
        "child" => event.kind.starts_with("Child") && STEP_EVENTS.contains(&event.kind.as_str()),
        "service_operation" => event.kind.starts_with("ServiceCall"),
        _ => false,
    }
}

/// `validateCallBoundary`: the boundary is at most the next sequence, its
/// typed history matches the call, and it did not resolve before the
/// request. `known` is the last event the worker's claim has seen.
pub(super) fn call_boundary(events: &[Event], next: i64, request_sequence: i64, known: i64, boundary: &Boundary) -> Option<&'static str> {
    if boundary.sequence > next {
        return Some("cancellation_delivery_sequence_mismatch");
    }
    match boundary.kind.as_str() {
        "parallel" if boundary.sequence == next => return None,
        "parallel" => return parallel_eligibility(events, boundary.sequence, boundary.span, request_sequence, known),
        "selection_handle" => return selection_boundary(events, next, request_sequence, known, boundary),
        _ => {}
    }
    let typed: Vec<&Event> = events
        .iter()
        .filter(|event| STEP_EVENTS.contains(&event.kind.as_str()) && event.payload["sequence"] == boundary.sequence)
        .collect();
    if typed.iter().any(|event| !matches_shape(event, &boundary.kind)) || (boundary.sequence < next && typed.is_empty()) {
        return Some("cancellation_delivery_shape_mismatch");
    }
    resolved_before(events, boundary.sequence, request_sequence).then_some("cancellation_delivery_not_eligible")
}

/// Validates every step listed in `awaited` on a root `deliver-cancellation`
/// request (Server #2215): every step is already recorded as an awaitable
/// operation, a service operation is accepted only if awaited alone, and no
/// extra step outside the primary range resolved before the cancellation
/// request.
pub(super) fn awaited_boundary(
    events: &[Event],
    next: i64,
    request_sequence: i64,
    known: i64,
    range_start: i64,
    range_span: i64,
    awaited: &[i64],
) -> Option<&'static str> {
    let in_primary = |step: i64| step >= range_start && step - range_start < range_span;
    for &step in awaited {
        if step >= next {
            return Some("cancellation_delivery_sequence_mismatch");
        }
        let is_service = events.iter().any(|event| {
            event.payload["sequence"] == step
                && matches!(event.kind.as_str(), "ServiceOperationScheduled" | "ServiceCallStarted")
        });
        if is_service {
            if awaited.len() > 1 {
                return Some("cancellation_delivery_shape_mismatch");
            }
            continue;
        }
        let is_operation = events.iter().any(|event| {
            event.payload["sequence"] == step && OPERATION_EVENTS.contains(&event.kind.as_str())
        });
        if !is_operation {
            return Some("cancellation_delivery_shape_mismatch");
        }
    }
    let mut checked_groups: BTreeSet<(i64, i64)> = BTreeSet::new();
    for &step in awaited {
        if in_primary(step) {
            continue;
        }
        let containing_group = group_path(events, step).into_iter().find_map(|group| {
            let base = group["parallel_group_base_sequence"].as_i64()?;
            let size = group["parallel_group_size"].as_i64()?;
            (size > 1
                && (base..base + size)
                    .all(|seq| !in_primary(seq) && awaited.binary_search(&seq).is_ok()))
            .then_some((base, size))
        });
        if let Some((base, size)) = containing_group {
            if checked_groups.insert((base, size))
                && let Some(reason) = parallel_eligibility(events, base, size, request_sequence, known)
            {
                return Some(reason);
            }
        } else if resolved_before(events, step, request_sequence) {
            return Some("cancellation_delivery_not_eligible");
        }
    }
    None
}

/// `validateCallBoundary` for a selection handle (Server #1808): the handle
/// is awaited at the next sequence over an operation range already authored
/// below it. A range of one is eligible unless it resolved before the
/// request; a wider range is one group, checked as a parallel boundary.
fn selection_boundary(events: &[Event], next: i64, request_sequence: i64, known: i64, boundary: &Boundary) -> Option<&'static str> {
    let start = boundary.operation_sequence?;
    let span = boundary.operation_span;
    if boundary.sequence != next || start >= next || span > next - start {
        return Some("cancellation_delivery_sequence_mismatch");
    }
    // `callKindAt`: an operation is recorded at the range's start.
    let operation = events.iter().any(|event| {
        event.payload["sequence"] == start
            && matches!(event.kind.as_str(), "ActivityScheduled" | "ConditionWaitOpened" | "SignalWaitOpened" | "ChildWorkflowScheduled"
                | "ChildWorkflowAwaited" | "ServiceOperationScheduled" | "ServiceCallStarted" | "TimerScheduled")
    });
    if !operation {
        return Some("cancellation_delivery_sequence_mismatch");
    }
    if span > 1 {
        return parallel_eligibility(events, start, span, request_sequence, known);
    }
    resolved_before(events, start, request_sequence).then_some("cancellation_delivery_not_eligible")
}

/// `ParallelChildGroup::metadataPathForSequence`: the group path recorded
/// on the operation at `sequence`.
fn group_path(events: &[Event], sequence: i64) -> Vec<Value> {
    events.iter()
        .filter(|event| STEP_EVENTS.contains(&event.kind.as_str()) && event.payload["sequence"] == sequence)
        .find_map(|event| event.payload["parallel_group_path"].as_array().cloned())
        .unwrap_or_default()
}

/// `CooperativeCancellationDelivery::parallelEligibility` (Server #1808):
/// every member of the group at `sequence` with `span` members belongs to it at
/// its index, and the workflow still waited for the group when the cancellation
/// was requested (Server #2252). [`group_stands`] says when it does.
fn parallel_eligibility(events: &[Event], sequence: i64, span: i64, request_sequence: i64, known: i64) -> Option<&'static str> {
    let path = group_path(events, sequence);
    let Some(index) = path.iter().position(|group| {
        group["parallel_group_base_sequence"].as_i64() == Some(sequence) && group["parallel_group_size"].as_i64() == Some(span)
    }) else {
        return Some("cancellation_delivery_shape_mismatch");
    };
    let group = &path[index];
    for offset in 0..span {
        let member_path = group_path(events, sequence + offset);
        if member_path.get(index).is_none_or(|at| at["parallel_group_id"] != group["parallel_group_id"]
            || at["parallel_group_index"].as_i64() != Some(offset))
        {
            return Some("cancellation_delivery_shape_mismatch");
        }
    }
    let waits = match group_stands(events, sequence, span, index, request_sequence) {
        Stands::Open => true,
        // A race is decided by its first failure, an `any` isn't, and history
        // doesn't say which of them it is. The worker does: it names the group
        // although it knows of the failure. If it can't know yet, its next
        // claim shows it.
        Stands::OpenAfterFailure(first) => first <= known,
        Stands::Completed | Stands::Failed(_) => false,
    };
    (!waits).then_some("cancellation_delivery_not_eligible")
}

/// How a step or a group stood when the cancellation was requested. A failure
/// comes with the history sequence of the first one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stands {
    Open,
    /// A selection of which a member has failed and another one is open.
    OpenAfterFailure(i64),
    Completed,
    Failed(i64),
}

/// | Group | It is open while |
/// | --- | --- |
/// | `settle` | a member is open |
/// | `propagate`, `cancel_remaining`, no policy | a member is open and none has failed |
/// | selection | a member is open and none has completed |
///
/// All frames of a path have the same policy, so the members of nested groups
/// count like the group's own. A selection's member may be a whole group.
fn group_stands(events: &[Event], base: i64, size: i64, index: usize, request_sequence: i64) -> Stands {
    let group = group_path(events, base).into_iter().nth(index).unwrap_or(Value::Null);
    let selection = group["parallel_group_mode"] == "select";
    let mut members = Vec::new();
    let mut at = base;
    while at < base + size {
        let member = group_path(events, at).into_iter().nth(index).unwrap_or(Value::Null);
        let width = member["selection_member_size"].as_i64().filter(|width| selection && *width > 1).unwrap_or(1);
        members.push(if width > 1 {
            group_stands(events, at, width, index + 1, request_sequence)
        } else {
            step_stands(events, at, request_sequence)
        });
        at += width;
    }
    let open = members.contains(&Stands::Open);
    let failed = members.iter().filter_map(|member| match member { Stands::Failed(at) => Some(*at), _ => None }).min();
    let completed = members.contains(&Stands::Completed);
    match (open, failed) {
        _ if selection && completed => Stands::Completed,
        (true, Some(first)) if selection => Stands::OpenAfterFailure(first),
        (_, Some(first)) if group[super::step_outcomes::GROUP_POLICY] != "settle" => Stands::Failed(first),
        (true, _) => Stands::Open,
        (false, _) => Stands::Completed,
    }
}

fn step_stands(events: &[Event], sequence: i64, request_sequence: i64) -> Stands {
    let failure = events.iter().find(|event| {
        event.sequence < request_sequence
            && event.payload["sequence"] == sequence
            && matches!(event.kind.as_str(), "ActivityFailed" | "ActivityCancelled" | "ActivityTimedOut"
                | "ChildRunFailed" | "ChildRunCancelled" | "ChildRunTerminated")
    });
    match failure {
        Some(failure) => Stands::Failed(failure.sequence),
        None if resolved_before(events, sequence, request_sequence) => Stands::Completed,
        None => Stands::Open,
    }
}

/// Where the step at `sequence` stands now ([`last_opening`](super::previous_release::last_opening)).
pub(super) fn stands_at(events: &[Event], sequence: i64) -> i64 {
    let openings = events.iter().filter(|event| event.kind == "ConditionWaitOpened").map(|event| &*event.payload);
    super::previous_release::last_opening(openings, sequence)
}

/// `resolvedBeforeRequest`: the step's outcome, or a cancelled selection
/// operation covering it, was recorded before the request.
pub(super) fn resolved_before(events: &[Event], sequence: i64, request_sequence: i64) -> bool {
    let stands_at = stands_at(events, sequence);
    events.iter().any(|event| {
        event.sequence < request_sequence
            && super::step_outcomes::resolves_call(&event.kind)
            && (event.payload["sequence"] == stands_at
                || event.kind == "SelectionOperationCancelled"
                    && event.payload["member_base_sequence"].as_i64().zip(event.payload["member_size"].as_i64())
                        .is_some_and(|(base, size)| base >= 1 && base <= sequence && size > sequence - base))
    })
}

/// `matchesMembership`: an unscheduled boundary keeps its address; a
/// scheduled one must touch the scope's unshielded subtree.
fn matches_membership(events: &[Event], scopes: &[Scope], scope_id: &str, start: i64, span: i64) -> bool {
    let mut included: BTreeSet<&str> = BTreeSet::from([scope_id]);
    for scope in scopes {
        if !scope.shield && included.contains(scope.parent.as_str()) {
            included.insert(scope.id.as_str());
        }
    }
    let mut scheduled = false;
    let mut affected = false;
    for event in events.iter().filter(|event| OPERATION_EVENTS.contains(&event.kind.as_str())) {
        let Some(sequence) = event.payload["sequence"].as_i64() else {
            continue;
        };
        if sequence < start || sequence - start >= span {
            continue;
        }
        let Some(address) = membership(event) else {
            return false;
        };
        if address != ROOT {
            let Some(member) = find(scopes, &address) else {
                return false;
            };
            let opened = events.iter().find(|candidate| candidate.id == member.event_id);
            if member.sequence >= sequence || opened.is_none_or(|opened| opened.sequence >= event.sequence) {
                return false;
            }
        }
        scheduled = true;
        affected |= included.contains(address.as_str());
    }
    !scheduled || affected
}

/// `ScopedCancellationPreparation`: a preparation, read for its own scope or
/// one of its frozen descendants.
#[derive(Clone, Debug, PartialEq)]
struct Reference {
    event_id: String,
    history_sequence: i64,
    scope_id: String,
    request_id: String,
    request_event_id: String,
    context: Value,
    authority_deadline_at: String,
    activity_members: Vec<Value>,
    timer_members: Vec<Value>,
    wait_members: Vec<Value>,
    child_members: Vec<Value>,
}

fn reference(events: &[Event], scopes: &[Scope], run: &RunFacts, scope_id: &str, preparation_id: Option<&str>) -> Result<Option<Reference>> {
    let event = match preparation_id {
        None => match prepared(events, scopes, scope_id)? {
            Some(event) => event,
            None => return Ok(None),
        },
        Some(preparation_id) => {
            let invalid = || no("cancellation_scope_preparation_reference_invalid");
            let original = events
                .iter()
                .find(|event| event.id == preparation_id && event.kind == "CancellationScopeDeliveryPrepared")
                .ok_or_else(invalid)?;
            let prepared_scope = original.payload["scope_id"].as_str().filter(|scope| !scope.is_empty()).ok_or_else(invalid)?;
            let event = prepared(events, scopes, prepared_scope)?.ok_or_else(invalid)?;
            if event.id != preparation_id {
                return Err(invalid());
            }
            event
        }
    };
    let payload: &Value = &event.payload;
    let snapshot = if payload["scope_id"] == scope_id {
        payload.clone()
    } else {
        let mut matching = payload["descendant_members"].as_array().into_iter().flatten().filter(|member| member["scope_id"] == scope_id);
        match (matching.next(), matching.next()) {
            (Some(member), None) => member.clone(),
            _ => return Err(no("cancellation_scope_descendant_not_prepared")),
        }
    };
    let request = accepted(events, scope_id)?.ok_or_else(|| no("cancellation_scope_preparation_reference_invalid"))?;
    let context = snapshot["cancellation"].clone();
    if last_lineage(&context)["scope_id"] != scope_id
        || last_lineage(&context)["workflow_run_id"] != run.id.as_str()
        || context_request(&context) != snapshot["request_id"].as_str()
        || request.payload["request_id"] != snapshot["request_id"]
        || request.sequence >= event.sequence
    {
        return Err(no("cancellation_scope_preparation_reference_invalid"));
    }
    let list = |field: &str| snapshot[field].as_array().cloned().unwrap_or_default();
    Ok(Some(Reference {
        event_id: event.id.clone(),
        history_sequence: event.sequence,
        scope_id: scope_id.to_owned(),
        request_id: snapshot["request_id"].as_str().unwrap_or_default().to_owned(),
        request_event_id: request.id.clone(),
        context,
        authority_deadline_at: snapshot["authority_deadline_at"].as_str().unwrap_or_default().to_owned(),
        activity_members: list("activity_members"),
        timer_members: list("timer_members"),
        wait_members: list("wait_members"),
        child_members: list("child_members"),
    }))
}

/// `ScopedCancellationReconciliation::earlier`: strictly earlier
/// preparations that froze the same scope.
fn earlier(events: &[Event], scopes: &[Scope], run: &RunFacts, current: &Reference) -> Result<Vec<(String, Reference)>> {
    let mut candidates = Vec::new();
    for event in events.iter().filter(|event| event.kind == "CancellationScopeDeliveryPrepared" && event.sequence < current.history_sequence) {
        let scope = event.payload["scope_id"].as_str().ok_or_else(|| no("cancellation_scope_preparation_history_invalid"))?;
        let covers = scope == current.scope_id
            || event.payload["descendant_members"].as_array().into_iter().flatten().any(|member| member["scope_id"] == current.scope_id.as_str());
        if !covers {
            continue;
        }
        if prepared(events, scopes, scope)?.is_none_or(|prepared| prepared.id != event.id) {
            return Err(no("cancellation_scope_preparation_history_invalid"));
        }
        let original = reference(events, scopes, run, &current.scope_id, Some(&event.id))?
            .ok_or_else(|| no("cancellation_scope_descendant_delivery_membership_mismatch"))?;
        if original.request_event_id != current.request_event_id
            || original.context != current.context
            || original.activity_members != current.activity_members
            || original.timer_members != current.timer_members
            || original.wait_members != current.wait_members
            || original.child_members != current.child_members
        {
            return Err(no("cancellation_scope_descendant_delivery_membership_mismatch"));
        }
        candidates.push((scope.to_owned(), original));
    }
    Ok(candidates)
}

/// The earlier candidate whose scope was delivered (before `before`, when
/// given), with its delivery marker.
fn completed<'a>(events: &'a [Event], candidates: &[(String, Reference)], before: Option<i64>) -> Option<(Reference, &'a Event)> {
    for (scope, reference) in candidates {
        let delivery = events
            .iter()
            .find(|event| event.kind == "CancellationScopeDelivered" && event.payload["scope_id"] == scope.as_str());
        if let Some(delivery) = delivery.filter(|delivery| before.is_none_or(|before| delivery.sequence < before)) {
            return Some((reference.clone(), delivery));
        }
    }
    None
}

/// Whether every requested scope has its cancellation, by its own delivery or
/// by that of a scope around it.
fn all_delivered(events: &[Event]) -> bool {
    let delivered: BTreeSet<&str> = events.iter().filter(|event| event.kind == "CancellationScopeDelivered")
        .filter_map(|event| event.payload["scope_id"].as_str()).collect();
    let covered: BTreeSet<&str> = events.iter()
        .filter(|event| event.kind == "CancellationScopeDeliveryPrepared" && event.payload["scope_id"].as_str().is_some_and(|scope| delivered.contains(scope)))
        .flat_map(|event| event.payload["descendant_members"].as_array().into_iter().flatten())
        .filter_map(|member| member["scope_id"].as_str()).collect();
    events.iter().filter(|event| event.kind == "CancellationScopeRequested")
        .all(|event| event.payload["scope_id"].as_str().is_some_and(|scope| delivered.contains(scope) || covered.contains(scope)))
}

fn pending(events: &[Event], scopes: &[Scope], run: &RunFacts, current: &Reference, before: Option<i64>) -> Result<bool> {
    let candidates = earlier(events, scopes, run, current)?;
    Ok(!candidates.is_empty() && completed(events, &candidates, before).is_none())
}

/// `ScopedTimerCancellation::terminal`: the timer's fire or cancellation.
fn timer_terminal<'a>(events: &'a [Event], timer_id: &str, sequence: i64) -> Result<Option<&'a Event>> {
    let invalid = || no("cancellation_scope_timer_history_invalid");
    let mut scheduled = events.iter().filter(|event| event.kind == "TimerScheduled" && event.payload["timer_id"] == timer_id);
    let (Some(scheduled), None) = (scheduled.next(), scheduled.next()) else {
        return Err(invalid());
    };
    if scheduled.payload["sequence"] != sequence {
        return Err(invalid());
    }
    let mut terminals = events
        .iter()
        .filter(|event| matches!(event.kind.as_str(), "TimerCancelled" | "TimerFired") && event.payload["timer_id"] == timer_id);
    let terminal = terminals.next();
    if terminals.next().is_some() {
        return Err(invalid());
    }
    // A wait's zero timeout fires in its opening completion, and that
    // `TimerFired` records `fired_at` in place of `fire_at`.
    let inline = |terminal: &Event| {
        terminal.kind == "TimerFired" && terminal.payload.get("fire_at").is_none() && terminal.payload["fired_at"].is_string()
            && matches!(scheduled.payload["timer_kind"].as_str(), Some("signal_timeout" | "condition_timeout"))
    };
    if let Some(terminal) = terminal
        && (terminal.payload["sequence"] != sequence
            || terminal.sequence <= scheduled.sequence
            || terminal.payload["delay_seconds"] != scheduled.payload["delay_seconds"]
            || (terminal.payload["fire_at"] != scheduled.payload["fire_at"] && !inline(terminal)))
    {
        return Err(invalid());
    }
    Ok(terminal)
}

/// Server #2077: the run cancelled this activity or timer itself, because its
/// `cancel_remaining` group failed or its selection had another winner. That
/// is the member's own outcome, as a completion is, and not a scope's fence.
/// A run's and a scope's cancellation name their request instead.
fn settled_by_the_run(event: &Event) -> bool {
    matches!(event.kind.as_str(), "ActivityCancelled" | "TimerCancelled") && event.payload.get("cancellation_scope").is_none() && event.command_id.is_none()
}

/// `assertReceipt`: a scoped timer cancellation recorded for this reference.
fn timer_receipt(events: &[Event], run: &RunFacts, reference: &Reference, terminal: &Event) -> Result<()> {
    let snapshot = &terminal.payload["cancellation_scope"];
    if snapshot["schema"] != TIMER_SCOPE_SCHEMA
        || snapshot["workflow_run_id"] != run.id.as_str()
        || snapshot["scope_id"] != reference.scope_id.as_str()
        || snapshot["request_id"] != reference.request_id.as_str()
        || snapshot["request_history_event_id"] != reference.request_event_id.as_str()
        || snapshot["preparation_history_event_id"] != reference.event_id.as_str()
        || snapshot["authority_deadline_at"] != reference.authority_deadline_at.as_str()
        || snapshot["cancellation"] != reference.context
        || terminal.sequence <= reference.history_sequence
        || accepted(events, &reference.scope_id)?.is_none_or(|request| request.id != reference.request_event_id)
    {
        return Err(no("cancellation_scope_timer_fence_not_established"));
    }
    Ok(())
}

/// `ScopedActivityDeliveryPolicy`'s abandon rule (Server #1808): a remote
/// activity with its own finite schedule-to-close deadline, which no scope
/// fence ever reached. A group or selection cancellation is its outcome.
fn abandon_member(events: &[Event], scheduled: &Event, execution: &str) -> Result<()> {
    let local = scheduled.payload["local_activity"] == true || scheduled.payload["execution_mode"] == "local";
    let deadline = scheduled.payload["activity"]["schedule_to_close_deadline_at"].as_str().filter(|deadline| !deadline.is_empty());
    let fenced = events.iter().any(|event| event.kind == "ActivityCancelled" && event.payload["activity_execution_id"] == execution
        && event.payload.get("cancellation_scope").is_some());
    if local || deadline.is_none() || fenced {
        return Err(no("cancellation_scope_activity_abandon_not_supported"));
    }
    Ok(())
}

/// The activity receipt fields of a fenced activity.
fn fenced_activity(event: &Event, context: &Value) -> Value {
    let snapshot = &event.payload["cancellation_scope"];
    json!({"fenced": true, "abandoned": false, "history_event_id": event.id, "request_id": context_request(context),
        "root_request_id": context["root_context"]["root_request_id"], "scope_id": last_lineage(context)["scope_id"],
        "cleanup_deadline_at": last_lineage(context)["cleanup_deadline_at"],
        "cancellation_scope": {"schema": snapshot["schema"], "workflow_run_id": snapshot["workflow_run_id"],
            "scope_id": snapshot["scope_id"], "request_id": snapshot["request_id"],
            "request_history_event_id": snapshot["request_history_event_id"], "cancellation": snapshot["cancellation"],
            "authority_deadline_at": snapshot["authority_deadline_at"]},
        "waiting_for_stop": false})
}

/// `ScopedCancellationReconciliation::receipts`: a delivered reference's
/// receipts, rebuilt from history before its marker.
fn receipts(events: &[Event], reference: &Reference, delivery: &Event) -> Result<Receipts> {
    let prefix: Vec<Event> = events.iter().filter(|event| event.sequence < delivery.sequence).cloned().collect();
    let mut result = Receipts::default();
    for member in &reference.timer_members {
        let timer_id = member["timer_id"].as_str().unwrap_or_default();
        let terminal = timer_terminal(&prefix, timer_id, member["sequence"].as_i64().unwrap_or_default())?
            .ok_or_else(|| no("cancellation_scope_timer_fence_not_established"))?;
        let waited = reference.wait_members.iter().any(|wait| wait["timer_id"] == timer_id);
        let cancelled = terminal.kind == "TimerCancelled" && (waited || !settled_by_the_run(terminal));
        result.timers.push(json!({"fenced": cancelled, "history_event_id": if cancelled { json!(terminal.id) } else { Value::Null },
            "timer_id": timer_id, "sequence": member["sequence"]}));
    }
    for member in &reference.wait_members {
        let terminal = wait_terminal(&prefix, member)?.ok_or_else(|| no("cancellation_scope_wait_fence_not_established"))?;
        result.waits.push(wait_cancellation(member, terminal));
    }
    for member in &reference.activity_members {
        let execution = &member["activity_execution_id"];
        let scheduled = prefix.iter().find(|event| event.kind == "ActivityScheduled" && &event.payload["activity_execution_id"] == execution);
        let abandoned = scheduled.is_some_and(|scheduled| scheduled.payload["activity"]["cancellation_policy"] == "abandon");
        // An abandoned member is never fenced; a group's cancellation of a
        // member is its own outcome, not this delivery's receipt.
        let cancelled = prefix.iter().find(|event| !abandoned && event.kind == "ActivityCancelled" && !settled_by_the_run(event)
            && &event.payload["activity_execution_id"] == execution);
        let mut receipt = match cancelled {
            Some(cancelled) => fenced_activity(cancelled, &reference.context),
            None => json!({"fenced": false, "abandoned": abandoned, "waiting_for_stop": false, "history_event_id": null}),
        };
        receipt["sequence"] = member["sequence"].clone();
        receipt["activity_execution_id"] = execution.clone();
        result.activities.push(receipt);
    }
    for member in &reference.child_members {
        let receipt = child_receipt(&prefix, reference, member, "ChildCancellationRequested")?
            .ok_or_else(|| no("cancellation_scope_child_delivery_not_established"))?;
        let resolved = child_receipt(&prefix, reference, member, "ChildCancellationResolved")?;
        result.children.push(child_cancellation(member, receipt, resolved));
    }
    Ok(result)
}

#[derive(Default)]
struct Receipts {
    activities: Vec<Value>,
    timers: Vec<Value>,
    waits: Vec<Value>,
    children: Vec<Value>,
}

/// `ScopedChildCancellationDelivery::receipt`: the parent's one receipt of
/// a kind for a frozen child under this preparation.
fn child_receipt<'a>(events: &'a [Event], reference: &Reference, member: &Value, kind: &str) -> Result<Option<&'a Event>> {
    let mut matching = events.iter().filter(|event| {
        event.kind == kind && event.command_id.is_none() && event.payload["sequence"] == member["sequence"]
            && event.payload["cancellation_scope"]["schema"] == CHILD_SCOPE_SCHEMA
            && event.payload["cancellation_scope"]["preparation_history_event_id"] == reference.event_id.as_str()
    });
    let first = matching.next();
    if matching.next().is_some() || first.is_some_and(|event| event.payload["cancellation_scope"]["member"] != *member) {
        return Err(no("cancellation_scope_child_delivery_not_established"));
    }
    Ok(first)
}

/// The child receipt `PortableCancellationScopeDelivery` answers.
fn child_cancellation(member: &Value, receipt: &Event, resolved: Option<&Event>) -> Value {
    let policy = member["cancellation_policy"].as_str().unwrap_or_default();
    json!({"child_call_id": member["child_call_id"], "child_workflow_run_id": member["child_workflow_run_id"],
        "history_event_id": receipt.id, "resolution_history_event_id": resolved.map(|event| event.id.clone()),
        "request_id": receipt.payload["child_request_id"], "policy": policy,
        "ready": policy != "wait_cancellation_completed" || resolved.is_some()})
}

/// `ScopedChildCancellationDelivery::assertReady` for one reference: each
/// child has its receipt, and a waited or already closed one its
/// resolution after it. Once the wait is `over`, an open child holds nothing.
fn children_ready(events: &[Event], reference: &Reference, over: bool) -> Result<()> {
    for member in &reference.child_members {
        let receipt = child_receipt(events, reference, member, "ChildCancellationRequested")?
            .ok_or_else(|| no("cancellation_scope_child_delivery_not_established"))?;
        if member["cancellation_policy"] != "wait_cancellation_completed" && receipt.payload["request_outcome"] != "already_terminal" {
            continue;
        }
        let resolved = child_receipt(events, reference, member, "ChildCancellationResolved")?;
        if over && resolved.is_none() && receipt.payload["request_outcome"] != "already_terminal" {
            continue;
        }
        if resolved.is_none_or(|resolved| resolved.sequence <= receipt.sequence) {
            return Err(no("cancellation_scope_child_completion_not_established"));
        }
    }
    Ok(())
}

/// The fields a scoped child receipt and its resolution share
/// (`ScopedChildCancellationDelivery::base`).
fn child_base(run_id: &str, reference: &Reference, member: &Value) -> Value {
    let origin = &reference.context;
    json!({"sequence": member["sequence"], "policy": member["cancellation_policy"], "parent_request_id": context_request(origin),
        "root_request_id": origin["root_context"]["root_request_id"], "cleanup_deadline_at": last_lineage(origin)["cleanup_deadline_at"],
        "child_workflow_instance_id": member["child_workflow_instance_id"], "child_workflow_run_id": member["child_workflow_run_id"],
        "cancellation_scope": {"schema": CHILD_SCOPE_SCHEMA, "workflow_run_id": run_id, "scope_id": reference.scope_id,
            "request_id": reference.request_id, "preparation_history_event_id": reference.event_id,
            "authority_deadline_at": reference.authority_deadline_at, "cancellation": origin, "member": member}})
}

/// The `cancellation-context/v1` a scoped child receives as its parent's
/// request. The engine sends v2 with the scope origin; Native keeps v1 on
/// purpose, because a child's history may be replayed by an SDK that reads
/// only v1 (Server #1808). Its root is the scope's root, its lineage the scope lineage's
/// first entry for each run, and its deadline the end of the scope's cleanup
/// time (Server #2054).
fn child_parent_context(origin: &Value, deadline: DateTime<Utc>) -> Value {
    let root = &origin["root_context"];
    let mut lineage: Vec<Value> = Vec::new();
    for entry in origin["lineage"].as_array().into_iter().flatten() {
        if lineage.iter().all(|seen| seen["workflow_run_id"] != entry["workflow_run_id"]) {
            lineage.push(json!({"request_id": entry["request_id"], "workflow_instance_id": entry["workflow_instance_id"],
                "workflow_run_id": entry["workflow_run_id"]}));
        }
    }
    let parent_request = if lineage.len() > 1 { lineage[lineage.len() - 2]["request_id"].clone() } else { Value::Null };
    json!({"schema": "durable-workflow.cancellation-context/v1", "request_id": lineage.last().map_or(Value::Null, |last| last["request_id"].clone()),
        "root_request_id": root["root_request_id"], "root_workflow_instance_id": root["root_workflow_instance_id"],
        "root_workflow_run_id": root["root_workflow_run_id"], "parent_request_id": parent_request, "reason": root["reason"],
        "requester": root["requester"], "source": root["source"], "requested_at": root["requested_at"],
        "cleanup_deadline_at": iso(deadline), "lineage": lineage})
}

/// The refusal shapes of the open and delivery routes.
fn open_refusal(task_id: &str, reason: &str) -> Value {
    json!({"opened": false, "duplicate": false, "claim_released": false, "task_id": task_id, "created_task_ids": [], "reason": reason})
}

fn delivery_refusal(task_id: &str, reason: &str) -> Value {
    json!({"prepared": false, "delivered": false, "claim_released": false, "task_id": task_id, "created_task_ids": [], "reason": reason})
}

/// `WorkerProtocol::json`'s envelope.
pub(super) fn enveloped(mut response: Value) -> Value {
    response["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    response["server_capabilities"] = capabilities_slot();
    response
}

/// The reasons `PortableCancellationScopeDelivery` answers itself. Any other
/// engine exception escapes it in PHP; `root_scope_requires_run_cancellation`
/// is one (a published 500), which native answers as a refusal instead.
fn delivery_reason(reason: &str) -> bool {
    reason.starts_with("cancellation_scope_")
        || reason.starts_with("cancellation_delivery_")
        || matches!(
            reason,
            "invalid_cancellation_scope_delivery" | "invalid_cancellation_delivery" | "activity_cancellation_owned_by_another_request"
                | "root_scope_requires_run_cancellation"
        )
}

/// The reasons `PortableCancellationScopeOpening` answers itself.
fn open_reason(reason: &str) -> bool {
    matches!(
        reason,
        "cancellation_scope_workflow_claim_mismatch" | "cancellation_scope_run_not_active" | "cancellation_scope_parent_not_recorded"
            | "cancellation_scope_sequence_mismatch" | "cancellation_scope_history_invalid" | "cancellation_scope_replay_mismatch"
            | "cancellation_scope_command_sequence_reserved" | "cancellation_scope_parent_delivery_prepared"
    )
}

use super::validation::{self, Rule};

/// Published PHP's validation rules for opening a scope, in their order.
const OPEN_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("sequence", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("parent_scope_id", &[Rule::Sometimes, Rule::Required, Rule::String, Rule::Max(255)]),
    ("shield_parent", &[Rule::Sometimes, Rule::Required, Rule::Boolean]),
];

/// Published PHP's validation rules for preparing or delivering a scope.
const DELIVERY_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("scope_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("request_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("sequence", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("call_kind", &[Rule::Required,
        Rule::In(&["activity", "local_activity", "timer", "condition", "signal", "child", "parallel", "selection_handle"])]),
    ("sequence_span", &[Rule::Sometimes, Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("operation_sequence", &[Rule::Nullable, Rule::Integer, Rule::Min(1)]),
    ("operation_sequence_span", &[Rule::Sometimes, Rule::Required, Rule::Integer, Rule::Min(1)]),
];

/// The delivery response's preparation frame (`PortableCancellationScopeDelivery::frame`).
fn frame(response: &mut Value, run_id: &str, payload: &Value, preparation_id: &str) {
    response["prepared"] = json!(true);
    response["workflow_run_id"] = json!(run_id);
    response["preparation_history_event_id"] = json!(preparation_id);
    for field in ["scope_id", "request_id", "cancellation", "sequence", "call_kind", "sequence_span", "operation_sequence",
        "operation_sequence_span", "authority_deadline_at"]
    {
        response[field] = payload[field].clone();
    }
    for field in ["activity_members", "timer_members", "wait_members", "child_members", cleanup_time::ENDS] {
        if let Some(members) = payload.get(field) {
            response[field] = members.clone();
        }
    }
}

store_methods! {
    /// The run's history, as the scope engine reads it. The transaction
    /// keeps what it read, so a prepare or delivery that rereads history
    /// after each descendant or fence fetches only the rows written since,
    /// instead of every row again while it holds the transition lock.
    pub(super) async fn scope_events(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Arc<Vec<Event>>> {
        Self::write_local_activities(tx).await?;
        let mut events = match tx.scope_history.take() {
            Some(cache) if cache.run_id == run_id => cache.events,
            _ => Arc::new(Vec::new()),
        };
        let mut after = events.last().map_or(0, |event| event.sequence);
        loop {
            let end = after + SCOPE_PAGE;
            let rows = Self::query(SCOPE_EVENTS_SQL).bind(run_id).bind(after).bind(end).fetch_all(&mut **tx).await?;
            #[cfg(test)]
            history_cache::ROWS_READ.with(|read| read.set(read.get() + rows.len()));
            if !rows.is_empty() {
                let mut fetched = rows.iter().map(Self::scope_event).collect::<Result<Vec<_>>>()?;
                fetched.iter_mut().for_each(drop_user_data);
                Arc::make_mut(&mut events).extend(fetched);
            }
            after = end;
            // A short page is the last, unless an imported history lacks an event.
            if (rows.len() as i64) < SCOPE_PAGE {
                let written = tx.history_sequences.get(run_id).is_some_and(|last| *last <= end);
                let next = if written { None } else {
                    Self::query(NEXT_EVENT_SQL).bind(run_id).bind(end).fetch_optional(&mut **tx).await?
                };
                let Some(next) = next else {
                    tx.scope_history = Some(HistoryCache { run_id: run_id.to_owned(), events: events.clone() });
                    return Ok(events);
                };
                after = DB::number(&next, "sequence")? - 1;
            }
        }
    }

    /// The events in `SCOPE_MARKERS`. A long history isn't read for them.
    async fn scope_markers(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Vec<Event>> {
        if tx.scope_history.as_ref().is_some_and(|cache| cache.run_id == run_id) {
            // Only the rows written since are read.
            let events = Self::scope_events(tx, run_id).await?;
            return Ok(events.iter().filter(|event| SCOPE_MARKERS.contains(&event.kind.as_str())).cloned().collect());
        }
        Self::write_local_activities(tx).await?;
        Self::query(SCOPE_MARKERS_SQL).bind(run_id).fetch_all(&mut **tx).await?.iter().map(Self::scope_event).collect()
    }

    /// `membership_refusal` for a batch that starts at `start`. A recorded
    /// operation can only lift a refusal, for a command that repeats it. So the
    /// markers admit a batch, and only a refusal is checked against the history.
    async fn checked_membership(tx: &mut Transaction<'_, DB>, run_id: &str, commands: &[&Value], start: i64) -> Result<Option<&'static str>> {
        if commands.is_empty() {
            return Ok(None);
        }
        let markers = Self::scope_markers(tx, run_id).await?;
        let scopes = scopes(&markers, run_id)?;
        let facts = Self::cleanup_run_facts(tx, run_id, commands.iter().copied()).await?;
        if membership_refusal(&markers, &scopes, facts.as_ref(), commands, start)?.is_none() {
            return Ok(None);
        }
        membership_refusal(&Self::scope_events(tx, run_id).await?, &scopes, facts.as_ref(), commands, start)
    }

    pub(super) fn scope_event(row: &DB::Row) -> Result<Event> {
        Ok(Event {
            id: DB::string(row, "id")?,
            sequence: DB::number(row, "sequence")?,
            kind: DB::string(row, "event_type")?,
            payload: Arc::new(DB::document_row(row, "payload")?),
            command_id: DB::optional_string(row, "workflow_command_id")?,
            recorded_at: DB::optional_instant(row, "recorded_at")?,
        })
    }

    pub(super) async fn scope_run(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<(DB::Row, RunFacts)> {
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
        let facts = RunFacts {
            id: DB::string(&run, "id")?,
            instance: DB::string(&run, "workflow_instance_id")?,
            status: DB::string(&run, "status")?,
            request_id: DB::optional_string(&run, "cancellation_request_command_id")?,
            execution_deadline: DB::optional_instant(&run, "execution_deadline_at")?,
            run_deadline: DB::optional_instant(&run, "run_deadline_at")?,
        };
        Ok((run, facts))
    }

    /// The live claim, when it is still this worker's leased workflow task
    /// of the run (`matchesClaim`).
    async fn scope_claim(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64) -> Result<DB::Row> {
        let claim = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_optional(&mut **tx).await?;
        let run = Self::query("SELECT namespace FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
        let Some(claim) = claim else {
            return Err(no("cancellation_scope_workflow_claim_mismatch"));
        };
        if DB::string(&claim, "workflow_run_id")? != run_id
            || DB::string(&claim, "namespace")? != DB::string(&run, "namespace")?
            || DB::string(&claim, "task_type")? != "workflow"
            || DB::string(&claim, "status")? != "leased"
            || DB::optional_string(&claim, "lease_owner")?.as_deref().is_none_or(|lease| lease.is_empty() || lease != owner)
            || DB::number(&claim, "attempt_count")? != attempt
            || attempt < 1
            || DB::optional_instant(&claim, "lease_expires_at")?.is_none_or(|expires| now() >= expires)
        {
            return Err(no("cancellation_scope_workflow_claim_mismatch"));
        }
        Ok(claim)
    }

    /// The scope controller's checks before the engine, in PHP's order: the
    /// task and its run in this namespace, the claim's owner, attempt and
    /// issued capability, and a fresh worker registration.
    async fn scope_route_gate(&self, tx: &mut Transaction<'_, DB>, task_id: &str, owner: &str, attempt: i64, body: &Value)
        -> Result<std::result::Result<(DB::Row, DB::Row), (StatusCode, &'static str)>>
    {
        let not_found = Ok(Err((StatusCode::NOT_FOUND, "task_not_found")));
        let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
        else {
            return not_found;
        };
        let Some(run) = Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND namespace=$2")
            .bind(DB::string(&task, "workflow_run_id")?).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
        else {
            return not_found;
        };
        if Self::scalar("SELECT COUNT(*) FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(DB::string(&run, "workflow_instance_id")?).bind(self.namespace.as_ref()).fetch_one(&mut **tx).await? == 0
        {
            return not_found;
        }
        if DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner) {
            return Ok(Err((StatusCode::CONFLICT, "lease_owner_mismatch")));
        }
        if DB::number(&task, "attempt_count")? != attempt {
            return Ok(Err((StatusCode::CONFLICT, "workflow_task_attempt_mismatch")));
        }
        if !Self::claim_supports_cancellation(&task)? {
            return Ok(Err((StatusCode::CONFLICT, "active_claim_cancellation_not_supported")));
        }
        Self::verify_lease_credential(tx, &self.namespace, owner, body).await?;
        if let Some(reason) = self.lease_owner_refusal(tx, &self.namespace, owner).await? {
            return Ok(Err((StatusCode::CONFLICT, reason)));
        }
        Ok(Ok((task, run)))
    }

    /// POST …/cancellation-scopes/open.
    pub(crate) async fn open_cancellation_scope(&self, task_id: &str, body: Value) -> Result<(StatusCode, Value)> {
        let short = |status: StatusCode, reason: &str| Ok((status, enveloped(json!({"opened": false, "reason": reason}))));
        let body = validation::request_fields(body.clone());
        if let Err(RuntimeError::Protocol { status, response }) = validation::validate(&body, OPEN_RULES) {
            return Ok((status, enveloped(response)));
        }
        let owner = body["lease_owner"].as_str().unwrap_or_default().to_owned();
        let attempt = body["workflow_task_attempt"].as_i64().unwrap_or_default();
        let sequence = body["sequence"].as_i64().unwrap_or_default();
        let parent = body["parent_scope_id"].as_str().unwrap_or(ROOT).to_owned();
        let shield = body["shield_parent"].as_bool().unwrap_or(false);
        let mut tx = self.begin().await?;
        let run = match self.scope_route_gate(&mut tx, task_id, &owner, attempt, &body).await? {
            Ok((_, run)) => run,
            Err((status, reason)) => return short(status, reason),
        };
        let run_id = DB::string(&run, "id")?;
        match self.open_scope(&mut tx, task_id, &run_id, &owner, attempt, sequence, &parent, shield).await {
            Ok(mut response) => {
                tx.commit().await?;
                response["lease_owner"] = json!(owner);
                response["workflow_task_attempt"] = json!(attempt);
                response["history_refresh_page_token"] = json!("MA==");
                Ok((StatusCode::OK, enveloped(response)))
            }
            Err(RuntimeError::Refused { reason, .. }) if open_reason(reason) => {
                tx.rollback().await?;
                Ok((StatusCode::CONFLICT, enveloped(open_refusal(task_id, reason))))
            }
            Err(error) => Err(error),
        }
    }

    /// `PortableCancellationScopeOpening::open` and `CancellationScopeHistory::open`.
    #[allow(clippy::too_many_arguments)]
    async fn open_scope(&self, tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64,
        sequence: i64, parent: &str, shield: bool) -> Result<Value>
    {
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let events = Self::scope_markers(tx, run_id).await?;
        let duplicate = events.iter().any(|event| event.kind == "CancellationScopeOpened" && event.payload["sequence"] == sequence);
        let (run, facts) = Self::scope_run(tx, run_id).await?;
        if facts.terminal() {
            return Err(no("cancellation_scope_run_not_active"));
        }
        let scopes = scopes(&events, run_id)?;
        let opened = |event_id: &str, scope_id: &str, parent: &str, shield: bool, sequence: i64| json!({"opened": true,
            "duplicate": duplicate, "claim_released": false, "task_id": task_id, "workflow_run_id": run_id, "history_event_id": event_id,
            "scope_id": scope_id, "parent_scope_id": parent, "shield_parent": shield, "sequence": sequence, "created_task_ids": [],
            "reason": null});
        // A replay returns the recorded scope, even after a request.
        if let Some(scope) = scopes.iter().find(|scope| scope.sequence == sequence) {
            if scope.parent != parent || scope.shield != shield {
                return Err(no("cancellation_scope_replay_mismatch"));
            }
            return Ok(opened(&scope.event_id, &scope.id, &scope.parent, scope.shield, scope.sequence));
        }
        let requested = facts.request_id.is_some();
        if requested && run_context(&events, &facts).and_then(|context| instant(&context["cleanup_deadline_at"])).is_none_or(|deadline| now() >= deadline)
            || [facts.execution_deadline, facts.run_deadline].into_iter().flatten().any(|deadline| now() >= deadline)
        {
            return Err(no("cancellation_scope_run_not_active"));
        }
        if parent != ROOT && find(&scopes, parent).is_none() {
            return Err(no("cancellation_scope_parent_not_recorded"));
        }
        // Only the next position is free. Otherwise the step recorded there
        // decides which refusal it is.
        let next = Self::authored_sequence(tx, run_id).await? + 1;
        let events = if sequence == next { Arc::new(events) } else { Self::scope_events(tx, run_id).await? };
        if let Some(refusal) = admission_refusal(&events, &scopes, None, parent, sequence, None)? {
            return Err(no(if refusal == "operation_cancellation_delivery_reserved" {
                "cancellation_scope_command_sequence_reserved"
            } else {
                "cancellation_scope_parent_delivery_prepared"
            }));
        }
        // `assertCompatible`: no other workflow step owns the sequence.
        if events.iter().any(|event| {
            STEP_EVENTS.contains(&event.kind.as_str()) && event.kind != "CancellationScopeOpened" && event.payload["sequence"] == sequence
        }) {
            return Err(no("cancellation_scope_replay_mismatch"));
        }
        if sequence != next {
            return Err(no("cancellation_scope_sequence_mismatch"));
        }
        let scope_id = id();
        let payload = json!({"schema": SCOPE_SCHEMA, "workflow_run_id": run_id, "sequence": sequence, "scope_id": scope_id,
            "parent_scope_id": parent, "shield_parent": shield, "task": Self::task_snapshot(&claim)?});
        let event_id = Self::append_returning(tx, run_id, "CancellationScopeOpened", payload, Some(task_id), None).await?;
        Self::scope_progress(tx, run_id).await?;
        // The run's request reached every unshielded scope open at the time.
        // Until its delivery, this one takes it now, through a parent that
        // holds it. A scope that the cleanup opens is new work.
        let undelivered = DB::optional_number(&run, "cancellation_delivery_sequence")?.is_none();
        if requested && undelivered && !shield && (parent == ROOT || accepted(&events, parent)?.is_some()) {
            Box::pin(Self::request_scope(tx, run_id, &scope_id, Some(parent), None, self.workflow_task_lease_seconds)).await?;
        }
        Ok(opened(&event_id, &scope_id, parent, shield, sequence))
    }

    /// `WorkflowHistoryEvent::record` marks the run's progress.
    async fn scope_progress(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        Self::query("UPDATE workflow_runs SET last_progress_at=$1 WHERE id=$2")
            .bind(DB::bind_time(now())).bind(run_id).execute(&mut **tx).await?;
        Ok(())
    }

    /// POST …/cancellation-scopes/prepare.
    pub(crate) async fn prepare_cancellation_scope(&self, task_id: &str, body: Value) -> Result<(StatusCode, Value)> {
        self.scope_delivery(task_id, body, true).await
    }

    /// POST …/cancellation-scopes/deliver.
    pub(crate) async fn deliver_cancellation_scope(&self, task_id: &str, body: Value) -> Result<(StatusCode, Value)> {
        self.scope_delivery(task_id, body, false).await
    }

    async fn scope_delivery(&self, task_id: &str, body: Value, preparing: bool) -> Result<(StatusCode, Value)> {
        let refused = |status: StatusCode, reason: &str| Ok((status, enveloped(delivery_refusal(task_id, reason))));
        let body = validation::request_fields(body.clone());
        if let Err(RuntimeError::Protocol { status, response }) = validation::validate(&body, DELIVERY_RULES) {
            return Ok((status, enveloped(response)));
        }
        let owner = body["lease_owner"].as_str().unwrap_or_default().to_owned();
        let attempt = body["workflow_task_attempt"].as_i64().unwrap_or_default();
        let scope_id = body["scope_id"].as_str().unwrap_or_default().to_owned();
        let request_id = body["request_id"].as_str().unwrap_or_default().to_owned();
        let boundary = Boundary {
            sequence: body["sequence"].as_i64().unwrap_or_default(),
            kind: body["call_kind"].as_str().unwrap_or_default().to_owned(),
            span: body["sequence_span"].as_i64().unwrap_or(1),
            operation_sequence: body["operation_sequence"].as_i64(),
            operation_span: body["operation_sequence_span"].as_i64().unwrap_or(1),
            renew_hosting: true,
            cleanup_ends: cleanup_time::accepted_by(&body),
        };
        let mut tx = self.begin_with_history(TASK_RUN, task_id).await?;
        let run = match self.scope_route_gate(&mut tx, task_id, &owner, attempt, &body).await? {
            Ok((_, run)) => run,
            Err((status, reason)) => return refused(status, reason),
        };
        let run_id = DB::string(&run, "id")?;
        let mut response = match Self::scope_delivery_engine(&mut tx, task_id, &run_id, &owner, attempt, &scope_id, &request_id, &boundary, preparing).await {
            Ok(response) => {
                tx.commit().await?;
                response
            }
            Err(RuntimeError::Refused { reason, .. }) if delivery_reason(reason) => {
                tx.rollback().await?;
                delivery_refusal(task_id, reason)
            }
            Err(error) => return Err(error),
        };
        self.wake.notify_waiters();
        let prepared = response["prepared"] == true;
        if prepared {
            response["lease_owner"] = json!(owner);
            response["workflow_task_attempt"] = json!(attempt);
            response["history_refresh_page_token"] = json!("MA==");
        }
        let accepted = if preparing { prepared } else { response["delivered"] == true };
        let pending = !preparing && prepared && response["reason"] == "cancellation_scope_activity_stop_not_acknowledged";
        let status = if (accepted && response["reason"].is_null()) || pending {
            StatusCode::OK
        } else if response["reason"] == "task_not_found" {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::CONFLICT
        };
        Ok((status, enveloped(response)))
    }

    /// `PortableCancellationScopeDelivery::mutate`. A refusal before any
    /// effect is an error, which rolls back; once the preparation replayed,
    /// actor effects stay and a later refusal is answered with the receipts
    /// so far.
    #[allow(clippy::too_many_arguments)]
    async fn scope_delivery_engine(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64,
        scope_id: &str, request_id: &str, boundary: &Boundary, preparing: bool) -> Result<Value>
    {
        let mut response = json!({"prepared": false, "delivered": false, "claim_released": false, "task_id": task_id,
            "created_task_ids": [], "reason": null});
        Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        {
            let events = Self::scope_events(tx, run_id).await?;
            let scopes = scopes(&events, run_id)?;
            if !preparing && prepared(&events, &scopes, scope_id)?.is_none() {
                return Err(no("cancellation_scope_delivery_not_prepared"));
            }
        }
        let preparation = Self::write_boundary(tx, task_id, run_id, owner, attempt, scope_id, request_id, boundary, true).await?;
        frame(&mut response, run_id, &preparation.payload, &preparation.id);
        if preparing {
            response["delivered"] = json!(false);
            response["history_event_id"] = json!(preparation.id);
            response["reason"] = Value::Null;
        }
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        if boundary.cleanup_ends {
            // Also when a local activity's control recorded the preparation.
            response[cleanup_time::ENDS] = json!(cleanup_end_of(&events, &facts, &preparation.id).map(iso));
        }
        if preparing {
            return Ok(response);
        }
        // A delivery that has to wait does so no longer than this.
        Self::look_again(tx, run_id, wait_end(&events, &facts, &preparation)).await?;
        let scopes = scopes(&events, run_id)?;
        if let Err(error) = operation_addresses(&events, &scopes) {
            return Self::scope_partial(response, error);
        }
        let mut references = Vec::new();
        let mut built = || -> Result<()> {
            references.push(reference(&events, &scopes, &facts, scope_id, Some(&preparation.id))?
                .ok_or_else(|| no("cancellation_scope_preparation_reference_invalid"))?);
            for descendant in preparation.payload["descendant_members"].as_array().into_iter().flatten() {
                let descendant = descendant["scope_id"].as_str().unwrap_or_default();
                references.push(reference(&events, &scopes, &facts, descendant, Some(&preparation.id))?
                    .ok_or_else(|| no("cancellation_scope_descendant_not_prepared"))?);
            }
            Ok(())
        };
        if let Err(error) = built() {
            return Self::scope_partial(response, error);
        }
        // The whole subtree is checked before even the parent's first actor.
        for reference in &references {
            match pending(&events, &scopes, &facts, reference, None) {
                Ok(true) => {
                    response["reason"] = json!("cancellation_scope_descendant_delivery_pending");
                    return Ok(response);
                }
                Ok(false) => {}
                Err(error) => return Self::scope_partial(response, error),
            }
        }
        for field in ["activity_cancellations", "timer_cancellations", "wait_cancellations", "child_cancellations"] {
            response[field] = json!([]);
        }
        for reference in &references {
            let events = Self::scope_events(tx, run_id).await?;
            let earlier = match earlier(&events, &scopes, &facts, reference) {
                Ok(earlier) => earlier,
                Err(error) => return Self::scope_partial(response, error),
            };
            if let Some((original, delivery)) = completed(&events, &earlier, None) {
                match receipts(&events, &original, delivery) {
                    Ok(receipts) => {
                        Self::scope_extend(&mut response, "wait_cancellations", receipts.waits);
                        Self::scope_extend(&mut response, "timer_cancellations", receipts.timers);
                        Self::scope_extend(&mut response, "activity_cancellations", receipts.activities);
                        Self::scope_extend(&mut response, "child_cancellations", receipts.children);
                    }
                    Err(error) => return Self::scope_partial(response, error),
                }
                continue;
            }
            // `PortableCancellationScopeDelivery`: waits first, so each wait
            // and its timeout's fence commit together (Server #1808).
            for member in &reference.wait_members {
                let wait_id = member["wait_id"].as_str().unwrap_or_default();
                match Self::scoped_wait_fence(tx, task_id, run_id, owner, attempt, wait_id, reference).await {
                    Ok(mut receipt) => {
                        if let Some(fields) = receipt.as_object_mut() {
                            fields.remove("timer_cancellation");
                        }
                        Self::scope_extend(&mut response, "wait_cancellations", vec![receipt]);
                    }
                    Err(error) => return Self::scope_partial(response, error),
                }
            }
            for member in &reference.timer_members {
                let timer_id = member["timer_id"].as_str().unwrap_or_default();
                match Self::scoped_timer_fence(tx, task_id, run_id, owner, attempt, timer_id, reference).await {
                    Ok(receipt) => Self::scope_extend(&mut response, "timer_cancellations", vec![receipt]),
                    Err(error) => return Self::scope_partial(response, error),
                }
            }
            for member in &reference.activity_members {
                let execution = member["activity_execution_id"].as_str().unwrap_or_default();
                match Self::scoped_activity_fence(tx, task_id, run_id, owner, attempt, execution, reference).await {
                    Ok(mut receipt) => {
                        receipt["sequence"] = member["sequence"].clone();
                        receipt["activity_execution_id"] = member["activity_execution_id"].clone();
                        Self::scope_extend(&mut response, "activity_cancellations", vec![receipt]);
                    }
                    Err(error) => return Self::scope_partial(response, error),
                }
            }
            for member in &reference.child_members {
                match Box::pin(Self::scoped_child_delivery(tx, task_id, run_id, owner, attempt, reference, member)).await {
                    Ok(receipt) => Self::scope_extend(&mut response, "child_cancellations", vec![receipt]),
                    Err(error) => return Self::scope_partial(response, error),
                }
            }
        }
        Self::end_stop_waits(tx, run_id).await?;
        match Self::write_boundary(tx, task_id, run_id, owner, attempt, scope_id, request_id, boundary, false).await {
            Ok(delivery) => {
                frame(&mut response, run_id, &delivery.payload, &preparation.id);
                // The recorded event decides, also for a repeated request.
                response.as_object_mut().filter(|_| delivery.payload.get(cleanup_time::ENDS).is_none()).and_then(|response| response.remove(cleanup_time::ENDS));
                response["delivered"] = json!(true);
                response["history_event_id"] = json!(delivery.id);
                response["reason"] = Value::Null;
                Self::settle_scope_recovery(tx, run_id).await?;
                Ok(response)
            }
            Err(error) => Self::scope_partial(response, error),
        }
    }

    /// Gives a scope the run's cancellation where the workflow said that it
    /// waits, without a worker (Server #2300). `claim` is the one of the
    /// workflow's last task, and `task` the ready one that takes the delivery
    /// from history. It's leased to itself meanwhile, like a timer's task.
    pub(super) async fn deliver_to_waiting_scope(tx: &mut Transaction<'_, DB>, run_id: &str, task: &DB::Row, claim: &Value,
        scope_id: &str, boundary: Boundary) -> Result<()>
    {
        let boundary = &Boundary { cleanup_ends: true, ..boundary };
        let request = {
            let events = Self::scope_events(tx, run_id).await?;
            let scopes = scopes(&events, run_id)?;
            context(&events, &scopes, run_id, scope_id)?.as_ref().and_then(context_request).map(str::to_owned)
        };
        let Some(request) = request else { return Ok(()) };
        let task_id = &DB::string(task, "id")?;
        let payload = DB::optional_document_row(task, "payload")?.unwrap_or_else(|| json!({}));
        let mut leased = payload.clone();
        leased[super::claims::CLAIM_KEY] = claim.clone();
        let (attempt, at) = (DB::number(task, "attempt_count")? + 1, now());
        Self::query("UPDATE workflow_tasks SET status='leased',leased_at=$1,lease_owner=$2,lease_expires_at=$3,attempt_count=$4,payload=$5 WHERE id=$6")
            .bind(DB::bind_time(at)).bind(task_id).bind(DB::bind_time(at + chrono::Duration::seconds(tx.workflow_task_lease_seconds)))
            .bind(attempt).bind(DB::document(&leased)).bind(task_id).execute(&mut **tx).await?;
        for preparing in [true, false] {
            Box::pin(Self::scope_delivery_engine(tx, task_id, run_id, task_id, attempt, scope_id, &request, boundary, preparing)).await?;
        }
        Self::query("UPDATE workflow_tasks SET status='ready',leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,attempt_count=$1,payload=$2 WHERE id=$3")
            .bind(attempt - 1).bind(DB::document(&payload)).bind(task_id).execute(&mut **tx).await?;
        Ok(())
    }

    /// A run waits for a cancelled scope only until its cancellation has been
    /// delivered. With none left to deliver, the run has no such deadline.
    async fn settle_scope_recovery(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        if all_delivered(&Self::scope_markers(tx, run_id).await?) {
            Self::query("UPDATE workflow_runs SET cancellation_scope_recovery_until=NULL WHERE id=$1").bind(run_id).execute(&mut **tx).await?;
            tx.summary_changed(run_id);
        }
        Ok(())
    }

    fn scope_extend(response: &mut Value, field: &str, receipts: Vec<Value>) {
        if let Some(list) = response[field].as_array_mut() {
            list.extend(receipts);
        }
    }

    /// A refusal after effects: the response so far, with its reason.
    fn scope_partial(mut response: Value, error: RuntimeError) -> Result<Value> {
        match error {
            RuntimeError::Refused { reason, .. } if delivery_reason(reason) => {
                response["reason"] = json!(reason);
                Ok(response)
            }
            error => Err(error),
        }
    }

    /// `CancellationScopeDelivery::writeBoundary`: records a preparation or
    /// a delivery marker, or returns the recorded one for the same boundary.
    #[allow(clippy::too_many_arguments)]
    async fn write_boundary(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64, scope_id: &str,
        request_id: &str, boundary: &Boundary, preparing: bool) -> Result<Event>
    {
        if let Some(invalid) = boundary_syntax(boundary) {
            return Err(no(invalid));
        }
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let known = super::claims::known_history(&DB::document_row(&claim, "payload")?);
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let mut events = Self::scope_events(tx, run_id).await?;
        let mut scopes = scopes(&events, run_id)?;
        let context = context(&events, &scopes, run_id, scope_id)?.filter(|context| context_request(context) == Some(request_id))
            .ok_or_else(|| no("cancellation_scope_request_mismatch"))?;
        let mut deadline = authority(&facts, &events, &scopes, scope_id)?.usable()?;
        let existing = if preparing { prepared(&events, &scopes, scope_id)? } else { recorded(&events, &scopes, scope_id)? };
        if let Some(existing) = existing.cloned() {
            if !same_boundary(&existing.payload, boundary) {
                return Err(no("cancellation_scope_delivery_mismatch"));
            }
            if preparing && recorded(&events, &scopes, scope_id)?.is_none() {
                let request = accepted(&events, scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
                let next = Self::authored_sequence(tx, run_id).await? + 1;
                if let Some(invalid) = call_boundary(&events, next, request.sequence, known, boundary) {
                    return Err(no(invalid));
                }
            }
            if boundary.renew_hosting {
                let until = cleanup_end_of(&events, &facts, existing.payload["preparation_history_event_id"].as_str().unwrap_or(&existing.id));
                Self::renew_hosting(tx, run_id, task_id, until).await?;
            }
            return Ok(existing);
        }
        if preparing && position_reserved(&events, &scopes, boundary.sequence, None)? {
            return Err(no("cancellation_scope_command_sequence_reserved"));
        }
        let request = accepted(&events, scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
        if find(&scopes, scope_id).is_some_and(|scope| scope.shield) && !request.payload["parent_scope_id"].is_null() {
            return Err(no("cancellation_scope_parent_shielded"));
        }
        let next = Self::authored_sequence(tx, run_id).await? + 1;
        if let Some(invalid) = call_boundary(&events, next, request.sequence, known, boundary) {
            return Err(no(invalid));
        }
        let operation_start = boundary.operation_sequence.unwrap_or(boundary.sequence);
        let operation_span = if boundary.operation_sequence.is_none() { boundary.span } else { boundary.operation_span };
        if !recorded_before(&scopes, scope_id, operation_start) || !matches_membership(&events, &scopes, scope_id, operation_start, operation_span) {
            return Err(no("cancellation_scope_delivery_membership_mismatch"));
        }
        let preparation = if preparing { None } else { prepared(&events, &scopes, scope_id)?.cloned() };
        if !preparing {
            match &preparation {
                None => return Err(no("cancellation_scope_delivery_not_prepared")),
                Some(preparation) if !same_boundary(&preparation.payload, boundary) => return Err(no("cancellation_scope_delivery_mismatch")),
                _ => {}
            }
        }
        // The cleanup time starts now, with the preparation (Server #2054).
        let until = match &preparation {
            Some(preparation) => cleanup_end(&events, &facts, preparation),
            None => cleanup_time::end(&request.payload, now(), run_ends(&events, &facts)),
        };
        if preparing {
            // Requests and preparation commit together.
            let lease = tx.workflow_task_lease_seconds;
            Self::request_scope_descendants(tx, run_id, scope_id, lease).await?;
            Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
            events = Self::scope_events(tx, run_id).await?;
            scopes = self::scopes(&events, run_id)?;
            deadline = authority(&facts, &events, &scopes, scope_id)?.usable()?;
        }
        let mut payload = json!({"schema": if preparing { PREPARATION_SCHEMA } else { DELIVERY_SCHEMA }, "workflow_run_id": run_id,
            "scope_id": scope_id, "request_id": context_request(&context), "cancellation": context, "sequence": boundary.sequence,
            "call_kind": boundary.kind, "sequence_span": boundary.span, "operation_sequence": boundary.operation_sequence,
            "operation_sequence_span": boundary.operation_span,
            "authority_deadline_at": preparation.as_ref().map_or_else(|| json!(deadline), |preparation| preparation.payload["authority_deadline_at"].clone())});
        if preparing {
            let authority_deadline = instant(&json!(deadline)).ok_or_else(|| no("cancellation_scope_authority_expired"))?;
            payload["activity_members"] = json!(activity_members(&events, scope_id)?);
            payload["timer_members"] = json!(timer_members(&events, scope_id)?);
            payload["wait_members"] = json!(wait_members(&events, scope_id)?);
            payload["child_members"] = json!(child_members(&events, &facts, scope_id)?);
            payload["descendant_members"] = json!(descendant_members(&events, &scopes, &facts, scope_id, authority_deadline)?);
            if events.iter().any(|event| {
                matches!(event.kind.as_str(), "ActivityCancelled" | "TimerCancelled" | "SignalWaitCancelled" | "ConditionWaitCancelled")
                    && event.payload["cancellation_scope"]["scope_id"] == scope_id
            }) {
                return Err(no("cancellation_scope_preparation_after_effect"));
            }
        }
        if boundary.cleanup_ends || preparation.as_ref().is_some_and(|preparation| preparation.payload.get(cleanup_time::ENDS).is_some()) {
            payload[cleanup_time::ENDS] = json!(iso(until));
        }
        if let Some(preparation) = &preparation {
            Self::assert_scope_ready(tx, &events, &scopes, &facts, &context, preparation).await?;
            payload["preparation_history_event_id"] = json!(preparation.id);
        }
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let current = authority(&facts, &events, &scopes, scope_id)?.usable()?;
        if current != deadline {
            return Err(no("cancellation_scope_authority_changed"));
        }
        payload["task"] = Self::task_snapshot(&claim)?;
        let kind = if preparing { "CancellationScopeDeliveryPrepared" } else { "CancellationScopeDelivered" };
        let event_id = Self::append_returning(tx, run_id, kind, payload.clone(), Some(task_id), None).await?;
        Self::scope_progress(tx, run_id).await?;
        if boundary.renew_hosting {
            Self::renew_hosting(tx, run_id, task_id, Some(until)).await?;
        }
        if !preparing {
            let (run, _) = Self::scope_run(tx, run_id).await?;
            Self::release_held_activities(tx, &run).await?;
        }
        let sequence = Self::scope_events(tx, run_id).await?.iter().find(|event| event.id == event_id).map_or(0, |event| event.sequence);
        Ok(Event { id: event_id, sequence, kind: kind.to_owned(), payload: Arc::new(payload), command_id: None, recorded_at: Some(now()) })
    }

    /// `renewHosting`: looks at the run again when the scope's cleanup time
    /// ends, and renews the claim's cleanup lease.
    async fn renew_hosting(tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, until: Option<DateTime<Utc>>) -> Result<()> {
        let (run, _) = Self::scope_run(tx, run_id).await?;
        if let Some(until) = until {
            Self::look_again(tx, run_id, until).await?;
        }
        let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_one(&mut **tx).await?;
        let expires = Self::renewed_lease(&run, &task, tx.workflow_task_lease_seconds)?;
        Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2").bind(DB::bind_time(expires)).bind(task_id).execute(&mut **tx).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    /// The delivery barrier (`writeBoundary` while recording): every frozen
    /// member and descendant has its fence, and what it waits for has stopped
    /// or its wait is over (`end_stop_waits`, `wait_end`).
    async fn assert_scope_ready(tx: &mut Transaction<'_, DB>, events: &[Event], scopes: &[Scope], facts: &RunFacts, context: &Value,
        preparation: &Event) -> Result<()>
    {
        let over = now() >= wait_end(events, facts, preparation);
        for member in preparation.payload["activity_members"].as_array().into_iter().flatten() {
            Self::activity_ready(tx, events, facts, context, member["sequence"].as_i64().unwrap_or_default()).await?;
        }
        let own = reference(events, scopes, facts, preparation.payload["scope_id"].as_str().unwrap_or_default(), Some(&preparation.id))?
            .ok_or_else(|| no("cancellation_scope_preparation_reference_invalid"))?;
        waits_ready(events, facts, &own)?;
        Self::timers_ready(tx, events, facts, &own).await?;
        children_ready(events, &own, over)?;
        for member in preparation.payload["descendant_members"].as_array().into_iter().flatten() {
            let scope_id = member["scope_id"].as_str().unwrap_or_default();
            let descendant = reference(events, scopes, facts, scope_id, Some(&preparation.id))?
                .ok_or_else(|| no("cancellation_scope_descendant_delivery_not_prepared"))?;
            if member["request_id"] != descendant.request_id.as_str()
                || member["cancellation"] != descendant.context
                || member["authority_deadline_at"] != descendant.authority_deadline_at.as_str()
                || member["activity_members"].as_array() != Some(&descendant.activity_members)
                || member["timer_members"].as_array() != Some(&descendant.timer_members)
                || member["wait_members"].as_array() != Some(&descendant.wait_members)
                || member["child_members"].as_array() != Some(&descendant.child_members)
            {
                return Err(no("cancellation_scope_descendant_delivery_membership_mismatch"));
            }
            let candidates = earlier(events, scopes, facts, &descendant)?;
            if completed(events, &candidates, None).is_some() {
                continue;
            }
            if !candidates.is_empty() {
                return Err(no("cancellation_scope_descendant_delivery_pending"));
            }
            for activity in &descendant.activity_members {
                Self::activity_ready(tx, events, facts, &descendant.context, activity["sequence"].as_i64().unwrap_or_default()).await?;
            }
            waits_ready(events, facts, &descendant)?;
            Self::timers_ready(tx, events, facts, &descendant).await?;
            children_ready(events, &descendant, over)?;
        }
        Ok(())
    }

    /// `ScopedChildCancellationDelivery::request` for one frozen child: asks
    /// an open child to cancel unless its policy abandons it, records the
    /// parent's receipt once, and its resolution once the child has closed.
    #[allow(clippy::too_many_arguments)]
    async fn scoped_child_delivery(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64,
        reference: &Reference, member: &Value) -> Result<Value>
    {
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        let expired = |events: &[Event], scopes: &[Scope]| -> Result<bool> {
            Ok(!authority(&facts, events, scopes, &reference.scope_id)?.active)
        };
        if expired(&events, &scopes)? {
            return Err(no("cancellation_scope_authority_expired"));
        }
        let policy = member["cancellation_policy"].as_str().unwrap_or_default().to_owned();
        let child_run = member["child_workflow_run_id"].as_str().unwrap_or_default().to_owned();
        let child_instance = member["child_workflow_instance_id"].as_str().unwrap_or_default().to_owned();
        let child = Self::query("SELECT workflow_instance_id,namespace FROM workflow_runs WHERE id=$1")
            .bind(&child_run).fetch_optional(&mut **tx).await?;
        let parent_namespace = DB::string(&claim, "namespace")?;
        match &child {
            Some(child) if DB::string(child, "workflow_instance_id")? == child_instance && DB::string(child, "namespace")? == parent_namespace => {}
            _ => return Err(no("cancellation_scope_child_target_mismatch")),
        }
        let terminal_sql = super::step_outcomes::RUN_CLOSURE_SQL;
        // A child that continued as new after the preparation is still the
        // prepared member: its current run is asked to cancel, and ends it.
        let target_run = match Self::current_child_run(tx, &child_run, &child_instance).await? {
            Some(run) => DB::string(&run, "id")?,
            None => child_run.clone(),
        };
        let mut terminal = Self::query(terminal_sql).bind(&target_run).fetch_optional(&mut **tx).await?;
        let base = child_base(run_id, reference, member);
        let snapshot = Self::task_snapshot(&claim)?;
        let receipt = child_receipt(&events, reference, member, "ChildCancellationRequested")?.cloned();
        let receipt = match receipt {
            Some(receipt) => receipt.payload.as_ref().clone(),
            None => {
                let mut outcome = if policy == "abandon" { "abandoned" } else { "already_terminal" };
                let mut context = Value::Null;
                if policy != "abandon" && terminal.is_none() {
                    // A child that is asked only after the scope's time is over
                    // gets the same time for its own cleanup.
                    let at = now();
                    let deadline = cleanup_end_of(&events, &facts, &reference.event_id).filter(|end| at < *end).unwrap_or_else(|| {
                        let request = accepted(&events, &reference.scope_id).ok().flatten();
                        cleanup_time::end(request.map_or(&Value::Null, |request| &request.payload), at, run_ends(&events, &facts))
                    });
                    let parent = child_parent_context(&reference.context, deadline);
                    let caller = json!({"caller": {"type": "workflow", "label": "Workflow"},
                        "auth": {"status": "not_applicable", "method": "none"},
                        "workflow": {"parent_instance_id": facts.instance, "parent_run_id": run_id, "sequence": member["sequence"],
                            "child_call_id": member["child_call_id"], "cancellation_scope_id": reference.scope_id}});
                    let boundary = super::child_cancellation::ChildBoundary { child_instance: child_instance.clone(),
                        child_run: target_run.clone(), policy: policy.clone() };
                    Self::request_scoped_child_cancellation(tx, &boundary, &parent, &caller).await?;
                    context = Self::current_cancellation_context(tx, &target_run).await?.unwrap_or(Value::Null);
                    outcome = "accepted";
                    terminal = Self::query(terminal_sql).bind(&target_run).fetch_optional(&mut **tx).await?;
                }
                let events = Self::scope_events(tx, run_id).await?;
                if expired(&events, &scopes)? {
                    return Err(no("cancellation_scope_authority_expired"));
                }
                let mut payload = base.clone();
                payload["child_request_id"] = context["request_id"].clone();
                payload["child_root_request_id"] = context["root_request_id"].clone();
                payload["child_cleanup_deadline_at"] = context["cleanup_deadline_at"].clone();
                payload["child_cancellation"] = context;
                payload["request_outcome"] = json!(outcome);
                payload["rejection_reason"] = Value::Null;
                payload["task"] = snapshot.clone();
                Self::append_returning(tx, run_id, "ChildCancellationRequested", payload.clone(), Some(task_id), None).await?;
                payload
            }
        };
        let events = Self::scope_events(tx, run_id).await?;
        let requested = child_receipt(&events, reference, member, "ChildCancellationRequested")?
            .ok_or_else(|| no("cancellation_scope_child_delivery_not_established"))?.clone();
        let mut resolved = child_receipt(&events, reference, member, "ChildCancellationResolved")?.cloned();
        if policy != "abandon" && resolved.is_none()
            && let Some(terminal) = &terminal
        {
            if expired(&events, &scopes)? {
                return Err(no("cancellation_scope_authority_expired"));
            }
            let kind = DB::string(terminal, "event_type")?;
            let mut payload = base;
            payload["child_request_id"] = receipt["child_request_id"].clone();
            payload["child_root_request_id"] = receipt["child_root_request_id"].clone();
            payload["child_cleanup_deadline_at"] = receipt["child_cleanup_deadline_at"].clone();
            let (status, event_type) = super::step_outcomes::child_closure(&kind).ok_or_else(|| no("cancellation_scope_child_history_invalid"))?;
            payload["child_status"] = json!(status);
            payload["child_terminal_history_event_id"] = json!(DB::string(terminal, "id")?);
            payload["child_terminal_event_type"] = json!(event_type);
            payload["reason"] = DB::document_row(terminal, "payload")?["reason"].clone();
            payload["task"] = snapshot;
            Self::append_returning(tx, run_id, "ChildCancellationResolved", payload, Some(task_id), None).await?;
            let events = Self::scope_events(tx, run_id).await?;
            resolved = child_receipt(&events, reference, member, "ChildCancellationResolved")?.cloned();
        }
        tx.summary_changed(run_id);
        Ok(child_cancellation(member, &requested, resolved.as_ref()))
    }

    /// `ScopedActivityDeliveryPolicy::assertReady` for one sequence.
    async fn activity_ready(tx: &mut Transaction<'_, DB>, events: &[Event], facts: &RunFacts, context: &Value, sequence: i64) -> Result<()> {
        let invalid = || no("cancellation_scope_activity_history_invalid");
        for scheduled in events.iter().filter(|event| event.kind == "ActivityScheduled" && event.payload["sequence"] == sequence) {
            let execution = scheduled.payload["activity_execution_id"].as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?;
            let duplicates = events.iter().filter(|event| {
                event.kind == "ActivityScheduled" && (event.payload["activity_execution_id"] == execution || event.payload["sequence"] == sequence)
            }).count();
            if scheduled.payload["activity"]["id"] != execution || duplicates != 1 {
                return Err(invalid());
            }
            let policy = scheduled.payload["activity"].get("cancellation_policy").cloned().unwrap_or(json!("try_cancel"));
            let policy = policy.as_str().filter(|policy| matches!(*policy, "try_cancel" | "wait_cancellation_completed" | "abandon")).ok_or_else(invalid)?;
            if policy == "abandon" {
                // Server #1808: an abandoned member is ready without a fence.
                abandon_member(events, scheduled, execution)?;
                continue;
            }
            let cancelled = events.iter().find(|event| event.kind == "ActivityCancelled" && event.payload["activity_execution_id"] == execution);
            if cancelled.is_some_and(settled_by_the_run) || cancelled.is_none() && activity_resolved(events, facts, execution) {
                continue;
            }
            let Some(cancelled) = cancelled.filter(|cancelled| cancelled.payload["cancellation_scope"]["cancellation"] == *context) else {
                return Err(no("cancellation_scope_activity_fence_not_established"));
            };
            let row = Self::query("SELECT workflow_run_id,status,current_attempt_id FROM activity_executions WHERE id=$1")
                .bind(execution).fetch_optional(&mut **tx).await?;
            let established = match &row {
                Some(row) => DB::string(row, "workflow_run_id")? == facts.id
                    && DB::string(row, "status")? == "cancelled"
                    && DB::optional_string(row, "current_attempt_id")?.as_deref() == cancelled.payload["activity_attempt_id"].as_str(),
                None => false,
            };
            if !established {
                return Err(no("cancellation_scope_activity_fence_not_established"));
            }
            if policy == "wait_cancellation_completed" && !activity_resolved(events, facts, execution) {
                return Err(no("cancellation_scope_activity_stop_not_acknowledged"));
            }
        }
        Ok(())
    }

    /// `ScopedTimerCancellation::assertReady` for a reference's timers.
    async fn timers_ready(tx: &mut Transaction<'_, DB>, events: &[Event], facts: &RunFacts, reference: &Reference) -> Result<()> {
        for member in &reference.timer_members {
            let timer_id = member["timer_id"].as_str().unwrap_or_default();
            let sequence = member["sequence"].as_i64().unwrap_or_default();
            let terminal = timer_terminal(events, timer_id, sequence)?.ok_or_else(|| no("cancellation_scope_timer_fence_not_established"))?;
            if terminal.kind == "TimerFired" || settled_by_the_run(terminal) {
                continue;
            }
            // A wait's timeout cancelled with its wait's outcome (the
            // signal that resolved it, say) carries no scope block.
            if terminal.payload.get("cancellation_scope").is_some() || !timer_wait_proof(events, facts, reference, timer_id)? {
                timer_receipt(events, facts, reference, terminal)?;
            }
            let timer = Self::query("SELECT workflow_run_id,sequence,status FROM workflow_run_timers WHERE id=$1")
                .bind(timer_id).fetch_optional(&mut **tx).await?;
            let tasks = Self::timer_tasks(tx, &facts.id, timer_id).await?;
            let established = match (&timer, tasks.as_slice()) {
                (Some(timer), [task]) => DB::string(timer, "workflow_run_id")? == facts.id
                    && DB::number(timer, "sequence")? == sequence
                    && DB::string(timer, "status")? == "cancelled"
                    && DB::string(task, "status")? == "cancelled"
                    && DB::optional_instant(task, "lease_expires_at")?.is_none(),
                _ => false,
            };
            if !established {
                return Err(no("cancellation_scope_timer_fence_not_established"));
            }
        }
        Ok(())
    }

    /// The timer tasks of a run's timer.
    async fn timer_tasks(tx: &mut Transaction<'_, DB>, run_id: &str, timer_id: &str) -> Result<Vec<DB::Row>> {
        let mut tasks = Vec::new();
        for task in Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='timer'")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            if DB::document_row(&task, "payload")?["timer_id"] == timer_id {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }

    /// `ScopedTimerCancellation::fence`.
    #[allow(clippy::too_many_arguments)]
    async fn scoped_timer_fence(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64, timer_id: &str,
        reference: &Reference) -> Result<Value>
    {
        // Every entry point keeps a wait and its timeout's fence together.
        if let Some(wait) = reference.wait_members.iter().find(|member| member["timer_id"] == timer_id) {
            let wait_id = wait["wait_id"].as_str().unwrap_or_default();
            let receipt = Self::scoped_wait_fence(tx, task_id, run_id, owner, attempt, wait_id, reference).await?;
            return Ok(receipt["timer_cancellation"].clone());
        }
        let tasks = Self::timer_tasks(tx, run_id, timer_id).await?;
        let [timer_task] = tasks.as_slice() else {
            return Err(no("cancellation_scope_timer_task_mismatch"));
        };
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        let context = context(&events, &scopes, run_id, &reference.scope_id)?
            .filter(|context| context_request(context) == Some(reference.request_id.as_str()))
            .ok_or_else(|| no("cancellation_scope_request_mismatch"))?;
        let current = authority(&facts, &events, &scopes, &reference.scope_id)?;
        let preparation = self::reference(&events, &scopes, &facts, &reference.scope_id, Some(&reference.event_id))?
            .ok_or_else(|| no("cancellation_scope_delivery_not_prepared"))?;
        if pending(&events, &scopes, &facts, &preparation, None)? {
            return Err(no("cancellation_scope_descendant_delivery_pending"));
        }
        current.usable()?;
        let member = preparation.timer_members.iter().find(|member| member["timer_id"] == timer_id)
            .ok_or_else(|| no("cancellation_scope_timer_not_prepared"))?;
        let sequence = member["sequence"].as_i64().unwrap_or_default();
        let terminal = timer_terminal(&events, timer_id, sequence)?.cloned();
        let timer = Self::query("SELECT * FROM workflow_run_timers WHERE id=$1").bind(timer_id).fetch_optional(&mut **tx).await?;
        let timer = match timer {
            Some(timer) if DB::string(&timer, "workflow_run_id")? == run_id && DB::number(&timer, "sequence")? == sequence => timer,
            _ => return Err(no("cancellation_scope_timer_projection_mismatch")),
        };
        let receipt = |fenced: bool, event: Option<&str>| json!({"fenced": fenced, "history_event_id": event, "timer_id": timer_id, "sequence": sequence});
        let event_id = match &terminal {
            Some(terminal) if terminal.kind == "TimerFired" || settled_by_the_run(terminal) => return Ok(receipt(false, None)),
            Some(terminal) => {
                timer_receipt(&events, &facts, &preparation, terminal)?;
                terminal.id.clone()
            }
            None => {
                if DB::string(&timer, "status")? != "pending" || !matches!(DB::string(timer_task, "status")?.as_str(), "ready" | "leased") {
                    return Err(no("cancellation_scope_timer_terminal_history_not_recorded"));
                }
                let request = accepted(&events, &reference.scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
                let at = now();
                let mut payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
                payload["cancelled_at"] = json!(iso(at));
                payload["cancellation_scope"] = json!({"schema": TIMER_SCOPE_SCHEMA, "workflow_run_id": run_id,
                    "scope_id": reference.scope_id, "request_id": reference.request_id, "request_history_event_id": request.id,
                    "preparation_history_event_id": preparation.event_id, "cancellation": context,
                    "authority_deadline_at": preparation.authority_deadline_at});
                payload["task"] = Self::task_snapshot(&claim)?;
                let event_id = Self::append_returning(tx, run_id, "TimerCancelled", payload, Some(task_id), None).await?;
                Self::scope_progress(tx, run_id).await?;
                event_id
            }
        };
        Self::query("UPDATE workflow_run_timers SET status='cancelled',fired_at=NULL WHERE id=$1").bind(timer_id).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_tasks SET status='cancelled',lease_owner=NULL,lease_expires_at=NULL WHERE id=$1")
            .bind(DB::string(timer_task, "id")?).execute(&mut **tx).await?;
        tx.summary_changed(run_id);
        Ok(receipt(true, Some(&event_id)))
    }

    /// `ScopedWaitCancellation::fence` (Server #1808): an open wait is
    /// cancelled under the scope's request, and its pending timeout fenced in
    /// the same transaction. A wait that already has an outcome keeps it.
    /// The receipt carries the timeout's receipt as `timer_cancellation`.
    #[allow(clippy::too_many_arguments)]
    async fn scoped_wait_fence(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64, wait_id: &str,
        reference: &Reference) -> Result<Value>
    {
        let claim = Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        let scope_id = reference.scope_id.as_str();
        let context = context(&events, &scopes, run_id, scope_id)?
            .filter(|context| context_request(context) == Some(reference.request_id.as_str()))
            .ok_or_else(|| no("cancellation_scope_request_mismatch"))?;
        let preparation = self::reference(&events, &scopes, &facts, scope_id, Some(&reference.event_id))?
            .ok_or_else(|| no("cancellation_scope_wait_not_prepared"))?;
        let member = preparation.wait_members.iter().find(|member| member["wait_id"] == wait_id).cloned()
            .ok_or_else(|| no("cancellation_scope_wait_not_prepared"))?;
        if pending(&events, &scopes, &facts, &preparation, None)? {
            return Err(no("cancellation_scope_descendant_delivery_pending"));
        }
        authority(&facts, &events, &scopes, scope_id)?.usable()?;
        let sequence = member["sequence"].as_i64().unwrap_or_default();
        let timer_id = member["timer_id"].as_str().map(str::to_owned);
        // The timeout's row, its one task (none once a zero timeout fired
        // inline) and its outcome so far.
        let mut timer = None;
        if let Some(timer_id) = &timer_id {
            let row = Self::query("SELECT * FROM workflow_run_timers WHERE id=$1").bind(timer_id).fetch_optional(&mut **tx).await?;
            let row = match row {
                Some(row) if DB::string(&row, "workflow_run_id")? == run_id && DB::number(&row, "sequence")? == sequence => row,
                _ => return Err(no("cancellation_scope_timer_projection_mismatch")),
            };
            let terminal = timer_terminal(&events, timer_id, sequence)?.cloned();
            let task = match Self::timer_tasks(tx, run_id, timer_id).await?.as_slice() {
                [] if terminal.as_ref().is_some_and(|terminal| terminal.kind == "TimerFired") => None,
                [task] => Some((DB::string(task, "id")?, DB::string(task, "status")?)),
                _ => return Err(no("cancellation_scope_timer_task_mismatch")),
            };
            timer = Some((timer_id.clone(), row, task, terminal));
        }
        let request = accepted(&events, scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
        let terminal = match wait_terminal(&events, &member)?.cloned() {
            Some(terminal) => {
                if wait_cancelled(&terminal) {
                    wait_receipt(&events, &facts, &preparation, &terminal, &member)?;
                }
                terminal
            }
            None => {
                let signal = member["kind"] == "signal";
                let (opening, key, kind) = if signal {
                    ("SignalWaitOpened", "signal_wait_id", "SignalWaitCancelled")
                } else {
                    ("ConditionWaitOpened", "condition_wait_id", "ConditionWaitCancelled")
                };
                let opened = events.iter().find(|event| event.kind == opening && event.payload[key] == wait_id)
                    .ok_or_else(|| no("cancellation_scope_wait_history_invalid"))?;
                let mut payload = serde_json::Map::new();
                for field in ["signal_name", "signal_wait_id", "condition_wait_id", "condition_wait_occurrence_id", "condition_key",
                    "condition_definition_fingerprint", "sequence", "timeout_seconds"]
                {
                    if let Some(value) = opened.payload.get(field).filter(|value| !value.is_null()) {
                        payload.insert(field.to_owned(), value.clone());
                    }
                }
                if let Some(timer_id) = &timer_id {
                    payload.insert("timer_id".into(), json!(timer_id));
                }
                payload.insert("cancelled_at".into(), json!(iso(now())));
                payload.insert("cancellation_scope".into(), json!({"schema": WAIT_SCOPE_SCHEMA, "workflow_run_id": run_id,
                    "scope_id": scope_id, "request_id": reference.request_id, "request_history_event_id": request.id,
                    "preparation_history_event_id": preparation.event_id, "cancellation": context,
                    "authority_deadline_at": preparation.authority_deadline_at}));
                payload.extend(super::activity_metadata::payload_for_path(&opened.payload));
                let payload = Value::Object(payload);
                let event_id = Self::append_returning(tx, run_id, kind, payload.clone(), Some(task_id), None).await?;
                Self::scope_progress(tx, run_id).await?;
                Event { id: event_id, sequence: 0, kind: kind.to_owned(), payload: Arc::new(payload), command_id: None, recorded_at: Some(now()) }
            }
        };
        if member["kind"] == "signal" {
            // A signal that arrived before the wait doesn't end it. The wait is
            // over all the same, and the next one takes the signal.
            let at = now();
            Self::query("UPDATE workflow_run_waits SET status='cancelled',source_status='scope_cancelled',summary='Signal wait was cancelled by its cancellation scope.',resolved_at=$1,updated_at=$2 WHERE workflow_run_id=$3 AND wait_id=$4 AND kind='signal' AND status='open'")
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(run_id).bind(wait_id).execute(&mut **tx).await?;
        }
        let mut timer_cancellation = Value::Null;
        if let Some((timer_id, row, task, terminal)) = timer {
            let terminal = match terminal {
                Some(terminal) => terminal,
                None => {
                    if DB::string(&row, "status")? != "pending" || !task.as_ref().is_some_and(|(_, status)| matches!(status.as_str(), "ready" | "leased")) {
                        return Err(no("cancellation_scope_timer_terminal_history_not_recorded"));
                    }
                    let at = now();
                    let mut payload = Self::timer_cancellation_payload(tx, run_id, &row, at).await?;
                    payload["cancelled_at"] = json!(iso(at));
                    payload["cancellation_scope"] = json!({"schema": TIMER_SCOPE_SCHEMA, "workflow_run_id": run_id,
                        "scope_id": scope_id, "request_id": reference.request_id, "request_history_event_id": request.id,
                        "preparation_history_event_id": preparation.event_id, "cancellation": context,
                        "authority_deadline_at": preparation.authority_deadline_at});
                    payload["task"] = Self::task_snapshot(&claim)?;
                    let event_id = Self::append_returning(tx, run_id, "TimerCancelled", payload.clone(), Some(task_id), None).await?;
                    Self::scope_progress(tx, run_id).await?;
                    Event { id: event_id, sequence: 0, kind: "TimerCancelled".into(), payload: Arc::new(payload), command_id: None, recorded_at: Some(now()) }
                }
            };
            let cancelled = terminal.kind == "TimerCancelled";
            if cancelled {
                Self::query("UPDATE workflow_run_timers SET status='cancelled',fired_at=NULL WHERE id=$1").bind(&timer_id).execute(&mut **tx).await?;
                if let Some((task, _)) = &task {
                    Self::query("UPDATE workflow_tasks SET status='cancelled',lease_owner=NULL,lease_expires_at=NULL WHERE id=$1")
                        .bind(task).execute(&mut **tx).await?;
                }
            }
            timer_cancellation = json!({"fenced": cancelled, "history_event_id": if cancelled { json!(terminal.id) } else { Value::Null },
                "timer_id": timer_id, "sequence": sequence});
        }
        tx.summary_changed(run_id);
        let mut receipt = wait_cancellation(&member, &terminal);
        receipt["timer_cancellation"] = timer_cancellation;
        Ok(receipt)
    }

    /// `ScopedActivityCancellation::fence`.
    #[allow(clippy::too_many_arguments)]
    async fn scoped_activity_fence(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64,
        execution_id: &str, reference: &Reference) -> Result<Value>
    {
        let execution = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(execution_id).fetch_optional(&mut **tx).await?
            .filter(|execution| DB::string(execution, "workflow_run_id").is_ok_and(|run| run == run_id))
            .ok_or_else(|| no("cancellation_scope_activity_not_found"))?;
        let status = DB::string(&execution, "status")?;
        let current_attempt = DB::optional_string(&execution, "current_attempt_id")?;
        let attempt_row = match &current_attempt {
            Some(attempt_id) => Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_optional(&mut **tx).await?,
            None => None,
        };
        let attempt_changed = match (&current_attempt, &attempt_row) {
            (Some(_), None) => true,
            (_, Some(row)) => DB::string(row, "workflow_run_id")? != run_id || DB::string(row, "activity_execution_id")? != execution_id,
            (None, None) => status == "running",
        };
        if attempt_changed {
            return Err(no("cancellation_scope_activity_attempt_changed"));
        }
        Self::scope_claim(tx, task_id, run_id, owner, attempt).await?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        let scope_id = reference.scope_id.as_str();
        let context = context(&events, &scopes, run_id, scope_id)?
            .filter(|context| context_request(context) == Some(reference.request_id.as_str()))
            .ok_or_else(|| no("cancellation_scope_request_mismatch"))?;
        authority(&facts, &events, &scopes, scope_id)?.usable()?;
        let request = accepted(&events, scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
        if find(&scopes, scope_id).is_some_and(|scope| scope.shield) && !request.payload["parent_scope_id"].is_null() {
            return Err(no("cancellation_scope_parent_shielded"));
        }
        let options = DB::optional_document_row(&execution, "activity_options")?.unwrap_or(Value::Null);
        if options["cancellation_scope_id"].as_str().unwrap_or(ROOT) != scope_id
            || !recorded_before(&scopes, scope_id, DB::number(&execution, "sequence")?)
        {
            return Err(no("cancellation_scope_activity_membership_mismatch"));
        }
        let preparation = self::reference(&events, &scopes, &facts, scope_id, Some(&reference.event_id))?;
        if let Some(preparation) = &preparation
            && pending(&events, &scopes, &facts, preparation, None)?
        {
            return Err(no("cancellation_scope_descendant_delivery_pending"));
        }
        let scheduled = events.iter().find(|event| event.kind == "ActivityScheduled" && event.payload["activity_execution_id"] == execution_id);
        let policy = scheduled.and_then(|event| event.payload["activity"]["cancellation_policy"].as_str()).unwrap_or("try_cancel").to_owned();
        let unfenced = json!({"fenced": false, "abandoned": false, "waiting_for_stop": false, "history_event_id": null});
        if policy == "abandon" {
            // Server #1808: the activity keeps running to its own finite
            // schedule-to-close deadline. Nothing is fenced or written.
            abandon_member(&events, scheduled.ok_or_else(|| no("cancellation_scope_activity_history_invalid"))?, execution_id)?;
            return Ok(json!({"fenced": false, "abandoned": true, "waiting_for_stop": false, "history_event_id": null}));
        }
        if matches!(status.as_str(), "completed" | "failed") {
            if !activity_resolved(&events, &facts, execution_id) {
                return Err(no("cancellation_scope_activity_terminal_history_not_recorded"));
            }
            return Ok(unfenced);
        }
        if events.iter().any(|event| settled_by_the_run(event) && event.payload["activity_execution_id"] == execution_id) {
            return Ok(unfenced);
        }
        let preparation = preparation.ok_or_else(|| no("cancellation_scope_delivery_not_prepared"))?;
        let sequence = DB::number(&execution, "sequence")?;
        if !preparation.activity_members.iter().any(|member| member["activity_execution_id"] == execution_id && member["sequence"] == sequence) {
            return Err(no("cancellation_scope_activity_not_prepared"));
        }
        let metadata = json!({"schema": ACTIVITY_SCOPE_SCHEMA, "workflow_run_id": run_id, "scope_id": scope_id,
            "request_id": reference.request_id, "request_history_event_id": request.id, "cancellation": context,
            "authority_deadline_at": preparation.authority_deadline_at});
        let existing = events.iter().find(|event| event.kind == "ActivityCancelled" && event.payload["activity_execution_id"] == execution_id).cloned();
        let event = match existing {
            Some(existing) => {
                let original = existing.payload["cancellation_scope"]["request_id"].as_str()
                    .or_else(|| existing.payload.get("cancellation_scope").is_none().then_some(existing.command_id.as_deref()).flatten());
                if original != Some(reference.request_id.as_str()) {
                    return Err(no("activity_cancellation_owned_by_another_request"));
                }
                existing
            }
            None if matches!(status.as_str(), "pending" | "running") => {
                Self::record_scoped_activity_cancellation(tx, run_id, &execution, attempt_row.as_ref(), &reference.request_id, metadata, task_id).await?
            }
            None => return Err(no("cancellation_scope_activity_terminal_history_not_recorded")),
        };
        let mut receipt = fenced_activity(&event, &context);
        if policy == "wait_cancellation_completed" {
            Self::end_stop_waits(tx, run_id).await?;
            let events = Self::scope_events(tx, run_id).await?;
            receipt["waiting_for_stop"] = json!(!activity_resolved(&events, &facts, execution_id));
        }
        Ok(receipt)
    }

    /// `ActivityCancellation::record` with a scope snapshot: the execution,
    /// its live attempt and that attempt's task are cancelled, recorded on
    /// the activity task under the scope's request.
    #[allow(clippy::too_many_arguments)]
    async fn record_scoped_activity_cancellation(tx: &mut Transaction<'_, DB>, run_id: &str, execution: &DB::Row,
        attempt: Option<&DB::Row>, request_id: &str, metadata: Value, claim: &str) -> Result<Event>
    {
        let (payload, activity_task) = Self::cancel_activity_execution(
            tx, run_id, execution, attempt, now(), Some((request_id, metadata)), Some(claim),
        ).await?;
        let event_id = Self::append_returning(tx, run_id, "ActivityCancelled", payload.clone(), Some(&activity_task), Some(request_id)).await?;
        Self::scope_progress(tx, run_id).await?;
        tx.summary_changed(run_id);
        Ok(Event { id: event_id, sequence: 0, kind: "ActivityCancelled".into(), payload: Arc::new(payload), command_id: Some(request_id.to_owned()), recorded_at: Some(now()) })
    }

    /// The tasks of one activity that no worker has finished. An activity that
    /// waits for its next attempt has a new one.
    pub(super) async fn open_activity_tasks(tx: &mut Transaction<'_, DB>, run_id: &str, execution_id: &str) -> Result<Vec<String>> {
        let mut open = Vec::new();
        for task in Self::query("SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='activity' AND status IN ('ready','leased')")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            if DB::document_row(&task, "payload")?["activity_execution_id"] == execution_id {
                open.push(DB::string(&task, "id")?);
            }
        }
        Ok(open)
    }

    /// Cancel the execution and the current task. A pending retry's previous
    /// attempt already ended and keeps its recorded outcome.
    pub(super) async fn cancel_activity_execution(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        execution: &DB::Row,
        attempt: Option<&DB::Row>,
        at: DateTime<Utc>,
        scope: Option<(&str, Value)>,
        claim: Option<&str>,
    ) -> Result<(Value, String)> {
        let execution_id = DB::string(execution, "id")?;
        let running = DB::string(execution, "status")? == "running";
        // `retainWorkflowClaim`: a prepared local attempt's task is the
        // workflow claim hosting it, and it stays.
        let local = DB::optional_document_row(execution, "activity_options")?
            .is_some_and(|options| options["execution_mode"] == "local");
        let activity_task = if let (true, Some(claim)) = (local, claim) {
            claim.to_owned()
        } else if let (true, Some(attempt)) = (running, attempt) {
            DB::string(attempt, "workflow_task_id")?
        } else {
            let open = Self::open_activity_tasks(tx, run_id, &execution_id).await?;
            let [task] = open.as_slice() else {
                return Err(no(if scope.is_some() {
                    "cancellation_scope_activity_fence_not_recorded"
                } else {
                    "parallel_group_cancellation_task_not_found"
                }));
            };
            task.clone()
        };
        Self::query("UPDATE activity_executions SET status='cancelled',closed_at=COALESCE(closed_at,$1) WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&execution_id).execute(&mut **tx).await?;
        let mut attempt_snapshot = Value::Null;
        if let Some(attempt) = attempt {
            let attempt_id = DB::string(attempt, "id")?;
            if DB::string(attempt, "status")? == "running" {
                let waits = scope.is_some() && DB::optional_document_row(execution, "activity_options")?
                    .is_some_and(|options| options["cancellation_policy"] == "wait_cancellation_completed");
                Self::query("UPDATE activity_attempts SET status='cancelled',lease_expires_at=CASE WHEN $1=1 THEN COALESCE(lease_expires_at,$2) ELSE NULL END,closed_at=COALESCE(closed_at,$3) WHERE id=$4")
                    .bind(i64::from(waits)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&attempt_id).execute(&mut **tx).await?;
            }
            let attempt = Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(&attempt_id).fetch_one(&mut **tx).await?;
            attempt_snapshot = json!({"id": attempt_id, "activity_execution_id": execution_id, "task_id": DB::string(&attempt, "workflow_task_id")?,
                "attempt_number": DB::number(&attempt, "attempt_number")?, "status": DB::string(&attempt, "status")?,
                "lease_owner": DB::optional_string(&attempt, "lease_owner")?,
                "started_at": DB::optional_instant(&attempt, "started_at")?.map(iso), "closed_at": DB::optional_instant(&attempt, "closed_at")?.map(iso)});
        }
        if !local {
            Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE id=$1")
                .bind(&activity_task).execute(&mut **tx).await?;
        }
        let cancelled = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
        let mut payload = Self::activity_payload(&cancelled)?;
        if let Some((request_id, _)) = &scope {
            payload["workflow_command_id"] = json!(request_id);
        }
        payload["activity_attempt_id"] = attempt.map(|attempt| DB::string(attempt, "id")).transpose()?.map_or(Value::Null, Value::from);
        payload["attempt_number"] = json!(DB::number(&cancelled, "attempt_count")?);
        payload["cancelled_at"] = json!(DB::optional_instant(&cancelled, "closed_at")?.map_or_else(|| iso(at), iso));
        payload["activity_attempt"] = attempt_snapshot;
        if let Some((_, metadata)) = scope {
            payload["cancellation_scope"] = metadata;
        }
        if local {
            payload["workflow_task_id"] = json!(activity_task);
        }
        let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&activity_task).fetch_one(&mut **tx).await?;
        payload["task"] = Self::task_snapshot(&task)?;
        Ok((payload, activity_task))
    }

    /// `CancellationScopeDescendants::request`: records a request for every
    /// unshielded descendant not yet requested, with its parent's context.
    pub(super) async fn request_scope_descendants(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str, lease_seconds: i64)
        -> Result<()>
    {
        let events = Self::scope_markers(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        for scope in descendants(&scopes, scope_id)? {
            Box::pin(Self::request_scope(tx, run_id, &scope.id, Some(&scope.parent), None, lease_seconds)).await?;
        }
        Ok(())
    }

    /// Server #1800: `request_scope_cancellation` at `sequence`. A scope's
    /// first request is a direct one from the workflow; a scope that
    /// already holds a request keeps it. The step event always records
    /// which, so replay finds one event at the command's sequence.
    pub(super) async fn request_scope_cancellation(&self, tx: &mut Transaction<'_, DB>, run_id: &str, task: &DB::Row, command: &Value,
        sequence: i64) -> Result<()>
    {
        let request = request_command(command)?;
        let task_id = DB::string(task, "id")?;
        let accepted = Box::pin(Self::request_scope(tx, run_id, &request.scope_id, None, Some(&request), self.workflow_task_lease_seconds)).await?;
        let payload = json!({"schema": REQUEST_STEP_SCHEMA, "workflow_run_id": run_id, "sequence": sequence, "scope_id": request.scope_id,
            "request_outcome": if accepted.created { "accepted" } else { "existing" }, "request_id": accepted.request_id,
            "request_history_event_id": accepted.event_id, "reason": request.reason,
            "cleanup_timeout_seconds": request.cleanup_timeout_seconds});
        Self::append(tx, run_id, REQUEST_STEP_EVENT, payload, Some(&task_id), None).await?;
        tx.summary_changed(run_id);
        Ok(())
    }

    /// Server #1800: after a completion that requested a scope's
    /// cancellation and left the run open, a workflow task to deliver it,
    /// unless one is already ready or leased (`CancellationScopeRequests`
    /// leaves one when the run has none open). A repeated request has nothing
    /// to deliver, but the workflow goes on after it: a worker that has to
    /// record the request before its next step, a scope for example, ends
    /// its task here and needs another one (Server #2100).
    pub(super) async fn scope_request_resume(tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, queue: &str)
        -> Result<Option<String>>
    {
        let mut requested = None;
        for row in Self::query(super::follow_up_census::SCOPE_REQUESTS_SQL)
            .bind(run_id).bind(task_id).fetch_all(&mut **tx).await?
        {
            requested = Some(DB::document_row(&row, "payload")?);
        }
        let Some(requested) = requested else {
            return Ok(None);
        };
        if Self::turn_open(tx, run_id).await? {
            return Ok(None);
        }
        let task = Self::create_task(tx, run_id, queue, "workflow", json!({"resume_source_kind": "cancellation_scope_request",
            "resume_source_id": requested["request_history_event_id"], "workflow_command_id": requested["request_id"],
            "scope_id": requested["scope_id"]})).await?;
        tx.summary_changed(run_id);
        Ok(Some(task))
    }

    /// A stop receipt recorded while the delivering claim was still leased,
    /// when that claim then ends without delivering: the claim may have asked
    /// before the receipt arrived, so the delivery it held is woken as a
    /// late receipt wakes it (`resume_scope_activity_wait`). Only receipts
    /// recorded since `leased_at`. Returns whether it woke.
    pub(super) async fn resume_scope_activity_wait_after_claim(tx: &mut Transaction<'_, DB>, run_id: &str,
        leased_at: Option<DateTime<Utc>>) -> Result<bool>
    {
        let Some(leased_at) = leased_at else {
            return Ok(false);
        };
        let receipts = Self::query(super::follow_up_census::STOP_RECEIPTS_SQL)
            .bind(run_id).fetch_all(&mut **tx).await?;
        if receipts.is_empty() {
            return Ok(false);
        }
        let (run, facts) = Self::scope_run(tx, run_id).await?;
        for receipt in receipts {
            let payload = DB::document_row(&receipt, "payload")?;
            let (Some(request_id), Some(execution)) = (payload["request_id"].as_str(), payload["activity_execution_id"].as_str()) else {
                continue;
            };
            if facts.request_id.as_deref() == Some(request_id) || instant(&payload["acknowledged_at"]).is_none_or(|at| at < leased_at) {
                continue;
            }
            if Self::resume_scope_activity_wait(tx, &run, &facts, request_id, execution, &DB::string(&receipt, "id")?).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Server #1946: a scoped stop receipt wakes the delivery it held, as a
    /// run request's held delivery wakes (`resume_activity_cancellation_wait`,
    /// Server #958). A `wait_cancellation_completed` member holds its scope's
    /// delivery (`cancellation_scope_activity_stop_not_acknowledged`). When
    /// the delivering claim has ended, the receipt leaves one workflow task,
    /// so the worker delivers again. Only while the run waits with no
    /// workflow task open, for the undelivered preparation that froze this
    /// execution under this request, and once the delivery barrier passes.
    /// Returns whether it woke.
    pub(super) async fn resume_scope_activity_wait(tx: &mut Transaction<'_, DB>, run: &DB::Row, facts: &RunFacts, request_id: &str,
        execution: &str, receipt_event: &str) -> Result<bool>
    {
        if facts.status != "waiting" || Self::turn_open(tx, &facts.id).await? {
            return Ok(false);
        }
        let events = Self::scope_events(tx, &facts.id).await?;
        let froze = |members: &Value| members.as_array().into_iter().flatten().any(|member| member["activity_execution_id"] == execution);
        let Some(preparation) = events.iter().find(|event| {
            let payload: &Value = &event.payload;
            event.kind == "CancellationScopeDeliveryPrepared"
                && (payload["request_id"] == request_id && froze(&payload["activity_members"])
                    || payload["descendant_members"].as_array().into_iter().flatten()
                        .any(|member| member["request_id"] == request_id && froze(&member["activity_members"])))
        }) else {
            return Ok(false);
        };
        let scope_id = preparation.payload["scope_id"].as_str().unwrap_or_default().to_owned();
        let held = (|| -> Result<Option<Value>> {
            let scopes = scopes(&events, &facts.id)?;
            if recorded(&events, &scopes, &scope_id)?.is_some() {
                return Ok(None);
            }
            Ok(context(&events, &scopes, &facts.id, &scope_id)?
                .filter(|context| context_request(context) == preparation.payload["request_id"].as_str()))
        })();
        let context = match held {
            Ok(Some(context)) => context,
            Ok(None) | Err(RuntimeError::Refused { .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        let scopes = scopes(&events, &facts.id)?;
        match Self::assert_scope_ready(tx, &events, &scopes, facts, &context, preparation).await {
            Ok(()) => {}
            Err(RuntimeError::Refused { .. }) => return Ok(false),
            Err(error) => return Err(error),
        }
        Self::create_task_dispatched(tx, &facts.id, &DB::string(run, "queue")?, "workflow", json!({
            "resume_source_kind": "activity_cancellation_acknowledged", "resume_source_id": receipt_event,
            "workflow_command_id": preparation.payload["request_id"], "scope_id": scope_id}), false).await?;
        Ok(true)
    }

    /// Server #1991, #2054: a scope's delivery waits for its steps to stop
    /// only until `wait_end`. While the run waits with no
    /// workflow task open, one workflow task is left for the first such
    /// preparation (`resume_source_kind: cancellation_scope_cleanup_ended`,
    /// `resume_source_id`: the preparation), and the worker delivers. Each
    /// preparation gets at most one such task. Returns whether it woke, and
    /// the earliest end of a held preparation's cleanup time that is still
    /// ahead.
    pub(super) async fn resume_overdue_scope_delivery(tx: &mut Transaction<'_, DB>, run_id: &str)
        -> Result<(bool, Option<DateTime<Utc>>)>
    {
        let (run, facts) = Self::scope_run(tx, run_id).await?;
        if facts.status != "waiting" || Self::turn_open(tx, run_id).await? {
            return Ok((false, None));
        }
        let events = Self::scope_markers(tx, run_id).await?;
        let Ok(scopes) = scopes(&events, run_id) else {
            return Ok((false, None));
        };
        let at = now();
        let mut woken = None;
        let mut later: Option<DateTime<Utc>> = None;
        for preparation in events.iter().filter(|event| event.kind == "CancellationScopeDeliveryPrepared") {
            let deadline = wait_end(&events, &facts, preparation);
            let scope_id = preparation.payload["scope_id"].as_str().unwrap_or_default();
            let held = (|| -> Result<bool> {
                Ok(recorded(&events, &scopes, scope_id)?.is_none()
                    && context(&events, &scopes, run_id, scope_id)?
                        .is_some_and(|context| context_request(&context) == preparation.payload["request_id"].as_str()))
            })();
            let held = match held {
                Ok(held) => held,
                Err(RuntimeError::Refused { .. }) => false,
                Err(error) => return Err(error),
            };
            if !held {
                continue;
            }
            if at < deadline {
                later = Some(later.map_or(deadline, |later| later.min(deadline)));
                continue;
            }
            if woken.is_none() {
                woken = Some((preparation.id.clone(), scope_id.to_owned()));
            }
        }
        let Some((preparation, scope_id)) = woken else {
            return Ok((false, later));
        };
        // One task per preparation, whichever path leaves it.
        for task in Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow'")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::optional_document_row(&task, "payload")?.unwrap_or(Value::Null);
            if payload["resume_source_kind"] == CLEANUP_ENDED_RESUME && payload["resume_source_id"] == preparation.as_str() {
                return Ok((false, later));
            }
        }
        Self::create_task_dispatched(tx, run_id, &DB::string(&run, "queue")?, "workflow", json!({
            "resume_source_kind": CLEANUP_ENDED_RESUME, "resume_source_id": preparation, "scope_id": scope_id}), false).await?;
        tx.summary_changed(run_id);
        Ok((true, later))
    }

    /// `CancellationScopeRequests::request`: with a parent, the scope
    /// inherits that parent's accepted context; without one, a direct
    /// request from the workflow (Server #1800). A scope keeps its first
    /// request. A different inherited root records
    /// `CancellationScopeRequestConflicted` once instead. A new request
    /// bounds live claims to the cleanup lease and leaves a workflow task
    /// when the run has none open.
    async fn request_scope(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str, parent_scope_id: Option<&str>,
        direct: Option<&ScopeCancellationRequest>, lease_seconds: i64) -> Result<Accepted>
    {
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let events = Self::scope_events(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        assert_scope(&scopes, scope_id)?;
        let parent = match parent_scope_id {
            None => None,
            Some(parent_scope_id) => {
                if find(&scopes, scope_id).is_none_or(|scope| scope.parent != parent_scope_id) {
                    return Err(no("cancellation_scope_parent_mismatch"));
                }
                let parent = if parent_scope_id == ROOT {
                    run_context(&events, &facts).map(scoped_from_run)
                } else {
                    context(&events, &scopes, run_id, parent_scope_id)?
                };
                Some(parent.ok_or_else(|| no("cancellation_scope_parent_request_unavailable"))?)
            }
        };
        if let Some(existing) = accepted(&events, scope_id)? {
            let existing_request = existing.payload["request_id"].as_str().unwrap_or_default().to_owned();
            let kept = Accepted { event_id: existing.id.clone(), request_id: existing_request.clone(), created: false };
            let (Some(parent), Some(parent_scope_id)) = (parent, parent_scope_id) else {
                return Ok(kept);
            };
            let existing_context = context(&events, &scopes, run_id, scope_id)?.ok_or_else(|| no("cancellation_scope_request_history_invalid"))?;
            if existing_context["root_context"]["root_request_id"] == parent["root_context"]["root_request_id"] {
                return Ok(kept);
            }
            // A competing root: the accepted request stays, and the conflict
            // is recorded once per parent and incoming root.
            for conflict in events.iter().filter(|event| {
                event.kind == CONFLICT_EVENT && event.payload["scope_id"] == scope_id && event.payload["parent_scope_id"] == parent_scope_id
                    && event.payload["incoming_cancellation"]["root_context"]["root_request_id"] == parent["root_context"]["root_request_id"]
            }) {
                let incoming = &conflict.payload["incoming_cancellation"];
                let incoming_request = context_request(incoming).unwrap_or_default();
                if conflict.payload["accepted_cancellation"] != existing_context
                    || *incoming != for_descendant(&parent, incoming_request, &facts, scope_id)
                {
                    return Err(no("cancellation_scope_request_history_invalid"));
                }
                return Ok(Accepted { event_id: conflict.id.clone(), request_id: existing_request, created: false });
            }
            let incoming = for_descendant(&parent, &id(), &facts, scope_id);
            let payload = json!({"schema": REQUEST_SCHEMA, "workflow_run_id": run_id, "scope_id": scope_id, "parent_scope_id": parent_scope_id,
                "reason": "cancellation_root_conflict", "accepted_cancellation": existing_context, "incoming_cancellation": incoming});
            let event_id = Self::append_returning(tx, run_id, CONFLICT_EVENT, payload, None, None).await?;
            Self::scope_progress(tx, run_id).await?;
            tx.summary_changed(run_id);
            return Ok(Accepted { event_id, request_id: existing_request, created: false });
        }
        let request_id = id();
        let incoming = match (&parent, direct) {
            (Some(parent), _) => for_descendant(parent, &request_id, &facts, scope_id),
            (None, Some(direct)) => direct_context(&facts, scope_id, &request_id, direct),
            (None, None) => return Err(no("cancellation_scope_parent_request_unavailable")),
        };
        let current = authority(&facts, &events, &scopes, scope_id)?;
        if !current.active || context_deadline(&incoming).is_none() {
            return Err(no("cancellation_scope_authority_expired"));
        }
        let mut payload = json!({"schema": REQUEST_SCHEMA, "workflow_run_id": run_id, "scope_id": scope_id, "parent_scope_id": parent_scope_id,
            "request_id": request_id, "cancellation": incoming});
        // A scope inside a cancelled one has the same cleanup time.
        let inherited = parent_scope_id.filter(|parent| *parent != ROOT).map(|parent| accepted(&events, parent)).transpose()?.flatten();
        if let Some(seconds) = direct.map(|direct| json!(direct.cleanup_timeout_seconds))
            .or_else(|| inherited.and_then(|request| request.payload.get(cleanup_time::TIMEOUT)).cloned())
        {
            payload[cleanup_time::TIMEOUT] = seconds;
        }
        let horizon = cleanup_time::end(&payload, now(), current.run_ends);
        let event_id = Self::append_returning(tx, run_id, "CancellationScopeRequested", payload, None, None).await?;
        Self::scope_progress(tx, run_id).await?;
        Self::look_again(tx, run_id, horizon).await?;
        let (run, _) = Self::scope_run(tx, run_id).await?;
        let expiry = Self::lease_expiry(&run, lease_seconds)?;
        Self::shorten_open_workflow_leases(tx, run_id, expiry).await?;
        // An update's task doesn't deliver the request (Server #2063).
        if !Self::turn_open(tx, run_id).await? {
            Self::create_task(tx, run_id, &DB::string(&run, "queue")?, "workflow", json!({"resume_source_kind": "cancellation_scope_request",
                "resume_source_id": event_id, "workflow_command_id": request_id, "scope_id": scope_id})).await?;
        }
        tx.summary_changed(run_id);
        Ok(Accepted { event_id, request_id, created: true })
    }

    /// `guardCancellationScopeAdmission`: a completion naming a scope needs
    /// protocol 1.20, a member command type and recorded, unprepared scopes.
    pub(super) async fn cancellation_scope_admission(tx: &mut Transaction<'_, DB>, task: &DB::Row, body: &Value, commands: &[Value],
        protocol: Option<&str>) -> Result<()>
    {
        let requests: Vec<&Value> = commands.iter().filter(|command| command["type"] == REQUEST_COMMAND).collect();
        if requests.is_empty() && !commands.iter().any(|command| command.get("cancellation_scope_id").is_some()) {
            return Ok(());
        }
        let mut reason = guard_reason(commands);
        let mut unavailable: Vec<&str> = Vec::new();
        // Server #1800: a request delivers through a cooperative claim.
        if reason.is_none() && !requests.is_empty() && !Self::claim_supports_cancellation(task)? {
            reason = Some("cancellation_scope_membership_unavailable");
            unavailable.push("cooperative_cancellation");
        }
        if reason.is_none() && !requests.is_empty() {
            let run_id = DB::string(task, "workflow_run_id")?;
            let scopes = scopes(&Self::scope_markers(tx, &run_id).await?, &run_id)?;
            let next = Self::authored_sequence(tx, &run_id).await? + 1;
            reason = request_refusal(&scopes, &requests, next);
        }
        if reason.is_none() && commands.iter().any(|command| command.get("cancellation_scope_id").is_some()) {
            let run_id = DB::string(task, "workflow_run_id")?;
            let next = Self::authored_sequence(tx, &run_id).await? + 1;
            reason = Self::checked_membership(tx, &run_id, &commands.iter().collect::<Vec<_>>(), next).await?;
        }
        let Some(reason) = reason else {
            return Ok(());
        };
        Err(RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: enveloped(json!({"task_id": DB::string(task, "id")?, "workflow_task_attempt": body["workflow_task_attempt"],
                "outcome": "rejected", "recorded": false, "reason": reason, "unavailable": unavailable, "requested_version": protocol,
                "minimum_protocol_version": "1.20"})),
        })
    }

    /// The cleanup snapshot a scoped cleanup command's proof grants, at its
    /// sequence in its own scope.
    pub(super) async fn scoped_cleanup_snapshot(tx: &mut Transaction<'_, DB>, run_id: &str, proof: &Value, sequence: i64,
        operation_scope: &str) -> Result<Option<Value>>
    {
        let events = Self::scope_markers(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        Ok(scoped_cleanup(&events, &scopes, &facts, proof, sequence, operation_scope))
    }

    /// `PortableLocalActivityControl::observe` for a prepared local member
    /// of a requested scope: the scope's delivery, or that of the outermost
    /// unshielded ancestor whose request is not yet delivered, is prepared
    /// where the workflow waits for the member: at its outermost open group in
    /// that scope, or else at its own sequence. A local activity is never in a
    /// race. That uses the hosting claim, without renewing it, and
    /// the member is fenced under its scope's request. None when the scope
    /// holds no request.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn local_scope_control(&self, tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str, owner: &str, attempt: i64,
        execution_id: &str, sequence: i64, scope_id: &str) -> Result<Option<std::result::Result<(), &'static str>>>
    {
        let events = Self::scope_events(tx, run_id).await?;
        let tree = scopes(&events, run_id)?;
        let Some(scope) = context(&events, &tree, run_id, scope_id)? else {
            return Ok(None);
        };
        let Some(request_id) = context_request(&scope).map(str::to_owned) else {
            return Ok(Some(Err("cancellation_scope_request_history_invalid")));
        };
        let lineage = |context: &Value| context["lineage"].as_array().cloned().unwrap_or_default();
        let mut delivery = (scope_id.to_owned(), request_id.clone());
        let mut address = scope_id.to_owned();
        while let Some(current) = find(&tree, &address).filter(|current| !current.shield) {
            address = current.parent.clone();
            if address == ROOT {
                continue;
            }
            let Some(ancestor) = context(&events, &tree, run_id, &address)? else {
                continue;
            };
            if recorded(&events, &tree, &address)?.is_some() {
                continue;
            }
            let (outer, inner) = (lineage(&ancestor), lineage(&scope));
            if ancestor["root_context"] != scope["root_context"] || inner.len() < outer.len() || inner[..outer.len()] != outer[..] {
                return Ok(Some(Err("cancellation_scope_control_lineage_mismatch")));
            }
            let Some(ancestor_request) = context_request(&ancestor) else {
                return Ok(Some(Err("cancellation_scope_request_history_invalid")));
            };
            delivery = (address.clone(), ancestor_request.to_owned());
        }
        let requested_at = accepted(&events, &delivery.0)?.map_or(i64::MAX, |request| request.sequence);
        let group = group_path(&events, sequence).iter().find_map(|group| {
            let (base, size) = (group["parallel_group_base_sequence"].as_i64()?, group["parallel_group_size"].as_i64()?);
            (recorded_before(&tree, &delivery.0, base) && parallel_eligibility(&events, base, size, requested_at, 0).is_none()).then_some((base, size))
        });
        let (kind, sequence, span) = group.map_or(("local_activity", sequence, 1), |(base, size)| ("parallel", base, size));
        let boundary = Boundary { sequence, kind: kind.to_owned(), span, operation_sequence: None, operation_span: 1, renew_hosting: false, cleanup_ends: false };
        let preparation = match Box::pin(Self::scope_delivery_engine(tx, task_id, run_id, owner, attempt, &delivery.0, &delivery.1, &boundary, true)).await {
            Ok(response) if response["prepared"] == true => response["preparation_history_event_id"].as_str().map(str::to_owned)
                .or_else(|| response["history_event_id"].as_str().map(str::to_owned)),
            Ok(_) => None,
            Err(RuntimeError::Refused { reason, .. }) => return Ok(Some(Err(reason))),
            Err(error) => return Err(error),
        };
        let Some(preparation) = preparation else {
            return Ok(Some(Err("cancellation_scope_control_preparation_refused")));
        };
        let events = Self::scope_events(tx, run_id).await?;
        let tree = scopes(&events, run_id)?;
        let (_, facts) = Self::scope_run(tx, run_id).await?;
        let Some(reference) = reference(&events, &tree, &facts, scope_id, Some(&preparation))? else {
            return Ok(Some(Err("cancellation_scope_delivery_not_prepared")));
        };
        match Self::scoped_activity_fence(tx, task_id, run_id, owner, attempt, execution_id, &reference).await {
            Ok(_) => Ok(Some(Ok(()))),
            Err(RuntimeError::Refused { reason, .. }) => Ok(Some(Err(reason))),
            Err(error) => Err(error),
        }
    }

    /// Whether the scope holds an accepted cancellation request.
    pub(super) async fn scope_requested(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str) -> Result<bool> {
        let events = Self::scope_markers(tx, run_id).await?;
        Ok(accepted(&events, scope_id)?.is_some())
    }

    /// Whether a shield holds the run's cancellation back from this scope: the
    /// scope or one around it is shielded, and the scope has no request.
    pub(super) async fn scope_shielded(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str) -> Result<bool> {
        let events = Self::scope_markers(tx, run_id).await?;
        let scopes = scopes(&events, run_id)?;
        Ok(ancestry(&scopes, scope_id)?.iter().any(|around| find(&scopes, around).is_some_and(|scope| scope.shield))
            && accepted(&events, scope_id)?.is_none())
    }

    /// `CancellationScopeHistory::isRecordedBefore`.
    pub(super) async fn scope_recorded_before(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str, sequence: i64) -> Result<bool> {
        if scope_id == ROOT {
            return Ok(sequence >= 1);
        }
        let events = Self::scope_markers(tx, run_id).await?;
        Ok(recorded_before(&scopes(&events, run_id)?, scope_id, sequence))
    }

    /// `CancellationScopeDelivery::admissionRefusal` for one operation.
    pub(super) async fn operation_admission_refusal(tx: &mut Transaction<'_, DB>, run_id: &str, scope_id: &str, sequence: i64,
        cleanup: Option<&Value>) -> Result<Option<&'static str>>
    {
        let markers = Self::scope_markers(tx, run_id).await?;
        let scopes = scopes(&markers, run_id)?;
        let facts = match cleanup {
            Some(_) => Some(Self::scope_run(tx, run_id).await?.1),
            None => None,
        };
        // As in `checked_membership`.
        if admission_refusal(&markers, &scopes, facts.as_ref(), scope_id, sequence, cleanup)?.is_none() {
            return Ok(None);
        }
        admission_refusal(&Self::scope_events(tx, run_id).await?, &scopes, facts.as_ref(), scope_id, sequence, cleanup)
    }

    /// `validateCancellationScopeMembership` inside the bridge's completion,
    /// over the batch's non-terminal commands.
    /// Return the same locked authored position for command application; a
    /// checkpoint can supply the position it just read in this transition.
    pub(super) async fn cancellation_scope_completion_refusal(
        tx: &mut Transaction<'_, DB>, run_id: &str, commands: &[&Value], known_sequence: Option<i64>,
    ) -> Result<(Option<&'static str>, i64)>
    {
        let sequence = match known_sequence {
            Some(sequence) => sequence,
            None => Self::authored_sequence(tx, run_id).await?,
        };
        Ok((Self::checked_membership(tx, run_id, commands, sequence + 1).await?, sequence))
    }

    /// The run's facts when a command carries a cleanup proof to check; a
    /// batch without one reads no run row (Server #1683 counts them).
    async fn cleanup_run_facts(tx: &mut Transaction<'_, DB>, run_id: &str, mut commands: impl Iterator<Item = &Value>)
        -> Result<Option<RunFacts>>
    {
        Ok(match commands.any(|command| command.get("cancellation_cleanup").is_some()) {
            true => Some(Self::scope_run(tx, run_id).await?.1),
            false => None,
        })
    }
}

/// `ActivityCancellationCompletion::resolved`: the started attempt closed
/// on its own before any fence, the fence won before any attempt started or
/// between two attempts, or the original owner acknowledged the stop.
fn activity_resolved(events: &[Event], facts: &RunFacts, execution_id: &str) -> bool {
    let Some(scheduled) = events.iter().find(|event| event.kind == "ActivityScheduled" && event.payload["activity_execution_id"] == execution_id) else {
        return false;
    };
    let Some(sequence) = scheduled.payload["sequence"].as_i64().filter(|sequence| *sequence >= 1) else {
        return false;
    };
    let cancelled = events.iter().find(|event| event.kind == "ActivityCancelled" && event.payload["activity_execution_id"] == execution_id);
    // A deadline can end an activity before its first attempt or between two,
    // so its own end is an outcome whichever attempt it names (Server #2084).
    if events.iter().any(|event| {
        super::step_outcomes::ends_activity_itself(&event.kind)
            && event.payload["activity_execution_id"] == execution_id
            && event.payload["sequence"] == sequence
            && event.sequence > scheduled.sequence
            && cancelled.is_none_or(|cancelled| event.sequence < cancelled.sequence)
    }) {
        return true;
    }
    let started = events.iter().filter(|event| event.kind == "ActivityStarted" && event.payload["activity_execution_id"] == execution_id).last();
    if let Some(started) = started
        && let Some(attempt) = started.payload["activity_attempt_id"].as_str()
        && events.iter().any(|event| {
            event.kind == "ActivityRetryScheduled"
                && event.payload["activity_attempt"]["id"] == attempt
                && event.payload["activity_attempt"]["activity_execution_id"] == execution_id
                && event.payload["activity_attempt"]["status"] == "failed"
                && event.payload["activity_attempt"]["closed_at"].is_string()
                && event.payload["timeout_kind"].is_null()
                && event.payload["activity_execution_id"] == execution_id
                && event.payload["activity_attempt_id"] == attempt
                && event.payload["sequence"] == sequence
                && event.sequence > started.sequence
                && cancelled.is_none_or(|cancelled| event.sequence < cancelled.sequence)
        })
    {
        return true;
    }
    let Some(cancelled) = cancelled else {
        return false;
    };
    if cancelled.sequence <= scheduled.sequence || cancelled.payload["sequence"] != sequence
        || cancelled.payload.get("activity_attempt_id").is_none() || cancelled.payload.get("activity_attempt").is_none()
    {
        return false;
    }
    if cancelled.payload["activity_attempt_id"].is_null() {
        return cancelled.payload["activity_attempt"].is_null()
            && !events.iter().any(|event| event.kind == "ActivityStarted" && event.payload["activity_execution_id"] == execution_id);
    }
    // The attempt had failed, timed out or lost its worker, and the activity
    // waited for the next one: nothing runs that could report a stop.
    if attempt_had_ended(&cancelled.payload) {
        return true;
    }
    stop_receipt(events, facts, cancelled).is_some()
}

/// Whether an `ActivityCancelled` names an attempt that had already ended:
/// the cancellation marks only a running attempt as cancelled. The activity
/// waited for its next attempt then, and no worker can report a stop.
pub(super) fn attempt_had_ended(cancelled: &Value) -> bool {
    matches!(cancelled["activity_attempt"]["status"].as_str(), Some("failed" | "expired"))
}

/// `ActivityCancellationCompletion::stopReceipt`.
fn stop_receipt<'a>(events: &'a [Event], facts: &RunFacts, cancelled: &Event) -> Option<&'a Event> {
    let (request, root, deadline) = cancellation_facts(events, facts, cancelled)?;
    let snapshot = &cancelled.payload["activity_attempt"];
    let attempt = cancelled.payload["activity_attempt_id"].as_str().filter(|attempt| !attempt.is_empty())?;
    let execution = cancelled.payload["activity_execution_id"].as_str().filter(|execution| !execution.is_empty())?;
    let owner = snapshot["lease_owner"].as_str().filter(|owner| !owner.is_empty())?;
    if cancelled.command_id.as_deref() != Some(request.as_str()) || snapshot["id"] != attempt || snapshot["activity_execution_id"] != execution
        || snapshot["status"] != "cancelled"
    {
        return None;
    }
    let local = cancelled.payload["local_activity"] == true;
    // Who said so: the worker itself, the attempt's own late result (Server
    // #1991, #2165), or the Server, when the wait was over (Server #2095).
    let source = |source: &Value| match source.as_str() {
        Some("workflow_worker") => local,
        Some("activity_worker" | "activity_result") => !local,
        source => source.is_some(),
    };
    events.iter().find(|event| {
        event.kind == "ActivityCancellationAcknowledged"
            && event.sequence > cancelled.sequence
            && event.command_id.as_deref() == Some(request.as_str())
            && event.payload["sequence"] == cancelled.payload["sequence"]
            && event.payload["activity_execution_id"] == execution
            && event.payload["activity_attempt_id"] == attempt
            && event.payload["lease_owner"] == owner
            && event.payload["cancellation_history_event_id"] == cancelled.id.as_str()
            && event.payload["request_id"] == request.as_str()
            && event.payload["root_request_id"] == root.as_str()
            && event.payload["cleanup_deadline_at"] == deadline.as_str()
            && event.payload["callback_state"] == "stopped"
            && source(&event.payload["evidence_source"])
    })
}

/// When the cleanup time for a cancelled activity ends: with its scope's, or
/// with the run's cancellation. Its worker repeats an unanswered confirmation
/// of the stop until then.
pub(super) fn stop_deadline(events: &[Event], facts: &RunFacts, cancelled: &Event) -> Option<DateTime<Utc>> {
    match stopping_preparation(events, cancelled) {
        Some(preparation) => preparation.map(|preparation| cleanup_end(events, facts, preparation)),
        None => instant(&run_context(events, facts)?["cleanup_deadline_at"]),
    }
}

/// Until when the delivery waits for a cancelled activity to stop, at the
/// latest.
pub(super) fn stop_limit(events: &[Event], facts: &RunFacts, cancelled: &Event) -> Option<DateTime<Utc>> {
    match stopping_preparation(events, cancelled) {
        Some(preparation) => preparation.map(|preparation| wait_end(events, facts, preparation)),
        None => Some(super::cleanup_lease::wait_limit(cancelled.recorded_at?, stop_deadline(events, facts, cancelled)?)),
    }
}

/// The preparation that cancelled an activity of a scope; `None` if the run's
/// own cancellation did.
fn stopping_preparation<'a>(events: &'a [Event], cancelled: &Event) -> Option<Option<&'a Event>> {
    let scope_id = &cancelled.payload.get("cancellation_scope")?["scope_id"];
    Some(events.iter().rev()
        .find(|event| event.kind == "CancellationScopeDeliveryPrepared" && event.sequence < cancelled.sequence
            && (event.payload["scope_id"] == *scope_id
                || event.payload["descendant_members"].as_array().into_iter().flatten().any(|member| member["scope_id"] == *scope_id))))
}

/// An activity fence's request, root request and cleanup deadline: the
/// scope's accepted context for a scoped fence, else the run request's.
pub(super) fn cancellation_facts(events: &[Event], facts: &RunFacts, cancelled: &Event) -> Option<(String, String, String)> {
    if let Some(snapshot) = cancelled.payload.get("cancellation_scope") {
        let context = &snapshot["cancellation"];
        let request = context_request(context)?;
        if snapshot["request_id"] != request {
            return None;
        }
        let deadline = context_deadline(context).map(iso)?;
        return Some((request.to_owned(), context["root_context"]["root_request_id"].as_str()?.to_owned(), deadline));
    }
    let context = run_context(events, facts)?;
    let request = context["request_id"].as_str()?;
    if cancelled.command_id.as_deref() != Some(request) {
        return None;
    }
    let root = context["lineage"][0]["request_id"].as_str().unwrap_or(request);
    Some((request.to_owned(), root.to_owned(), iso(instant(&context["cleanup_deadline_at"])?)))
}

/// `assertOperationAddresses`: every scheduled operation names root or a
/// recorded scope.
fn operation_addresses(events: &[Event], scopes: &[Scope]) -> Result<()> {
    for event in events.iter().filter(|event| OPERATION_EVENTS.contains(&event.kind.as_str())) {
        match membership(event) {
            Some(address) if address == ROOT || find(scopes, &address).is_some() => {}
            _ => return Err(no("cancellation_scope_delivery_history_invalid")),
        }
    }
    Ok(())
}

#[cfg(test)]
mod history_cache {
    use super::super::store::Store;
    use std::cell::Cell;
    use std::sync::Arc;

    thread_local! {
        /// History rows `scope_events` fetched on this thread.
        pub(super) static ROWS_READ: Cell<usize> = const { Cell::new(0) };
    }

    fn read() -> usize {
        ROWS_READ.with(Cell::get)
    }

    async fn append(tx: &mut super::Transaction<'_, sqlx::Sqlite>, run_id: &str, sequence: i64) {
        sqlx::query("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload) VALUES (?,?,?,?,?)")
            .bind(format!("{run_id}-{sequence}"))
            .bind(run_id)
            .bind(sequence)
            .bind("SideEffectRecorded")
            .bind(format!("{{\"sequence\":{sequence}}}"))
            .execute(&mut **tx)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_reread_fetches_only_new_rows_and_sees_every_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history-cache.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        let store = runtime.sqlite_store();
        let mut tx = store.begin().await.unwrap();
        for sequence in 1..=500 {
            append(&mut tx, "run-a", sequence).await;
        }
        append(&mut tx, "run-b", 1).await;

        let start = read();
        let first = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert_eq!((first.len(), read() - start), (500, 500));

        // Nothing new: the same snapshot, and no row is fetched again.
        let start = read();
        let again = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(read() - start, 0);

        // A write in the transaction is seen, fetching only that row. A
        // snapshot already handed out keeps what it held.
        append(&mut tx, "run-a", 501).await;
        let start = read();
        let grown = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert_eq!((grown.len(), read() - start), (501, 1));
        assert_eq!((grown[500].sequence, &*grown[500].payload), (501, &serde_json::json!({"sequence": 501})));
        assert_eq!(first.len(), 500);

        // Another run is read in full and never mixed in.
        let other = Store::scope_events(&mut tx, "run-b").await.unwrap();
        assert_eq!(other.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(), ["run-b-1"]);
        let back = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert_eq!(back.len(), 501);

        // Cleared (as an in-place history update does), the next read
        // fetches every row again and sees the updated payload.
        sqlx::query("UPDATE workflow_history_events SET payload=? WHERE id=?")
            .bind("{\"sequence\":1,\"attributed\":true}")
            .bind("run-a-1")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.scope_history = None;
        let start = read();
        let fresh = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert_eq!((fresh.len(), read() - start), (501, 501));
        assert_eq!(fresh[0].payload["attributed"], true);
        tx.rollback().await.unwrap();

        // Nothing outlives the transaction: after a rollback the next one
        // reads afresh and never sees the rolled-back rows.
        let mut tx = store.begin().await.unwrap();
        append(&mut tx, "run-c", 1).await;
        tx.commit().await.unwrap();
        let mut tx = store.begin().await.unwrap();
        let cached = Store::scope_events(&mut tx, "run-c").await.unwrap();
        append(&mut tx, "run-c", 2).await;
        assert_eq!(Store::scope_events(&mut tx, "run-c").await.unwrap().len(), 2);
        tx.rollback().await.unwrap();
        let mut tx = store.begin().await.unwrap();
        let start = read();
        let retried = Store::scope_events(&mut tx, "run-c").await.unwrap();
        assert_eq!((retried.len(), read() - start, cached.len()), (1, 1, 1));
        tx.rollback().await.unwrap();
    }

    // The lock is held only while the events written since are read.
    #[tokio::test]
    async fn a_history_read_before_the_lock_is_only_completed_under_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("before-the-lock.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        let store = runtime.sqlite_store();
        let mut tx = store.begin().await.unwrap();
        for sequence in 1..=300 {
            append(&mut tx, "run-a", sequence).await;
        }
        tx.commit().await.unwrap();
        let start = read();
        let mut tx = store.begin_with_history("SELECT $1 AS id", "run-a").await.unwrap();
        assert_eq!(read() - start, 300);
        append(&mut tx, "run-a", 301).await;
        assert_eq!((Store::scope_events(&mut tx, "run-a").await.unwrap().len(), read() - start), (301, 301));
        tx.rollback().await.unwrap();
        let mut tx = store.begin_with_history(super::TASK_RUN, "no-such-task").await.unwrap();
        assert_eq!((Store::scope_events(&mut tx, "run-a").await.unwrap().len(), read() - start), (300, 601));
        tx.rollback().await.unwrap();
    }

    // A request can deliver the run's cancellation itself, with or without a
    // scope (Server #2300). A closed run gets none.
    #[tokio::test]
    async fn a_cancellation_reads_an_open_run_before_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("open-run.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        runtime.start(serde_json::json!({"workflow_id": "long", "workflow_type": "any", "task_queue": "test"}), None).await.unwrap();
        let store = runtime.sqlite_store();
        let start = read();
        let mut tx = store.begin_with_history(super::OPEN_RUN, "long").await.unwrap();
        let (before, run_id) = (read() - start, tx.scope_history.as_ref().unwrap().run_id.clone());
        assert_eq!((Store::scope_events(&mut tx, &run_id).await.unwrap().len(), read() - start), (before, before));
        assert!(before > 0);
        Store::query("UPDATE workflow_runs SET status='completed'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let tx = store.begin_with_history(super::OPEN_RUN, "long").await.unwrap();
        assert!(tx.scope_history.is_none());
        tx.rollback().await.unwrap();
    }

    #[test]
    fn mysql_converts_the_scope_statements() {
        use super::super::backend::Backend;
        for sql in [super::TASK_RUN, super::CANCELLED_TASK_RUN, super::OPEN_RUN] {
            assert_eq!(sqlx::MySql::statement(sql).matches('?').count(), 1);
        }
        assert_eq!(sqlx::MySql::statement(super::SCOPE_EVENTS_SQL).matches('?').count(), 3);
        assert_eq!(sqlx::MySql::statement(super::NEXT_EVENT_SQL).matches('?').count(), 2);
        assert_eq!(sqlx::MySql::statement(super::SCOPE_MARKERS_SQL).matches('?').count(), 1);
        assert!(super::SCOPE_MARKERS.iter().all(|kind| super::SCOPE_MARKERS_SQL.contains(&format!("'{kind}'"))));
        assert_eq!(super::SCOPE_MARKERS_SQL.matches("'C").count(), super::SCOPE_MARKERS.len());
    }

    // Server #2091: a history of several pages is read whole, without the user
    // data of its steps. The last page can be full.
    #[tokio::test]
    async fn a_long_history_is_read_in_pages() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("long-history.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        let store = runtime.sqlite_store();
        let mut tx = store.begin().await.unwrap();
        sqlx::query("WITH RECURSIVE step(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM step WHERE n<12000) \
            INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload) \
            SELECT 'event-'||n,'run-a',n,CASE WHEN n=6000 THEN 'CancellationScopeOpened' ELSE 'ActivityCompleted' END, \
            '{\"sequence\":'||n||',\"result\":\"large\"}' FROM step")
            .execute(&mut *tx)
            .await
            .unwrap();
        let start = read();
        let markers = Store::scope_markers(&mut tx, "run-a").await.unwrap();
        assert_eq!((markers.len(), markers[0].sequence, read() - start), (1, 6000, 0));
        let events = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert!(events.iter().map(|event| event.sequence).eq(1..=12000));
        assert_eq!(*events[11999].payload, serde_json::json!({"sequence": 12000}));
        append(&mut tx, "run-a", 12001).await;
        let start = read();
        assert_eq!(Store::scope_events(&mut tx, "run-a").await.unwrap().len(), 12001);
        assert_eq!((Store::scope_markers(&mut tx, "run-a").await.unwrap().len(), read() - start), (1, 1));
        // An imported history can lack an event, or several pages of them. All
        // others are still read.
        sqlx::query("DELETE FROM workflow_history_events WHERE sequence=500 OR sequence BETWEEN 3000 AND 9000").execute(&mut *tx).await.unwrap();
        tx.forget_history();
        let events = Store::scope_events(&mut tx, "run-a").await.unwrap();
        assert!(events.iter().map(|event| event.sequence).eq((1..500).chain(501..3000).chain(9001..=12001)));
        tx.rollback().await.unwrap();
    }

    async fn call(app: &axum::Router, path: &str, body: serde_json::Value) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let worker = path.starts_with("/api/worker/");
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", "Bearer test-token")
            .header("content-type", "application/json")
            .header("x-namespace", "default")
            .header(
                if worker { "x-durable-workflow-protocol-version" } else { "x-durable-workflow-control-plane-version" },
                if worker { "1.20" } else { "2" },
            )
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// A response without the server capability document.
    fn brief(body: &serde_json::Value) -> serde_json::Value {
        let mut body = body.clone();
        if let Some(object) = body.as_object_mut() {
            object.remove("server_capabilities");
        }
        body
    }

    /// A run cancellation and a scope delivery over a wide tree read the
    /// history about once, not once per descendant scope and fenced member,
    /// while every member is still fenced from the history written so far.
    #[tokio::test]
    async fn a_wide_scope_tree_is_requested_and_delivered_reading_history_about_once() {
        use axum::http::StatusCode;
        use serde_json::json;
        const SCOPES: i64 = 40;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("scope-tree.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        let app = super::super::http::router(runtime.clone());
        let pool = runtime.sqlite_pool().clone();
        let history = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM workflow_history_events").fetch_one(&pool).await.unwrap() as usize
        };

        let (status, body) = call(&app, "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "scopes",
            "runtime": "python", "supported_workflow_types": ["scope.tree"], "supported_activity_types": [],
            "capabilities": ["cooperative_cancellation"], "capability_manifest": {
                "local_activities": {"supported": false, "minimum_protocol_version": "1.18", "reason": "raw_http"},
                "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18", "reason": "raw_http"},
                "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18", "reason": "raw_http"}}})).await;
        assert_eq!(status, StatusCode::CREATED, "{}", brief(&body));
        let (status, started) = call(&app, "/api/workflows", json!({"workflow_id": "scope-tree", "workflow_type": "scope.tree",
            "task_queue": "scopes"})).await;
        assert_eq!(status, StatusCode::CREATED, "{}", brief(&started));
        let run = started["run_id"].as_str().unwrap().to_owned();
        let poll = || async {
            let (status, body) = call(&app, "/api/worker/workflow-tasks/poll",
                json!({"worker_id": "scope-worker", "task_queue": "scopes", "timeout_seconds": 0})).await;
            assert_eq!(status, StatusCode::OK, "{}", brief(&body));
            body["task"].clone()
        };
        let first = poll().await;
        let task = first["task_id"].as_str().unwrap().to_owned();
        let own = json!({"lease_owner": first["lease_owner"], "workflow_task_attempt": first["workflow_task_attempt"]});
        let with = |mut base: serde_json::Value, extra: serde_json::Value| {
            for (key, value) in extra.as_object().unwrap() {
                base[key] = value.clone();
            }
            base
        };

        // One parent scope with every other scope beneath it, and a timer in
        // each, after the scopes.
        let mut scopes = Vec::new();
        for sequence in 1..=SCOPES {
            let parent = scopes.first().cloned().unwrap_or_else(|| json!("root"));
            let (status, body) = call(&app, &format!("/api/worker/workflow-tasks/{task}/cancellation-scopes/open"),
                with(own.clone(), json!({"sequence": sequence, "parent_scope_id": parent}))).await;
            assert_eq!((status, &body["opened"]), (StatusCode::OK, &json!(true)), "{}", brief(&body));
            scopes.push(body["scope_id"].clone());
        }
        let timers: Vec<_> = scopes.iter().map(|scope| json!({"type": "start_timer", "delay_seconds": 3600,
            "cancellation_scope_id": scope})).collect();
        let (status, body) = call(&app, &format!("/api/worker/workflow-tasks/{task}/complete"),
            with(own.clone(), json!({"commands": timers}))).await;
        assert_eq!(status, StatusCode::OK, "{}", brief(&body));

        // The run request asks every scope.
        let start = read();
        let (status, body) = call(&app, &format!("/api/workflows/scope-tree/runs/{run}/cancel"),
            json!({"reason": "wide tree", "cleanup_timeout_seconds": 300})).await;
        assert!(status.is_success(), "{status} {}", brief(&body));
        let requested = read() - start;
        let requests: Vec<(String, String)> = sqlx::query_as("SELECT json_extract(payload,'$.scope_id'),json_extract(payload,'$.request_id') FROM workflow_history_events WHERE event_type='CancellationScopeRequested' ORDER BY sequence")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(requests.len(), SCOPES as usize);
        assert!(requested <= 2 * history().await, "the run request read {requested} history rows");

        // The parent is prepared at its timer, freezing the others beneath it,
        // and delivered: every timer is fenced, then the barrier is recorded.
        let second = poll().await;
        let task = second["task_id"].as_str().unwrap().to_owned();
        let boundary = json!({"lease_owner": second["lease_owner"], "workflow_task_attempt": second["workflow_task_attempt"],
            "scope_id": scopes[0], "request_id": requests[0].1, "sequence": SCOPES + 1, "call_kind": "timer"});
        assert_eq!(requests[0].0, scopes[0].as_str().unwrap());
        let start = read();
        let (status, prepared) = call(&app, &format!("/api/worker/workflow-tasks/{task}/cancellation-scopes/prepare"), boundary.clone()).await;
        assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{}", brief(&prepared));
        let preparing = read() - start;
        let frozen: i64 = sqlx::query_scalar("SELECT json_array_length(payload,'$.descendant_members') FROM workflow_history_events WHERE event_type='CancellationScopeDeliveryPrepared'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(frozen, SCOPES - 1);
        assert!(preparing <= 2 * history().await, "the preparation read {preparing} history rows");

        let start = read();
        let (status, delivered) = call(&app, &format!("/api/worker/workflow-tasks/{task}/cancellation-scopes/deliver"), boundary.clone()).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{}", brief(&delivered));
        assert_eq!(delivered["timer_cancellations"].as_array().map(Vec::len), Some(SCOPES as usize), "{}", brief(&delivered));
        let delivering = read() - start;
        let after_delivery = history().await;
        assert!(delivering <= 2 * after_delivery, "the delivery read {delivering} history rows");
        let cancelled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_history_events WHERE event_type='TimerCancelled'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(cancelled, SCOPES);

        // A repeated delivery answers from history: the same fences, nothing
        // written.
        let start = read();
        let (status, again) = call(&app, &format!("/api/worker/workflow-tasks/{task}/cancellation-scopes/deliver"), boundary).await;
        assert_eq!((status, &again["delivered"], &again["history_event_id"]), (StatusCode::OK, &json!(true), &delivered["history_event_id"]), "{}", brief(&again));
        assert_eq!(again["timer_cancellations"], delivered["timer_cancellations"]);
        assert_eq!(history().await, after_delivery);
        assert!(read() - start <= 2 * after_delivery);
    }
}

#[cfg(test)]
mod parallel_path_encoding {
    use serde_json::json;

    // A scope member's encoded group path keeps an all-group's recorded
    // policy, in the position Workflow's metadata gives it.
    #[test]
    fn an_all_group_policy_is_encoded_after_the_kind() {
        let frame = json!({"parallel_group_id": "parallel-activities:1:2", "parallel_group_kind": "activity",
            "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": 0,
            "parallel_group_policy": "propagate"});
        let mut payload = frame.clone();
        payload["parallel_group_path"] = json!([frame]);
        assert_eq!(super::parallel_path_json(&payload), concat!(r#"[{"parallel_group_id":"parallel-activities:1:2","#,
            r#""parallel_group_kind":"activity","parallel_group_policy":"propagate","parallel_group_base_sequence":1,"#,
            r#""parallel_group_size":2,"parallel_group_index":0}]"#));
        let mut legacy = payload.clone();
        legacy["parallel_group_path"][0].as_object_mut().unwrap().remove("parallel_group_policy");
        assert!(!super::parallel_path_json(&legacy).contains("policy"));
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;

    fn event(sequence: i64, kind: &str, payload: Value) -> Event {
        Event { id: sequence.to_string(), sequence, kind: kind.into(), payload: Arc::new(payload), command_id: None, recorded_at: None }
    }

    /// A cleanup's activity isn't a member of its scope, whether it started
    /// alone or in a group. Both need a delivery of the scope before them.
    #[test]
    fn a_cleanup_activity_needs_an_earlier_delivery() {
        let scheduled = |sequence: i64, admitted: &str, delivery: &str, local: bool| {
            let id = format!("activity-{sequence}");
            let mut payload = json!({"sequence": sequence, "activity_execution_id": id, "cancellation_scope_id": "a", "local_activity": local,
                "activity": {"id": id, "cancellation_scope_id": "a"}});
            payload[admitted] = json!({"version": 1, "cancellation_cleanup": {"scope_id": "a", "delivery_history_event_id": delivery}});
            event(sequence, "ActivityScheduled", payload)
        };
        let delivered = || event(5, "CancellationScopeDelivered", json!({"scope_id": "a"}));
        for admitted in ["local_preparation", "local_group_admission"] {
            assert_eq!(activity_members(&[delivered(), scheduled(6, admitted, "5", true)], "a").unwrap(), Vec::<Value>::new(), "{admitted}");
            for (events, why) in [
                (vec![delivered(), scheduled(6, admitted, "4", true)], "no such delivery"),
                (vec![scheduled(4, admitted, "5", true), delivered()], "a later delivery"),
                (vec![delivered(), scheduled(6, admitted, "5", false)], "not a local activity"),
            ] {
                assert!(matches!(activity_members(&events, "a"), Err(RuntimeError::Refused { reason: "cancellation_scope_cleanup_history_invalid", .. })),
                    "{admitted}, {why}");
            }
        }
        // Without a proof it's a member, in a group too.
        let mut member = scheduled(6, "local_group_admission", "5", true);
        member.payload = Arc::new({
            let mut payload = (*member.payload).clone();
            payload["local_group_admission"] = json!({"version": 1});
            payload
        });
        assert_eq!(activity_members(&[delivered(), member], "a").unwrap().len(), 1);
    }

    fn frame(base: i64, size: i64, index: i64, how: &str) -> Value {
        let mut frame = json!({"parallel_group_id": format!("{how}:{base}:{size}"), "parallel_group_base_sequence": base,
            "parallel_group_size": size, "parallel_group_index": index});
        if !matches!(how, "" | "select") {
            frame["parallel_group_policy"] = json!(how);
        }
        frame
    }

    fn select(size: i64, index: i64, member: (i64, i64)) -> Value {
        let mut frame = frame(1, size, index, "select");
        frame["parallel_group_mode"] = json!("select");
        frame["selection_member_base_sequence"] = json!(member.0);
        frame["selection_member_size"] = json!(member.1);
        frame
    }

    /// Whether a cancellation requested at event 100 reaches the group at step
    /// 1, whose members ended as `ends` says: open, completed or failed.
    fn reaches(paths: &[Value], ends: &str, known: i64) -> bool {
        let mut events: Vec<_> = paths.iter().zip(1..)
            .map(|(path, step)| event(step, "ActivityScheduled", json!({"sequence": step, "parallel_group_path": path}))).collect();
        for (end, step) in ends.chars().zip(1..) {
            let kind = match end { 'c' => "ActivityCompleted", 'f' => "ActivityFailed", 't' => "ActivityTimedOut", _ => continue };
            events.push(event(10 + step, kind, json!({"sequence": step, "parallel_group_path": paths[step as usize - 1]})));
        }
        match parallel_eligibility(&events, 1, paths.len() as i64, 100, known) {
            None => true,
            Some(reason) => { assert_eq!(reason, "cancellation_delivery_not_eligible"); false }
        }
    }

    #[test]
    fn a_group_takes_the_cancellation_while_its_workflow_waits() {
        let flat = |how: &str| (0..3).map(|index| json!([frame(1, 3, index, how)])).collect::<Vec<_>>();
        for (how, taken, passed) in [
            ("settle", &["ooo", "foo", "coo", "fco", "tfo"][..], &["ccc", "fff", "cft"][..]),
            ("propagate", &["ooo", "coo", "cco"], &["foo", "cfo", "too", "ccc"]),
            ("cancel_remaining", &["ooo", "cco"], &["foo", "fff"]),
            ("", &["ooo", "cco"], &["foo", "ccc"]),
        ] {
            assert!(taken.iter().all(|ends| reaches(&flat(how), ends, 99)), "{how}");
            assert!(passed.iter().all(|ends| !reaches(&flat(how), ends, 99)), "{how}");
        }
    }

    #[test]
    fn a_selection_takes_it_until_a_member_has_completed_or_all_have_failed() {
        let pair = [json!([select(2, 0, (1, 1))]), json!([select(2, 1, (2, 1))])];
        for (ends, reached) in [("oo", true), ("fo", true), ("of", true), ("to", true), ("co", false), ("fc", false), ("ff", false)] {
            assert_eq!(reaches(&pair, ends, 99), reached, "{ends}");
        }
        // The failure is event 11.
        assert!(!reaches(&pair, "fo", 10) && reaches(&pair, "fo", 11) && reaches(&pair, "oo", 0));
    }

    #[test]
    fn nested_groups_count_with_their_policy() {
        let nested = |how: &str| vec![json!([frame(1, 3, 0, how), frame(1, 2, 0, how)]), json!([frame(1, 3, 1, how), frame(1, 2, 1, how)]),
            json!([frame(1, 3, 2, how)])];
        assert!(reaches(&nested("settle"), "ffo", 99) && !reaches(&nested("propagate"), "foo", 99));
        // A selection between a group of two and a single step.
        let member = |how: &str| vec![json!([select(3, 0, (1, 2)), frame(1, 2, 0, how)]), json!([select(3, 1, (1, 2)), frame(1, 2, 1, how)]),
            json!([select(3, 2, (3, 1))])];
        for (how, ends, reached) in [("", "foo", true), ("", "fof", false), ("", "coo", true), ("", "cco", false), ("settle", "fof", true),
            ("settle", "fco", false), ("propagate", "oof", true)] {
            assert_eq!(reaches(&member(how), ends, 99), reached, "{how} {ends}");
        }
    }
}
