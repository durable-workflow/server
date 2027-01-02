//! `HistoryExport::forRun` (Workflow 2.5.5): the replay bundle of one run.
//!
//! The bundle is built from the run's rows as JSON objects keyed by column.
//! Waits are the run's stored `workflow_run_waits` rows. The timeline, timers
//! and lineage are rebuilt from history and links, as PHP rebuilds a missing
//! projection.
use super::backend::Backend;
use super::external_resolution::stored_envelope;
use super::failure_describe::activity_failure_view;
use super::task_queues::json_time;
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(super) const SCHEMA: &str = "durable-workflow.v2.history-export";
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Revision {
    Legacy = 2,
    WorkflowTurns = 3,
}

/// The portable history envelope (server#1477): its own schema and
/// revision around the unframed replay body, with one integrity block over
/// the whole outer object, so a reader that only knows the bundle schemas
/// refuses it instead of reading past a cause chain.
pub(super) const PORTABLE_SCHEMA: &str = "durable-workflow.portable.history-export";
pub(super) const PORTABLE_SCHEMA_VERSION: i64 = 1;
/// The bundle members the envelope supplies, so the body never carries them.
pub(super) const PORTABLE_FRAMING: [&str; 3] = ["schema", "schema_version", "integrity"];

/// The export a request asks for: a bundle revision or the envelope.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Bundle(Revision),
    /// The run's own bundle revision, framed by the portable envelope.
    Portable,
}

impl Format {
    /// `schema` absent or the bundle schema selects a bundle revision as
    /// before. The envelope is selected only by its schema and revision
    /// together.
    pub(super) fn requested(schema: Option<&str>, revision: Option<&str>) -> super::Result<Self> {
        let unsupported = |reason| Err(super::refuse(axum::http::StatusCode::UNPROCESSABLE_ENTITY, reason));
        match schema {
            None | Some(SCHEMA) => Ok(Self::Bundle(Revision::requested(revision)?)),
            Some(PORTABLE_SCHEMA) if revision == Some("1") => Ok(Self::Portable),
            Some(PORTABLE_SCHEMA) => unsupported("history_export_schema_version_unsupported"),
            Some(_) => unsupported("history_export_schema_unsupported"),
        }
    }
}

/// The envelope around `bundle`, built unsigned. Its integrity covers the
/// outer object without `integrity`.
pub(super) fn portable(mut bundle: Value, signing: Option<&Signing>) -> Value {
    if let Some(body) = bundle.as_object_mut() {
        for member in PORTABLE_FRAMING {
            body.remove(member);
        }
    }
    let mut envelope = json!({"schema": PORTABLE_SCHEMA, "schema_version": PORTABLE_SCHEMA_VERSION, "replay_body": null});
    envelope["replay_body"] = bundle;
    envelope["integrity"] = integrity(&envelope, signing);
    envelope
}

impl Revision {
    pub(super) fn requested(revision: Option<&str>) -> super::Result<Self> {
        match revision {
            None | Some("2") => Ok(Self::Legacy),
            Some("3") => Ok(Self::WorkflowTurns),
            Some(_) => Err(super::refuse(axum::http::StatusCode::UNPROCESSABLE_ENTITY, "history_export_schema_version_unsupported")),
        }
    }
}
/// CRC-64-AVRO of the protocol Value schema, as single-object frames carry it.
pub(super) const VALUE_FINGERPRINT: &str = "e2a33dff55802237";
const ACTIVITY_EVENTS: &[&str] = &[
    "ActivityScheduled",
    "ActivityStarted",
    "ActivityHeartbeatRecorded",
    "ActivityRetryScheduled",
    "ActivityCompleted",
    "ActivityFailed",
    "ActivityCancelled",
    "ActivityTimedOut",
];

/// How a column is read into the row's JSON.
#[derive(Clone, Copy)]
pub(super) enum Column {
    Text,
    Time,
    Int,
    /// A boolean read from its `<name>_flag` column, which the query selects
    /// as `CASE WHEN … THEN 1 ELSE 0 END` so every backend returns a number.
    Flag,
    Json,
}

/// One row as JSON keyed by column, with times in PHP's `toJSON` form.
pub(super) fn row_json<DB: Backend>(row: &DB::Row, columns: &[(&str, Column)]) -> super::Result<Value> {
    let mut object = Map::new();
    for &(name, column) in columns {
        let value = match column {
            Column::Text => json!(DB::optional_string(row, name)?),
            Column::Time => json_time(DB::optional_instant(row, name)?),
            Column::Int => json!(DB::optional_number(row, name)?),
            Column::Flag => json!(DB::optional_number(row, &format!("{name}_flag"))?.is_some_and(|flag| flag != 0)),
            Column::Json => DB::optional_document_row(row, name)?.unwrap_or(Value::Null),
        };
        object.insert(name.to_owned(), value);
    }
    Ok(Value::Object(object))
}

use Column::{Flag, Int, Json, Text, Time};

pub(super) const RUN: &[(&str, Column)] = &[
    ("id", Text), ("workflow_instance_id", Text), ("run_number", Int), ("workflow_type", Text), ("workflow_class", Text),
    ("business_key", Text), ("visibility_labels", Json), ("status", Text), ("closed_reason", Text), ("compatibility", Text),
    ("payload_codec", Text), ("arguments", Text), ("output", Text), ("output_payload_codec", Text), ("connection", Text),
    ("queue", Text), ("last_history_sequence", Int), ("seen_through", Int), ("started_at", Time), ("closed_at", Time), ("archived_at", Time),
    ("archive_command_id", Text), ("archive_reason", Text), ("last_progress_at", Time), ("updated_at", Time),
    ("current_run_id", Text), ("instance_business_key", Text), ("instance_visibility_labels", Json), ("continuations", Int),
    ("import_source", Text), ("imported_at", Time), ("import_dedupe_key", Text), ("details_pruned_at", Time),
    ("cancellation_deadline_at", Time),
];
pub(super) const RUN_SQL: &str = "SELECT r.*,i.current_run_id,i.business_key AS instance_business_key,i.visibility_labels AS instance_visibility_labels,(SELECT COUNT(*) FROM workflow_links l WHERE l.child_workflow_instance_id=r.workflow_instance_id AND l.link_type='continue_as_new') AS continuations FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE i.id=$1 AND r.id=$2 AND r.namespace=$3";
pub(super) const SUMMARY: &[(&str, Column)] = &[
    ("status", Text), ("status_bucket", Text), ("closed_reason", Text), ("archived_at", Time), ("archive_command_id", Text),
    ("archive_reason", Text), ("business_key", Text), ("visibility_labels", Json), ("is_current_run", Flag), ("started_at", Time),
    ("closed_at", Time), ("duration_ms", Int), ("wait_kind", Text), ("wait_reason", Text), ("wait_started_at", Time),
    ("wait_deadline_at", Time), ("open_wait_id", Text), ("resume_source_kind", Text), ("resume_source_id", Text),
    ("next_task_at", Time), ("next_task_id", Text), ("next_task_type", Text), ("next_task_status", Text),
    ("next_task_lease_expires_at", Time), ("liveness_state", Text), ("liveness_reason", Text), ("repair_attention", Flag),
    ("task_problem", Flag), ("exception_count", Int), ("history_event_count", Int), ("history_size_bytes", Int),
    ("history_fan_out", Int), ("continue_as_new_recommended", Flag), ("history_budget_pressure", Text),
    ("sort_timestamp", Time), ("sort_key", Text),
];
pub(super) const SUMMARY_SQL: &str = "SELECT s.*,CASE WHEN s.is_current_run THEN 1 ELSE 0 END AS is_current_run_flag,CASE WHEN s.repair_attention THEN 1 ELSE 0 END AS repair_attention_flag,CASE WHEN s.task_problem THEN 1 ELSE 0 END AS task_problem_flag,CASE WHEN s.continue_as_new_recommended THEN 1 ELSE 0 END AS continue_as_new_recommended_flag FROM workflow_run_summaries s WHERE s.id=$1";
pub(super) const EVENTS: &[(&str, Column)] = &[
    ("id", Text), ("sequence", Int), ("event_type", Text), ("workflow_task_id", Text), ("workflow_command_id", Text),
    ("recorded_at", Time), ("payload", Json),
];
pub(super) const EVENTS_SQL: &str = "SELECT id,sequence,event_type,workflow_task_id,workflow_command_id,recorded_at,payload FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence";
pub(super) const COMMANDS: &[(&str, Column)] = &[
    ("id", Text), ("command_sequence", Int), ("message_sequence", Int), ("command_type", Text), ("target_scope", Text),
    ("requested_workflow_run_id", Text), ("resolved_workflow_run_id", Text), ("target_name", Text), ("payload_codec", Text),
    ("payload", Text), ("source", Text), ("request_id", Text), ("status", Text), ("outcome", Text), ("rejection_reason", Text),
    ("accepted_at", Time), ("applied_at", Time), ("rejected_at", Time),
];
pub(super) const COMMANDS_SQL: &str = "SELECT c.*,COALESCE(s.signal_name,u.update_name) AS target_name FROM workflow_commands c LEFT JOIN workflow_signal_records s ON s.workflow_command_id=c.id AND s.workflow_instance_id=c.workflow_instance_id LEFT JOIN workflow_updates u ON u.workflow_command_id=c.id AND u.workflow_instance_id=c.workflow_instance_id WHERE c.workflow_run_id=$1 ORDER BY c.command_sequence,c.created_at,c.id";
pub(super) const SIGNALS: &[(&str, Column)] = &[
    ("id", Text), ("workflow_command_id", Text), ("command_sequence", Int), ("workflow_sequence", Int), ("signal_name", Text),
    ("signal_wait_id", Text), ("target_scope", Text), ("requested_workflow_run_id", Text), ("resolved_workflow_run_id", Text),
    ("status", Text), ("outcome", Text), ("rejection_reason", Text), ("validation_errors", Json), ("received_at", Time),
    ("applied_at", Time), ("rejected_at", Time), ("closed_at", Time), ("payload_codec", Text), ("arguments", Text),
];
pub(super) const SIGNALS_SQL: &str = "SELECT * FROM workflow_signal_records WHERE workflow_run_id=$1 ORDER BY command_sequence,created_at,id";
pub(super) const UPDATES: &[(&str, Column)] = &[
    ("id", Text), ("workflow_command_id", Text), ("command_sequence", Int), ("workflow_sequence", Int), ("update_name", Text),
    ("status", Text), ("outcome", Text), ("rejection_reason", Text), ("validation_errors", Json), ("failure_id", Text),
    ("accepted_at", Time), ("applied_at", Time), ("rejected_at", Time), ("closed_at", Time), ("payload_codec", Text),
    ("arguments", Text), ("result", Text),
];
pub(super) const UPDATES_SQL: &str = "SELECT * FROM workflow_updates WHERE workflow_run_id=$1 ORDER BY command_sequence,created_at,id";
pub(super) const TASKS: &[(&str, Column)] = &[
    ("id", Text), ("task_type", Text), ("status", Text), ("payload", Json), ("connection", Text), ("queue", Text),
    ("compatibility", Text), ("attempt_count", Int), ("repair_count", Int), ("available_at", Time), ("ready_origin_at", Time), ("leased_at", Time),
    ("lease_owner", Text), ("lease_expires_at", Time), ("last_dispatch_attempt_at", Time), ("last_dispatched_at", Time),
    ("last_dispatch_error", Text), ("last_claim_failed_at", Time), ("last_claim_error", Text), ("repair_available_at", Time),
    ("created_at", Time),
];
pub(super) const TASKS_SQL: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 ORDER BY created_at,id";
pub(super) const EXECUTIONS: &[(&str, Column)] = &[
    ("id", Text), ("sequence", Int), ("activity_class", Text), ("activity_type", Text), ("status", Text), ("payload_codec", Text),
    ("arguments", Text), ("result", Text), ("connection", Text), ("queue", Text), ("attempt_count", Int),
    ("current_attempt_id", Text), ("retry_policy", Json), ("parallel_group_path", Json), ("activity_options", Json),
    ("started_at", Time), ("closed_at", Time), ("last_heartbeat_at", Time), ("created_at", Time),
];
pub(super) const EXECUTIONS_SQL: &str = "SELECT * FROM activity_executions WHERE workflow_run_id=$1 ORDER BY sequence,created_at,id";
pub(super) const ATTEMPTS: &[(&str, Column)] = &[
    ("id", Text), ("activity_execution_id", Text), ("workflow_task_id", Text), ("attempt_number", Int), ("status", Text),
    ("lease_owner", Text), ("started_at", Time), ("last_heartbeat_at", Time), ("lease_expires_at", Time), ("closed_at", Time),
    ("worker_attempt_id", Text),
];
pub(super) const ATTEMPTS_SQL: &str = "SELECT * FROM activity_attempts WHERE workflow_run_id=$1 ORDER BY attempt_number,created_at,id";
pub(super) const FAILURES: &[(&str, Column)] = &[
    ("id", Text), ("source_kind", Text), ("source_id", Text), ("propagation_kind", Text), ("failure_category", Text),
    ("non_retryable", Flag), ("handled", Flag), ("exception_class", Text), ("message", Text), ("file", Text), ("line", Int),
    ("trace_preview", Text), ("created_at", Time),
];
pub(super) const FAILURES_SQL: &str = "SELECT f.*,CASE WHEN f.non_retryable THEN 1 ELSE 0 END AS non_retryable_flag,CASE WHEN f.handled THEN 1 ELSE 0 END AS handled_flag FROM workflow_failures f WHERE f.workflow_run_id=$1 ORDER BY f.created_at,f.id";
pub(super) const LINKS: &[(&str, Column)] = &[
    ("id", Text), ("link_type", Text), ("sequence", Int), ("parent_workflow_instance_id", Text), ("parent_workflow_run_id", Text),
    ("child_workflow_instance_id", Text), ("child_workflow_run_id", Text), ("is_primary_parent", Flag), ("created_at", Time),
    ("run_number", Int), ("workflow_type", Text), ("workflow_class", Text), ("status", Text), ("closed_reason", Text),
];
// A related run of another namespace is never exported, whatever a link
// row says (Server #765); a command's signal or update must share its
// instance.
pub(super) const PARENTS_SQL: &str = "SELECT l.*,CASE WHEN l.is_primary_parent THEN 1 ELSE 0 END AS is_primary_parent_flag,r.run_number,r.workflow_type,r.workflow_class,r.status,r.closed_reason FROM workflow_links l LEFT JOIN workflow_runs r ON r.id=l.parent_workflow_run_id WHERE l.child_workflow_run_id=$1 AND (r.id IS NULL OR r.namespace=(SELECT m.namespace FROM workflow_runs m WHERE m.id=l.child_workflow_run_id)) ORDER BY l.created_at,l.id";
pub(super) const CHILDREN_SQL: &str = "SELECT l.*,CASE WHEN l.is_primary_parent THEN 1 ELSE 0 END AS is_primary_parent_flag,r.run_number,r.workflow_type,r.workflow_class,r.status,r.closed_reason FROM workflow_links l LEFT JOIN workflow_runs r ON r.id=l.child_workflow_run_id WHERE l.parent_workflow_run_id=$1 AND l.link_type='continue_as_new' AND (r.id IS NULL OR r.namespace=(SELECT m.namespace FROM workflow_runs m WHERE m.id=l.parent_workflow_run_id)) ORDER BY l.created_at,l.id";

/// The rows `forRun` reads for one run.
#[derive(Default)]
pub(super) struct Rows {
    pub(super) run: Value,
    pub(super) summary: Option<Value>,
    pub(super) events: Vec<Value>,
    pub(super) commands: Vec<Value>,
    pub(super) signals: Vec<Value>,
    pub(super) updates: Vec<Value>,
    pub(super) tasks: Vec<Value>,
    pub(super) executions: Vec<Value>,
    pub(super) attempts: Vec<Value>,
    pub(super) failures: Vec<Value>,
    pub(super) parents: Vec<Value>,
    pub(super) children: Vec<Value>,
    /// The run's `workflow_run_waits` rows in display order.
    pub(super) waits: Vec<Value>,
    /// The memo projection.
    pub(super) memo: Value,
    /// `MemoPayload::mapEnvelope`, null when the run has no memo.
    pub(super) memo_payload: Value,
    pub(super) search_attributes: Value,
    pub(super) task_problem_badge: Value,
    pub(super) workflow_turns: Option<super::workflow_turns::ExportProjection>,
}

/// `DW_V2_HISTORY_EXPORT_SIGNING_KEY` and its optional key id.
pub(super) struct Signing {
    pub(super) key: String,
    pub(super) key_id: Option<String>,
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn or(first: &Value, second: &Value) -> Value {
    if first.is_null() { second.clone() } else { first.clone() }
}

/// `payloadBlob`: an inline payload string or an envelope's blob.
fn payload_blob(payload: &Value) -> Option<&str> {
    match payload {
        Value::String(blob) if !blob.is_empty() => stored_envelope(blob).is_none().then_some(blob.as_str()),
        Value::Object(fields) => fields.get("blob").and_then(text),
        _ => None,
    }
}

/// `externalStorageEnvelope`. Native's envelope carries a validated runtime
/// `external_payload` reference where PHP's carries `external_storage`
/// (Server #1366). The manifest reads the bundle after stored references
/// became envelopes, so it must recognise both shapes.
fn external_envelope(payload: &Value) -> Option<Value> {
    match payload {
        Value::String(blob) if !blob.is_empty() => stored_envelope(blob),
        Value::Object(fields) if fields.get("external_storage").is_some_and(Value::is_object) => Some(payload.clone()),
        Value::Object(fields)
            if fields.get("external_payload").is_some_and(|reference| crate::external_payload::Reference::validate(reference).is_ok()) =>
        {
            Some(payload.clone())
        }
        _ => None,
    }
}

fn payload_available(payload: &Value) -> bool {
    payload_blob(payload).is_some() || external_envelope(payload).is_some()
}

/// `payloadValue`: an external reference's envelope, an inline payload, or null.
fn payload_value(payload: Value) -> Value {
    if let Some(envelope) = external_envelope(&payload) {
        return envelope;
    }
    if payload_blob(&payload).is_some() { payload } else { Value::Null }
}

/// `normalizeStoredPayloadReferences`.
fn normalize(value: &mut Value) {
    match value {
        Value::String(blob) if !blob.is_empty() => {
            if let Some(envelope) = stored_envelope(blob) {
                *value = envelope;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        Value::Object(fields) => fields.values_mut().for_each(normalize),
        _ => {}
    }
}

/// A stored map, or an empty one.
fn map_or_empty(value: Value) -> Value {
    if value.is_null() { json!({}) } else { value }
}

fn workflow(rows: &Rows) -> Value {
    let run = &rows.run;
    let summary = rows.summary.clone().unwrap_or(Value::Null);
    let continued = run["continuations"].as_i64().is_some_and(|count| count > 0);
    let status = text(&run["status"]).unwrap_or_default();
    json!({
        "instance_id": run["workflow_instance_id"], "run_id": run["id"], "run_number": run["run_number"],
        "is_current_run": run["current_run_id"] == run["id"], "current_run_id": run["current_run_id"],
        "current_run_source": if continued { "continue_as_new_lineage" } else { "run_order_fallback" },
        "workflow_type": run["workflow_type"], "workflow_class": run["workflow_class"],
        "source_runtime": "standalone_server", "source_process_class": "server_http_node",
        "business_key": or(&or(&summary["business_key"], &run["business_key"]), &run["instance_business_key"]),
        "visibility_labels": map_or_empty(or(&or(&summary["visibility_labels"], &run["visibility_labels"]), &run["instance_visibility_labels"])),
        "memo": rows.memo, "memo_payload": rows.memo_payload, "search_attributes": rows.search_attributes,
        "status": status, "status_bucket": super::visibility::status_bucket(status).ok(),
        "closed_reason": or(&summary["closed_reason"], &run["closed_reason"]),
        "archived_at": or(&summary["archived_at"], &run["archived_at"]),
        "archive_command_id": or(&summary["archive_command_id"], &run["archive_command_id"]),
        "archive_reason": or(&summary["archive_reason"], &run["archive_reason"]),
        "compatibility": run["compatibility"], "connection": run["connection"], "queue": run["queue"],
        "last_history_sequence": run["last_history_sequence"], "seen_through": run["seen_through"],
        "started_at": or(&summary["started_at"], &run["started_at"]),
        "closed_at": or(&summary["closed_at"], &run["closed_at"]),
        "last_progress_at": run["last_progress_at"],
        "details_state": if run["details_pruned_at"].is_null() { "retained" } else { "pruned" },
        "details_pruned_at": run["details_pruned_at"],
    })
}

fn payloads(run: &mut Value) -> Value {
    let (arguments, result) = (run["arguments"].take(), run["output"].take());
    let codec = text(&run["payload_codec"]).unwrap_or("avro");
    let output = !result.is_null();
    let mut payloads = json!({
        "codec": codec,
        "arguments": {"available": !arguments.is_null(), "data": null},
        "output": {"available": output, "codec": output.then(|| text(&run["output_payload_codec"]).unwrap_or(codec)), "data": null},
    });
    payloads["arguments"]["data"] = payload_value(arguments);
    payloads["output"]["data"] = payload_value(result);
    payloads
}

fn summary(rows: &Rows) -> Value {
    let Some(summary) = &rows.summary else {
        return Value::Null;
    };
    let mut projected = Map::new();
    for field in [
        "status", "status_bucket", "closed_reason", "archived_at", "archive_command_id", "archive_reason", "business_key",
    ] {
        projected.insert(field.into(), summary[field].clone());
    }
    projected.insert("visibility_labels".into(), map_or_empty(summary["visibility_labels"].clone()));
    projected.insert("search_attributes".into(), rows.search_attributes.clone());
    for field in [
        "is_current_run", "started_at", "closed_at", "duration_ms", "wait_kind", "wait_reason", "wait_started_at",
        "wait_deadline_at", "open_wait_id", "resume_source_kind", "resume_source_id", "next_task_at", "next_task_id",
        "next_task_type", "next_task_status", "next_task_lease_expires_at", "liveness_state", "liveness_reason",
        "repair_attention", "task_problem",
    ] {
        projected.insert(field.into(), summary[field].clone());
    }
    projected.insert("task_problem_badge".into(), rows.task_problem_badge.clone());
    for field in ["exception_count", "history_event_count", "history_size_bytes", "history_fan_out"] {
        projected.insert(field.into(), json!(summary[field].as_i64().unwrap_or(0)));
    }
    projected.insert("continue_as_new_recommended".into(), summary["continue_as_new_recommended"].clone());
    projected.insert(
        "history_budget_pressure".into(),
        json!(text(&summary["history_budget_pressure"]).unwrap_or("ok")),
    );
    projected.insert("sort_timestamp".into(), summary["sort_timestamp"].clone());
    projected.insert("sort_key".into(), summary["sort_key"].clone());
    Value::Object(projected)
}

fn history_event(mut event: Value) -> Value {
    let mut payload = map_or_empty(event["payload"].take());
    normalize(&mut payload);
    let mut view = json!({"id": event["id"], "sequence": event["sequence"], "type": event["event_type"],
        "workflow_task_id": event["workflow_task_id"], "workflow_command_id": event["workflow_command_id"],
        "recorded_at": event["recorded_at"], "payload": null});
    view["payload"] = payload;
    view
}

/// `command`: native records no caller, principal or request context.
fn command(mut row: Value) -> Value {
    let external = row["payload"].as_str().is_some_and(|payload| stored_envelope(payload).is_some());
    let rejected = row["status"] == "rejected";
    let mut view = json!({"id": row["id"], "sequence": row["command_sequence"], "message_sequence": row["message_sequence"],
        "type": row["command_type"], "target_scope": row["target_scope"],
        "requested_run_id": row["requested_workflow_run_id"], "resolved_run_id": row["resolved_workflow_run_id"],
        "target_name": if external { Value::Null } else { row["target_name"].clone() },
        "payload_codec": row["payload_codec"], "payload": null, "source": row["source"],
        "context": [], "caller_label": null, "principal_type": null, "principal_id": null, "principal_label": null,
        "auth_status": null, "auth_method": null, "request_method": null, "request_path": null,
        "request_route_name": null, "request_fingerprint": null, "request_id": row["request_id"], "correlation_id": null,
        "status": row["status"], "outcome": row["outcome"],
        "reason": if rejected || !external { row["rejection_reason"].clone() } else { Value::Null },
        "rejection_reason": row["rejection_reason"], "validation_errors": {},
        "accepted_at": row["accepted_at"], "applied_at": row["applied_at"], "rejected_at": row["rejected_at"]});
    view["payload"] = payload_value(row["payload"].take());
    view
}

fn signal(mut row: Value) -> Value {
    let mut view = json!({"id": row["id"], "command_id": row["workflow_command_id"], "command_sequence": row["command_sequence"],
        "workflow_sequence": row["workflow_sequence"], "name": row["signal_name"], "signal_wait_id": row["signal_wait_id"],
        "target_scope": row["target_scope"], "requested_run_id": row["requested_workflow_run_id"],
        "resolved_run_id": row["resolved_workflow_run_id"], "status": row["status"], "outcome": row["outcome"],
        "rejection_reason": row["rejection_reason"], "validation_errors": map_or_empty(row["validation_errors"].take()),
        "received_at": row["received_at"], "applied_at": row["applied_at"], "rejected_at": row["rejected_at"],
        "closed_at": row["closed_at"], "payload_codec": row["payload_codec"], "arguments": null});
    view["arguments"] = payload_value(row["arguments"].take());
    view
}

fn update(mut row: Value) -> Value {
    let mut view = json!({"id": row["id"], "command_id": row["workflow_command_id"], "command_sequence": row["command_sequence"],
        "workflow_sequence": row["workflow_sequence"], "name": row["update_name"], "status": row["status"],
        "outcome": row["outcome"], "rejection_reason": row["rejection_reason"],
        "validation_errors": map_or_empty(row["validation_errors"].take()), "failure_id": row["failure_id"],
        "accepted_at": row["accepted_at"], "applied_at": row["applied_at"], "rejected_at": row["rejected_at"],
        "closed_at": row["closed_at"], "payload_codec": row["payload_codec"],
        "arguments": null, "result": null});
    view["arguments"] = payload_value(row["arguments"].take());
    view["result"] = payload_value(row["result"].take());
    view
}

fn task(mut task: Value) -> Value {
    if let Some(fields) = task.as_object_mut() {
        let kind = fields.remove("task_type").unwrap_or(Value::Null);
        fields.insert("type".into(), kind);
        let payload = map_or_empty(fields["payload"].take());
        fields.insert("payload".into(), payload);
    }
    task
}

/// `activityState` for an execution, from its typed history and row.
fn activity(mut execution: Value, events: &[Value], attempts: &[Value]) -> Value {
    let (arguments, result) = (execution["arguments"].take(), execution["result"].take());
    let id = &execution["id"];
    let mut types: Vec<&str> = Vec::new();
    for event in events {
        let kind = event["event_type"].as_str().unwrap_or_default();
        if ACTIVITY_EVENTS.contains(&kind) && &event["payload"]["activity_execution_id"] == id && !types.contains(&kind) {
            types.push(kind);
        }
    }
    let status = text(&execution["status"]).unwrap_or("pending");
    let open = matches!(status, "pending" | "running");
    let (authority, unsupported) = if !types.is_empty() {
        ("typed_history", None)
    } else if open {
        ("mutable_open_fallback", None)
    } else {
        ("unsupported_terminal_history", Some("terminal_activity_history_missing"))
    };
    let typed = authority == "typed_history";
    let attempts: Vec<Value> = attempts
        .iter()
        .filter(|attempt| &attempt["activity_execution_id"] == id)
        .map(|attempt| {
            json!({"id": attempt["id"], "worker_attempt_id": attempt["worker_attempt_id"], "activity_execution_id": id,
                "workflow_task_id": attempt["workflow_task_id"], "attempt_number": attempt["attempt_number"],
                "status": attempt["status"], "lease_owner": attempt["lease_owner"], "started_at": attempt["started_at"],
                "last_heartbeat_at": attempt["last_heartbeat_at"], "last_heartbeat_progress": null,
                "lease_expires_at": attempt["lease_expires_at"], "closed_at": attempt["closed_at"]})
        })
        .collect();
    let terminal_hidden = unsupported.is_some();
    let mut view = json!({"id": id, "idempotency_key": id, "sequence": execution["sequence"], "activity_type": execution["activity_type"],
        "activity_class": execution["activity_class"], "execution_mode": execution["activity_options"]["execution_mode"],
        "local_activity": false, "payload_codec": execution["payload_codec"], "status": status,
        "source_status": status, "history_authority": authority, "diagnostic_only": !typed,
        "history_event_types": types, "history_unsupported_reason": unsupported, "reused_from_run_id": null,
        "reused_activity_execution_id": null, "reused_recorded_at": null,
        "row_status": if typed { Value::Null } else { json!(status) },
        "parallel_group_kind": null, "parallel_group_id": null, "parallel_group_base_sequence": null,
        "parallel_group_size": null, "parallel_group_index": null,
        "parallel_group_path": or(&execution["parallel_group_path"], &json!([])),
        "connection": execution["connection"], "queue": execution["queue"], "retry_policy": execution["retry_policy"],
        "attempt_count": execution["attempt_count"].as_i64().unwrap_or(0), "current_attempt_id": execution["current_attempt_id"],
        "current_worker_attempt_id": null, "arguments": null,
        "result": null,
        "created_at": execution["created_at"], "started_at": execution["started_at"],
        "last_heartbeat_at": execution["last_heartbeat_at"], "last_heartbeat_progress": null,
        "closed_at": if terminal_hidden { Value::Null } else { execution["closed_at"].clone() }, "attempts": attempts});
    view["arguments"] = payload_value(arguments);
    if !terminal_hidden {
        view["result"] = payload_value(result);
    }
    view
}

/// Timers rebuilt from their typed history, in scheduling order.
fn timers(events: &[Value]) -> Vec<Value> {
    let mut timers: Vec<(String, Value, Vec<String>)> = Vec::new();
    for event in events {
        let kind = event["event_type"].as_str().unwrap_or_default();
        if !matches!(kind, "TimerScheduled" | "TimerFired" | "TimerCancelled") {
            continue;
        }
        let payload = &event["payload"];
        let Some(timer_id) = text(&payload["timer_id"]).map(str::to_owned) else {
            continue;
        };
        if kind == "TimerScheduled" && !timers.iter().any(|(id, _, _)| *id == timer_id) {
            timers.push((timer_id.clone(), json!({"id": timer_id, "sequence": payload["sequence"], "status": "pending",
                "delay_seconds": payload["delay_seconds"], "fire_at": payload["fire_at"], "fired_at": null,
                "cancelled_at": null, "created_at": event["recorded_at"], "timer_kind": payload["timer_kind"],
                "condition_wait_id": payload["condition_wait_id"], "condition_key": payload["condition_key"],
                "condition_definition_fingerprint": payload["condition_definition_fingerprint"],
                "signal_wait_id": payload["signal_wait_id"], "signal_name": payload["signal_name"]}), Vec::new()));
        }
        let Some((_, timer, types)) = timers.iter_mut().find(|(id, _, _)| *id == timer_id) else {
            continue;
        };
        if !types.iter().any(|seen| seen == kind) {
            types.push(kind.to_owned());
        }
        match kind {
            "TimerFired" => {
                timer["status"] = json!("fired");
                timer["fired_at"] = or(&payload["fired_at"], &event["recorded_at"]);
            }
            "TimerCancelled" => {
                timer["status"] = json!("cancelled");
                timer["cancelled_at"] = or(&payload["cancelled_at"], &event["recorded_at"]);
            }
            _ => {}
        }
    }
    timers
        .into_iter()
        .map(|(_, mut timer, types)| {
            timer["source_status"] = timer["status"].clone();
            timer["history_authority"] = json!("typed_history");
            timer["diagnostic_only"] = json!(false);
            timer["history_event_types"] = json!(types);
            timer["history_unsupported_reason"] = Value::Null;
            timer["row_status"] = Value::Null;
            timer
        })
        .collect()
}

/// PHP's built-in throwables, which `FailureFactory::replayResolution`
/// always resolves from a failure's recorded class.
const PHP_THROWABLES: &[&str] = &[
    "Exception", "ErrorException", "Error", "TypeError", "ValueError", "ArithmeticError", "DivisionByZeroError",
    "ArgumentCountError", "AssertionError", "CompileError", "ParseError", "UnhandledMatchError", "JsonException",
    "RuntimeException", "LogicException", "BadFunctionCallException", "BadMethodCallException", "DomainException",
    "InvalidArgumentException", "LengthException", "OutOfRangeException", "OutOfBoundsException", "OverflowException",
    "RangeException", "UnderflowException", "UnexpectedValueException",
];

/// `FailureFactory::replayResolution` for a recorded class: a PHP built-in
/// throwable resolves as recorded; native knows no other PHP class.
fn exception_resolution(class: &Value) -> (Value, Value) {
    match class.as_str().map(|class| class.trim_start_matches('\\')) {
        Some(class) if PHP_THROWABLES.contains(&class) => (json!(class), json!("recorded_class")),
        _ => (Value::Null, json!("unresolved")),
    }
}

fn failure(row: &Value) -> Value {
    let class = super::failure_commands::recorded_class(row["exception_class"].as_str().map(str::to_owned));
    let (resolved, source) = exception_resolution(&json!(class));
    json!({"id": row["id"], "source_kind": row["source_kind"], "source_id": row["source_id"],
        "propagation_kind": row["propagation_kind"], "failure_category": row["failure_category"],
        "non_retryable": row["non_retryable"], "handled": row["handled"], "history_authority": "typed_history",
        "diagnostic_only": false, "exception_type": null, "exception_class": class,
        "exception_resolved_class": resolved, "exception_resolution_source": source, "exception_resolution_error": null,
        "exception_replay_blocked": false, "message": row["message"], "file": row["file"], "line": row["line"],
        "trace_preview": row["trace_preview"], "created_at": row["created_at"]})
}

/// `parentLinks` and `childLinks`: `row` is the link with the related run.
fn link(row: &Value, run: &Value, parent: bool) -> Value {
    let (parent_instance, parent_run, child_instance, child_run) = if parent {
        (&row["parent_workflow_instance_id"], &row["parent_workflow_run_id"], &run["workflow_instance_id"], &run["id"])
    } else {
        (&run["workflow_instance_id"], &run["id"], &row["child_workflow_instance_id"], &row["child_workflow_run_id"])
    };
    let status = text(&row["status"]).unwrap_or_default();
    json!({"id": row["id"], "type": row["link_type"], "parent_workflow_instance_id": parent_instance,
        "parent_workflow_run_id": parent_run, "child_workflow_instance_id": child_instance,
        "child_workflow_run_id": child_run, "child_call_id": null, "sequence": row["sequence"],
        "is_primary_parent": row["is_primary_parent"], "run_number": row["run_number"],
        "workflow_type": row["workflow_type"], "class": row["workflow_class"], "status": row["status"],
        "status_bucket": super::visibility::status_bucket(status).ok(), "closed_reason": row["closed_reason"],
        "created_at": row["created_at"], "history_authority": "typed_history", "diagnostic_only": false})
}

fn encoding(codec: &str) -> &'static str {
    match codec {
        "avro" => "base64-avro-single-object",
        "workflow-serializer-y" | "Workflow\\Serializers\\Y" => "php-serialized-escaped",
        "workflow-serializer-base64" | "Workflow\\Serializers\\Base64" => "php-serialized-base64",
        _ => "opaque-string",
    }
}

/// `Avro::payloadMetadata` for one blob.
fn avro_metadata(blob: &str, entry: &mut Map<String, Value>) {
    let Ok(bytes) = STANDARD.decode(blob) else {
        let json = serde_json::from_str::<Value>(blob).is_ok();
        entry.insert("diagnostic".into(), json!(if json { "json_bytes_labeled_avro" } else { "invalid_base64" }));
        return;
    };
    if bytes.is_empty() {
        entry.insert("diagnostic".into(), json!("empty_payload"));
        return;
    }
    entry.insert("avro_prefix_hex".into(), json!(hex(&bytes[..bytes.len().min(2)])));
    if !bytes.starts_with(&[0xc3, 0x01]) {
        entry.insert("diagnostic".into(), json!("invalid_single_object_magic"));
        return;
    }
    entry.insert("avro_framing".into(), json!("single_object"));
    let fingerprint = hex(&bytes[2..bytes.len().min(10)]);
    entry.insert("writer_schema_fingerprint".into(), json!(format!("crc64-avro:{fingerprint}")));
    if fingerprint == VALUE_FINGERPRINT {
        entry.insert("writer_schema".into(), json!(crate::codec::VALUE_SCHEMA.trim()));
    } else {
        entry.insert("diagnostic".into(), json!("unsupported_payload_schema"));
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `addPayloadManifestEntry`. Native applies no redaction.
fn manifest_entry(path: String, codec: Option<&str>, payload: &Value) -> Value {
    let codec = codec.filter(|codec| !codec.is_empty()).unwrap_or("avro");
    let mut entry = Map::new();
    for (key, value) in [
        ("path", json!(path)),
        ("codec", json!(codec)),
        ("available", json!(payload_available(payload))),
        ("redacted", json!(false)),
        ("encoding", json!(encoding(codec))),
        ("avro_framing", Value::Null),
        ("avro_prefix_hex", Value::Null),
        ("writer_schema", Value::Null),
        ("writer_schema_fingerprint", Value::Null),
        ("diagnostic", Value::Null),
    ] {
        entry.insert(key.into(), value);
    }
    if !payload_available(payload) {
        entry.insert("diagnostic".into(), json!("payload_unavailable"));
    } else if let Some(envelope) = external_envelope(payload) {
        entry.insert("codec".into(), json!(text(&envelope["codec"]).unwrap_or(codec)));
        entry.insert("encoding".into(), json!("external-storage-reference"));
        entry.insert("diagnostic".into(), json!("external_storage_reference"));
    } else if let Some(blob) = payload_blob(payload) {
        if codec == "avro" {
            avro_metadata(blob, &mut entry);
        }
    } else {
        entry.insert("diagnostic".into(), json!("payload_missing"));
    }
    Value::Object(entry)
}

/// `payloadManifest`.
fn manifest(bundle: &Value) -> Value {
    let run_codec = text(&bundle["payloads"]["codec"]).unwrap_or("avro");
    let output_codec = text(&bundle["payloads"]["output"]["codec"]).unwrap_or(run_codec);
    let mut entries = vec![
        manifest_entry("workflow.memo_payload".into(), Some("avro"), &bundle["workflow"]["memo_payload"]),
        manifest_entry("payloads.arguments.data".into(), Some(run_codec), &bundle["payloads"]["arguments"]["data"]),
        manifest_entry("payloads.output.data".into(), Some(output_codec), &bundle["payloads"]["output"]["data"]),
    ];
    let section = |name: &str| bundle[name].as_array().into_iter().flatten().enumerate();
    for (index, event) in section("history_events") {
        let kind = event["type"].as_str().unwrap_or_default();
        let payload = &event["payload"];
        let fields: &[&str] = match kind {
            "WorkflowCompleted" => &["output"],
            "ChildRunCompleted" => &["output", "result"],
            "ChildWorkflowScheduled" if payload.get("arguments").is_some_and(|value| !value.is_null()) => &["arguments"],
            _ => continue,
        };
        let codec = text(&payload["payload_codec"]).or((kind == "WorkflowCompleted").then_some(output_codec));
        for field in fields {
            entries.push(manifest_entry(format!("history_events.{index}.payload.{field}"), codec, &payload[*field]));
        }
    }
    for (index, row) in section("commands") {
        entries.push(manifest_entry(format!("commands.{index}.payload"), text(&row["payload_codec"]), &row["payload"]));
    }
    for (index, row) in section("signals") {
        entries.push(manifest_entry(format!("signals.{index}.arguments"), text(&row["payload_codec"]), &row["arguments"]));
    }
    for (index, row) in section("updates") {
        for field in ["arguments", "result"] {
            entries.push(manifest_entry(format!("updates.{index}.{field}"), text(&row["payload_codec"]), &row[field]));
        }
    }
    for (index, row) in section("activities") {
        let codec = text(&row["payload_codec"]).or(Some(run_codec));
        for field in ["arguments", "result"] {
            entries.push(manifest_entry(format!("activities.{index}.{field}"), codec, &row[field]));
        }
    }
    json!({"version": 1, "entries": entries})
}

/// `collectCodecSchemas`: every native payload is Avro.
fn codec_schemas() -> Value {
    json!({"avro": {"encoding": "base64-avro-single-object", "framing": "single_object", "magic_hex": "c301",
        "current_fingerprint": VALUE_FINGERPRINT,
        "writer_schemas": {VALUE_FINGERPRINT: {"schema": crate::codec::VALUE_SCHEMA.trim(),
            "fingerprint": format!("crc64-avro:{VALUE_FINGERPRINT}")}}}})
}

/// `withIntegrity`: SHA-256, and HMAC-SHA-256 when a key is configured, over
/// the bundle's canonical JSON: objects key-sorted, lists in order, slashes
/// unescaped, zero fractions kept, and non-ASCII text escaped. The SDKs
/// compute the same from the file.
fn integrity(bundle: &Value, signing: Option<&Signing>) -> Value {
    let mut digests = Digests::new(signing);
    digests.add(bundle);
    let (checksum, signature) = digests.finish();
    json!({"canonicalization": "json-recursive-ksort-v1", "checksum_algorithm": "sha256", "checksum": checksum,
        "signature_algorithm": signing.map(|_| "hmac-sha256"), "signature": signature,
        "key_id": signing.and_then(|signing| signing.key_id.clone())})
}

/// The digests of a value's canonical JSON, computed while it is written, so
/// the text is never in memory as a whole.
struct Digests {
    text: String,
    checksum: Sha256,
    signature: Option<Hmac<Sha256>>,
}

impl Digests {
    fn new(signing: Option<&Signing>) -> Self {
        let signature = signing.map(|signing| Hmac::new_from_slice(signing.key.as_bytes()).expect("HMAC takes any key length"));
        Self { text: String::new(), checksum: Sha256::new(), signature }
    }

    fn add(&mut self, value: &Value) {
        use super::php_value::{CANONICAL, decode, encode_string};
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_unstable_by_key(|(name, _)| *name);
                self.text.push('{');
                for (index, (name, value)) in fields.into_iter().enumerate() {
                    if index > 0 {
                        self.text.push(',');
                    }
                    encode_string(&mut self.text, name, CANONICAL);
                    self.text.push(':');
                    self.add(value);
                }
                self.text.push('}');
            }
            Value::Array(items) => {
                self.text.push('[');
                for (index, value) in items.iter().enumerate() {
                    if index > 0 {
                        self.text.push(',');
                    }
                    self.add(value);
                }
                self.text.push(']');
            }
            Value::String(text) => encode_string(&mut self.text, text, CANONICAL),
            Value::Number(number) => {
                self.text.push_str(&decode(number.to_string().as_bytes()).expect("a JSON number").encode(CANONICAL));
            }
            Value::Bool(_) | Value::Null => self.text.push_str(&value.to_string()),
        }
        if self.text.len() >= 65_536 {
            self.digest();
        }
    }

    fn digest(&mut self) {
        self.checksum.update(self.text.as_bytes());
        if let Some(signature) = &mut self.signature {
            signature.update(self.text.as_bytes());
        }
        self.text.clear();
    }

    fn finish(mut self) -> (String, Option<String>) {
        self.digest();
        (hex(&self.checksum.finalize()), self.signature.map(|signature| hex(&signature.finalize().into_bytes())))
    }
}

/// `HistoryExport::forRun`.
/// Moves the rows into the bundle, so a large history isn't in memory twice.
pub(super) fn bundle(mut rows: Rows, exported_at: &str, signing: Option<&Signing>) -> Value {
    let run = &rows.run;
    let terminal = matches!(run["status"].as_str(), Some("completed" | "failed" | "cancelled" | "terminated"));
    // Retention cleanup deletes a pruned run's history (Core 2.17.0), so its
    // export never claims to be complete.
    let pruned_at = text(&run["details_pruned_at"]);
    let progress = or(&run["last_progress_at"], &run["updated_at"]);
    let mut dedupe_key = format!(
        "{}:{}:{}",
        text(&run["id"]).unwrap_or_default(),
        run["last_history_sequence"].as_i64().unwrap_or(0),
        text(&progress).unwrap_or("unknown")
    );
    // Pruning leaves the sequence and progress time unchanged, so the key is
    // marked: a post-prune export must not match the earlier full export.
    if let Some(pruned_at) = pruned_at {
        dedupe_key.push_str(":details-pruned:");
        dedupe_key.push_str(pruned_at);
    }
    let timers = timers(&rows.events);
    let activity_failure_views: BTreeMap<_, _> = rows.events.iter().filter_map(|event| {
        let payload = &event["payload"];
        let id = payload["failure_id"].as_str()?;
        activity_failure_view(event["event_type"].as_str()?, payload).map(|view| (id, view))
    }).collect();
    let failures: Vec<Value> = rows.failures.iter().map(|row| {
        let mut view = failure(row);
        if let Some(kind) = row["id"].as_str().and_then(|id| activity_failure_views.get(id)) {
            kind.write(&mut view);
        }
        view
    }).collect();
    let codec = crate::codec::ValueCodec::new().ok();
    let timeline = super::export_timeline::timeline(&rows, &timers, &failures, codec.as_ref(), super::previews::shown);
    let waits = super::export_waits::waits(&rows, &timers);
    let links = json!({"projection_source": "workflow_run_lineage_entries_rebuilt",
        "parents": rows.parents.iter().map(|row| link(row, run, true)).collect::<Vec<_>>(),
        "children": rows.children.iter().map(|row| link(row, run, false)).collect::<Vec<_>>()});
    let (workflow, summary) = (workflow(&rows), summary(&rows));
    let activities = std::mem::take(&mut rows.executions).into_iter()
        .map(|execution| activity(execution, &rows.events, &rows.attempts)).collect();
    let mut bundle = json!({
        "schema": SCHEMA, "schema_version": Revision::Legacy as i64, "exported_at": exported_at, "dedupe_key": dedupe_key,
        "history_complete": terminal && pruned_at.is_none(), "workflow": workflow, "payloads": null, "summary": summary,
        "selected_run": {"waits_projection_source": "workflow_run_waits",
            "timeline_projection_source": "workflow_run_timeline_entries_rebuilt",
            "timers_projection_source": "workflow_run_timer_entries_rebuilt", "timers_projection_rebuild_reasons": [],
            "lineage_projection_source": "workflow_run_lineage_entries_rebuilt"},
        "history_events": [], "waits": [], "timeline": [], "linked_intakes_scope": "selected_run", "linked_intakes": [],
        "commands": [], "signals": [], "updates": [], "tasks": [], "activities": [], "timers": [], "failures": [], "links": links,
        "redaction": {"applied": false, "policy": null, "paths": []},
        "codec_schemas": codec_schemas(),
    });
    bundle["payloads"] = payloads(&mut rows.run);
    for (name, items) in [
        ("history_events", rows.events.into_iter().map(history_event).collect()), ("waits", waits), ("timeline", timeline),
        ("commands", rows.commands.into_iter().map(command).collect()), ("signals", rows.signals.into_iter().map(signal).collect()),
        ("updates", rows.updates.into_iter().map(update).collect()), ("tasks", rows.tasks.into_iter().map(task).collect()),
        ("activities", activities), ("timers", timers), ("failures", failures),
    ] {
        bundle[name] = Value::Array(items);
    }
    bundle["payload_manifest"] = manifest(&bundle);
    if let Some(turns) = &rows.workflow_turns {
        bundle["schema_version"] = json!(Revision::WorkflowTurns as i64);
        bundle["workflow_task_turns"] = json!(turns.turns);
        bundle["workflow_task_turn_inputs"] = json!(turns.inputs);
        if let Some(open) = &turns.open {
            bundle["workflow_task_open_turn"] = json!(open);
        }
        if !turns.group_wakes.is_empty() {
            bundle["workflow_task_group_wakes"] = json!(turns.group_wakes);
        }
        for task in bundle["tasks"].as_array_mut().into_iter().flatten() {
            super::workflow_turns::remove_local_claim_fields(&mut task["payload"]);
        }
        // An advancing turn can close without appending an event.
        let projection_digest = turn_projection_digest(&bundle);
        bundle["dedupe_key"] = json!(format!("{dedupe_key}:turns:{projection_digest}"));
    }
    bundle["integrity"] = integrity(&bundle, signing);
    bundle
}

fn turn_projection(bundle: &Value) -> Value {
    let mut projection = vec![bundle["workflow_task_turns"].clone(), bundle["workflow_task_turn_inputs"].clone()];
    if let Some(open) = bundle.get("workflow_task_open_turn") {
        projection.push(open.clone());
    }
    if let Some(wakes) = bundle.get("workflow_task_group_wakes") {
        projection.push(wakes.clone());
    }
    Value::Array(projection)
}

/// The digest of a bundle's turns, which its deduplication key ends with.
pub(super) fn turn_projection_digest(bundle: &Value) -> String {
    let mut digests = Digests::new(None);
    digests.add(&turn_projection(bundle));
    digests.finish().0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob(value: crate::codec::Value) -> String {
        crate::codec::ValueCodec::new().unwrap().encode(&value).unwrap()
    }

    #[test]
    fn manifest_reads_the_single_object_frame() {
        let encoded = blob(crate::codec::Value::Long(1));
        let entry = manifest_entry("payloads.arguments.data".into(), Some("avro"), &json!(encoded));
        assert_eq!(entry["avro_framing"], "single_object");
        assert_eq!(entry["avro_prefix_hex"], "c301");
        assert_eq!(entry["writer_schema_fingerprint"], format!("crc64-avro:{VALUE_FINGERPRINT}"));
        assert!(entry["diagnostic"].is_null());
        let missing = manifest_entry("payloads.output.data".into(), Some("avro"), &Value::Null);
        assert_eq!((missing["available"].clone(), missing["diagnostic"].clone()), (json!(false), json!("payload_unavailable")));
        assert_eq!(manifest_entry("x".into(), None, &json!("{}"))["diagnostic"], "json_bytes_labeled_avro");
    }

    /// Server #1366: a native reference, stored or as the envelope the
    /// bundle carries, is marked as the history-archives guide says, like a
    /// PHP `external_storage` envelope. An invalid reference is not.
    #[test]
    fn manifest_marks_runtime_external_references() {
        let reference = json!({"schema": crate::external_payload::REFERENCE_SCHEMA,
            "reference_id": "ep_01JZ0000000000000000000000", "codec": "avro", "size_bytes": 12,
            "sha256": "a".repeat(64)});
        let stored = format!("{}{reference}", super::super::external_resolution::STORED_PREFIX);
        let envelope = json!({"codec": "avro", "external_payload": reference});
        assert_eq!(stored_envelope(&stored), Some(envelope.clone()));
        let php = json!({"codec": "avro", "external_storage": {"uri": "s3://bucket/key"}});
        for payload in [json!(stored), envelope.clone(), php] {
            let entry = manifest_entry("payloads.arguments.data".into(), Some("avro"), &payload);
            assert_eq!(
                [&entry["available"], &entry["codec"], &entry["encoding"], &entry["diagnostic"]],
                [&json!(true), &json!("avro"), &json!("external-storage-reference"), &json!("external_storage_reference")],
                "{payload}"
            );
            assert!(entry["avro_framing"].is_null() && entry["writer_schema_fingerprint"].is_null(), "{entry}");
        }
        assert_eq!(payload_value(envelope.clone()), envelope);
        let mut invalid = envelope;
        invalid["external_payload"]["sha256"] = json!("short");
        let entry = manifest_entry("payloads.arguments.data".into(), Some("avro"), &invalid);
        assert_eq!([&entry["available"], &entry["encoding"], &entry["diagnostic"]],
            [&json!(false), &json!("base64-avro-single-object"), &json!("payload_unavailable")]);
    }

    /// The canonical JSON as the verifier of a file writes it: in one piece.
    fn canonical_json(bundle: &Value) -> String {
        super::super::php_value::decode(bundle.to_string().as_bytes()).unwrap().canonical().encode(super::super::php_value::CANONICAL)
    }

    #[test]
    fn integrity_covers_the_canonical_bundle() {
        let rows = Rows { run: json!({"id":"r","status":"completed","last_history_sequence":2,"updated_at":"t"}), ..Default::default() };
        let signing = Signing { key: "k".into(), key_id: Some("v1".into()) };
        let signed = bundle(rows, "now", Some(&signing));
        let mut unsigned = signed.clone();
        unsigned.as_object_mut().unwrap().remove("integrity");
        let canonical = canonical_json(&unsigned);
        assert_eq!(signed["integrity"]["checksum"], hex(&Sha256::digest(canonical.as_bytes())));
        assert_eq!(signed["integrity"]["signature_algorithm"], "hmac-sha256");
        assert_eq!(signed["integrity"]["key_id"], "v1");
        assert_eq!(signed["dedupe_key"], "r:2:t");
        assert_eq!(signed["history_complete"], true);
    }

    #[test]
    fn the_portable_envelope_owns_the_framing_and_its_integrity() {
        let rows = Rows { run: json!({"id":"r","status":"completed","last_history_sequence":2,"updated_at":"t"}), ..Default::default() };
        let signing = Signing { key: "k".into(), key_id: Some("v1".into()) };
        let envelope = portable(bundle(rows, "now", None), Some(&signing));
        let outer = envelope.as_object().unwrap();
        let mut members: Vec<&str> = outer.keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["integrity", "replay_body", "schema", "schema_version"]);
        assert_eq!(envelope["schema"], PORTABLE_SCHEMA);
        assert_eq!(envelope["schema_version"], 1);
        for member in PORTABLE_FRAMING {
            assert!(envelope["replay_body"].get(member).is_none(), "{member}");
        }
        assert_eq!(envelope["replay_body"]["history_complete"], true);
        let mut unsigned = envelope.clone();
        unsigned.as_object_mut().unwrap().remove("integrity");
        let canonical = canonical_json(&unsigned);
        assert_eq!(envelope["integrity"]["checksum"], hex(&Sha256::digest(canonical.as_bytes())));
        assert_eq!(envelope["integrity"]["signature_algorithm"], "hmac-sha256");
        let ok = |schema, revision| Format::requested(schema, revision).ok();
        assert!(ok(None, None) == Some(Format::Bundle(Revision::Legacy)));
        assert!(ok(Some(SCHEMA), Some("3")) == Some(Format::Bundle(Revision::WorkflowTurns)));
        assert!(ok(Some(PORTABLE_SCHEMA), Some("1")) == Some(Format::Portable));
        assert!(ok(Some(PORTABLE_SCHEMA), None).is_none());
        assert!(ok(Some(PORTABLE_SCHEMA), Some("2")).is_none());
        assert!(ok(Some("other"), Some("1")).is_none());
    }

    #[test]
    fn the_digests_cover_what_the_sdks_hash() {
        let value = json!({"k": "λ/x\u{2028}\n", "b": 1.0, "a": [2, -1, 0.1, true, null], "e": {}, "d": {"10": [], "2": 1e25, "é": u64::MAX}});
        assert_eq!(canonical_json(&value),
            r#"{"a":[2,-1,0.1,true,null],"b":1.0,"d":{"10":[],"2":1.0e+25,"\u00e9":1.8446744073709552e+19},"e":{},"k":"\u03bb/x\u2028\n"}"#);
        // Longer than one piece, with a border inside a list.
        let long = json!({"small": value, "large": ["x".repeat(70_000), "é".repeat(20_000)], "many": vec![&value; 2_000]});
        let key = super::super::store::id();
        for value in [&value, &long] {
            let mut digests = Digests::new(Some(&Signing { key: key.as_str().into(), key_id: None }));
            digests.add(value);
            let (checksum, signature) = digests.finish();
            let text = canonical_json(value);
            assert_eq!(checksum, hex(&Sha256::digest(text.as_bytes())));
            let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
            mac.update(text.as_bytes());
            assert_eq!(signature.unwrap(), hex(&mac.finalize().into_bytes()));
        }
    }
}
