//! Runs that Server 3.76.0 and earlier copied from Waterline 1. They are
//! read-only: they can be shown and exported, but take no command.
use super::execution::Runtime;
use super::php_value::Php;
use super::Result;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

pub(super) const IMPORT_SOURCE: &str = "waterline_v1_projection";
pub(super) const SCHEMA: &str = "durable-workflow.v2.waterline-v1-projection.contract";
pub(super) const VERSION: i64 = 1;

/// The body that refuses an operation on a read-only projection.
pub(super) fn read_only_body(workflow_id: &str, run_id: &str, operation: &str) -> Value {
    json!({
        "message": format!("Operation [{operation}] is unavailable because this execution is a read-only projection owned by the source v1 runtime."),
        "reason": "v1_projection_read_only",
        "remediation": "Run commands against the source v1 application until it completes; repeat projection never dispatches or advances standalone execution.",
        "workflow_id": workflow_id,
        "run_id": run_id,
        "operation": operation,
        "execution_owner": "v1",
    })
}

/// A message stream append refused on a read-only projection, in the shape
/// of the stream's own refusals.
pub(super) fn read_only_append(workflow_id: &str, run_id: &str, stream: &str) -> Value {
    let mut body = read_only_body(workflow_id, run_id, "message_stream_append");
    for (key, value) in [("accepted", json!(false)), ("duplicate", json!(false)), ("stream_name", json!(stream)),
        ("outcome", json!("rejected"))] {
        body[key] = value;
    }
    body
}

/// A path segment percent-decoded, as the router decodes its parameters.
fn decoded(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Refuses every command on a projection, also one that names its run. A query
/// first gets its `input` checked. Cooperative cancellation refuses in its own
/// transaction.
pub(super) async fn read_only_guard(request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::response::IntoResponse;
    use super::control_plane::Operation;
    if request.method() != axum::http::Method::POST {
        return next.run(request).await;
    }
    let path = request.uri().path().to_owned();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (workflow, run, operation, name) = match segments.as_slice() {
        ["api", "workflows", workflow, operation @ ("cancel" | "terminate" | "repair" | "archive")] => (*workflow, None, *operation, None),
        ["api", "workflows", workflow, operation @ ("signal" | "query" | "update"), name] => (*workflow, None, *operation, Some(*name)),
        // A signal-with-start on a projection would signal its open run.
        ["api", "workflows", workflow, "signal-with-start", name] => (*workflow, None, "signal_with_start", Some(*name)),
        ["api", "workflows", workflow, "runs", run, operation @ ("cancel" | "terminate" | "repair" | "archive" | "redrive")] => {
            (*workflow, Some(*run), *operation, None)
        }
        ["api", "workflows", workflow, "runs", run, operation @ ("signal" | "query" | "update"), name] => {
            (*workflow, Some(*run), *operation, Some(*name))
        }
        // Refused before its body is read: an append would deliver a signal
        // and create a workflow task for the projection.
        ["api", "workflows", workflow, "message-streams", stream, "messages"] => {
            (*workflow, None, "message_stream_append", Some(*stream))
        }
        _ => return next.run(request).await,
    };
    let (Some(runtime), Some(workflow)) = (request.extensions().get::<Runtime>().cloned(), decoded(workflow)) else {
        return next.run(request).await;
    };
    let name = name.and_then(decoded).unwrap_or_default();
    let projected = match (operation, run.and_then(decoded)) {
        ("redrive", Some(run)) => runtime.projected_run(&workflow, &run).await,
        _ => runtime.projected_current_run(&workflow).await,
    };
    let Ok(Some(run_id)) = projected else {
        return next.run(request).await;
    };
    let request = if operation == "query" {
        // `input` nullable|array: an invalid input answers its validation error.
        let (parts, body) = request.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
            return next.run(axum::extract::Request::from_parts(parts, axum::body::Body::empty())).await;
        };
        let input_valid = match super::php_value::request_body(&bytes).get("input") {
            None | Some(Php::Null | Php::Array(_)) => true,
            Some(_) => false,
        };
        let request = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
        if !input_valid {
            return next.run(request).await;
        }
        request
    } else {
        request
    };
    drop(request);
    if operation == "message_stream_append" {
        return (StatusCode::CONFLICT, axum::Json(read_only_append(&workflow, &run_id, &name))).into_response();
    }
    let body = read_only_body(&workflow, &run_id, operation);
    let body = match operation {
        "signal" => Operation::Signal(&name).response(body),
        "signal_with_start" => Operation::SignalWithStart(&name).response(body),
        "query" => Operation::Query(&name).response(body),
        "update" => Operation::Update(&name).response(body),
        "cancel" => Operation::Cancel.response(body),
        "terminate" => Operation::Terminate.response(body),
        "repair" => Operation::Repair.response(body),
        "archive" => Operation::Archive.response(body),
        _ => body,
    };
    (StatusCode::CONFLICT, axum::Json(body)).into_response()
}

store_methods! {
    /// `terminalFailurePayload` for a failed projection, which has no failure
    /// snapshots: its activity failure summaries and their last message, or
    /// null when it has none.
    pub(crate) async fn projected_failure_in(connection: &mut DB::Connection, run_id: &str) -> Result<Value> {
        let rows = Self::query("SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityFailed','ActivityTimedOut') ORDER BY sequence")
            .bind(run_id)
            .fetch_all(&mut *connection)
            .await?;
        let mut summaries = Vec::with_capacity(rows.len());
        for row in &rows {
            let payload = DB::document_row(row, "payload")?;
            let mut summary = serde_json::Map::new();
            summary.insert("event_sequence".into(), json!(DB::number(row, "sequence")?));
            summary.insert("event_type".into(), json!(DB::string(row, "event_type")?));
            for field in ["activity_type", "activity_class", "activity_execution_id", "activity_attempt_id", "failure_id",
                "failure_category", "exception_type", "exception_class", "message"] {
                if let Some(text) = payload[field].as_str().filter(|text| !text.is_empty()) {
                    summary.insert(field.into(), json!(text));
                }
            }
            if !payload["non_retryable"].is_null() {
                summary.insert("non_retryable".into(), payload["non_retryable"].clone());
            }
            summaries.push(Value::Object(summary));
        }
        if summaries.is_empty() {
            return Ok(Value::Null);
        }
        let message = summaries.iter().rev().find_map(|summary| summary["message"].as_str().map(str::to_owned));
        let mut failure = serde_json::Map::new();
        if let Some(message) = message {
            failure.insert("message".into(), json!(message));
        }
        failure.insert("activity_failures".into(), Value::Array(summaries));
        Ok(Value::Object(failure))
    }

    /// `LegacyV1Projection::metadataForRun` for a projected run: the started
    /// event's projection context and the projection's own description.
    pub(crate) async fn projection_metadata(&self, run_id: &str, imported_at: Option<DateTime<Utc>>, dedupe_key: Option<String>) -> Result<Value> {
        let mut connection = self.pool.acquire().await?;
        Self::projection_metadata_in(&mut connection, run_id, imported_at, dedupe_key).await
    }

    /// `projection_metadata` on a given connection.
    pub(crate) async fn projection_metadata_in(
        connection: &mut DB::Connection, run_id: &str, imported_at: Option<DateTime<Utc>>, dedupe_key: Option<String>,
    ) -> Result<Value> {
        let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence LIMIT 1")
            .bind(run_id)
            .fetch_optional(&mut *connection)
            .await?
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()?
            .unwrap_or(Value::Null);
        let migration = &started["migration_projection"];
        let unsupported = migration["unsupported_fields"].as_array().cloned().unwrap_or_default();
        Ok(json!({
            "origin": migration["origin"],
            "identity": migration["identity"],
            "task_queue_context": migration["task_queue_context"],
            "unsupported_fields": unsupported,
            "projection": {"schema": SCHEMA, "version": VERSION, "read_only": true, "execution_owner": "v1",
                "imported_at": super::task_queues::json_time(imported_at), "dedupe_key": dedupe_key},
        }))
    }

    /// The current run of an instance in this namespace when it is a
    /// Waterline v1 projection (`NamespaceWorkflowScope::currentRun`).
    pub(crate) async fn projected_current_run(&self, workflow_id: &str) -> Result<Option<String>> {
        Self::query("SELECT r.id FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1 AND i.namespace=$2 AND r.import_source=$3")
            .bind(workflow_id).bind(self.namespace.as_ref()).bind(IMPORT_SOURCE)
            .fetch_optional(&self.pool).await?
            .map(|row| DB::string(&row, "id")).transpose()
    }

    /// A selected run of this namespace when it is a Waterline v1 projection.
    pub(crate) async fn projected_run(&self, workflow_id: &str, run_id: &str) -> Result<Option<String>> {
        Self::query("SELECT id FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3 AND import_source=$4")
            .bind(run_id).bind(workflow_id).bind(self.namespace.as_ref()).bind(IMPORT_SOURCE)
            .fetch_optional(&self.pool).await?
            .map(|row| DB::string(&row, "id")).transpose()
    }
}
