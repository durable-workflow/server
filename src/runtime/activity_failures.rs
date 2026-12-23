//! Reported application failure, durable retries and catchable terminal failure.
//! Timeout policies and broader workflow/child failure remain explicit gates.
use super::{
    Result,
    backend::Backend,
    refuse,
    store::{Store, now, reject_fields},
    text,
};
use super::activity_attempts;
use super::laravel_validation::{Rule, failure_messages, rule_errors};
use super::transaction::Transaction;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The policy that applies to an activity: what its command names, and the
/// default for the rest. Without a number it has no limit on attempts
/// (Server #2106).
pub(super) fn retry_policy(command: &Value) -> Result<Value> {
    policy_with(command, None, &activity_attempts::DEFAULT_WAITS)
}

/// The policy of a local activity, which has one attempt unless it names more.
pub(super) fn local_retry_policy(command: &Value) -> Result<Option<Value>> {
    let empty = |value: &Value| value.is_null() || value.as_array().is_some_and(Vec::is_empty) || value.as_object().is_some_and(serde_json::Map::is_empty);
    let unnamed = command.get("retry_policy").is_none_or(empty)
        && super::activity_deadlines::timeout_options(command)?.iter().all(Option::is_none);
    if unnamed { Ok(None) } else { policy_with(command, Some(1), &[]).map(Some) }
}

fn policy_with(command: &Value, attempts: Option<i64>, waits: &[i64]) -> Result<Value> {
    let empty = json!({});
    let supplied = command.get("retry_policy").filter(|v| !v.is_null());
    let policy = supplied
        .filter(|value| !value.as_array().is_some_and(Vec::is_empty))
        .unwrap_or(&empty);
    let timeouts = super::activity_deadlines::timeout_options(command)?;
    reject_fields(
        policy,
        &[
            "max_attempts",
            "backoff_seconds",
            "non_retryable_error_types",
        ],
    )?;
    let max = match policy.get("max_attempts").filter(|v| !v.is_null()) {
        Some(value) => Some(value
            .as_i64()
            .filter(|n| *n > 0 && *n <= i32::MAX as i64)
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_activity_retry_policy",
                )
            })?),
        None => attempts,
    };
    let backoff = match policy.get("backoff_seconds").filter(|v| !v.is_null()) {
        Some(value) => value
            .as_array()
            .filter(|values| values.len() <= 1000)
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_activity_retry_policy",
                )
            })?
            .clone(),
        None => waits.iter().map(|wait| json!(wait)).collect(),
    };
    for value in &backoff {
        value
            .as_i64()
            .filter(|n| *n >= 0)
            .and_then(chrono::Duration::try_seconds)
            .and_then(|duration| now().checked_add_signed(duration))
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_activity_retry_policy",
                )
            })?;
    }
    let mut filters = Vec::new();
    if let Some(value) = policy
        .get("non_retryable_error_types")
        .filter(|v| !v.is_null())
    {
        let list = value
            .as_array()
            .filter(|list| list.len() <= 1000)
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_activity_retry_policy",
                )
            })?;
        for value in list {
            let kind = value
                .as_str()
                // PHP trim() removes these six bytes, not Unicode whitespace.
                // A Unicode-padded class/type must keep its exact identity.
                .map(|kind| {
                    kind.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '\0' | '\x0b'))
                })
                .filter(|kind| !kind.is_empty() && kind.len() <= 255)
                .ok_or_else(|| {
                    refuse(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_activity_retry_policy",
                    )
                })?;
            let kind = json!(kind);
            if !filters.contains(&kind) {
                filters.push(kind);
            }
        }
    }
    Ok(
        json!({"snapshot_version":1,"max_attempts":max,"backoff_seconds":backoff,
        "non_retryable_error_types":filters,"start_to_close_timeout":timeouts[0],"schedule_to_start_timeout":timeouts[1],
        "schedule_to_close_timeout":timeouts[2],"heartbeat_timeout":timeouts[3]}),
    )
}

const FAILURE_KINDS: &[&str] = &[
    "application",
    "timeout",
    "cancellation",
    "malformed_output",
    "handler_crash",
    "decode_failure",
    "unsupported_payload",
];
const TIMEOUT_TYPES: &[&str] = &[
    "schedule_to_start",
    "start_to_close",
    "schedule_to_close",
    "heartbeat",
    "deadline_exceeded",
];

/// Published PHP's `ActivityTaskController::fail` rules, in their order.
const FAILURE_RULES: &[(&str, &[Rule])] = &[
    ("activity_attempt_id", &[Rule::Required, Rule::String]),
    ("lease_owner", &[Rule::Required, Rule::String]),
    ("failure", &[Rule::Required, Rule::Array]),
    ("failure.message", &[Rule::Required, Rule::String]),
    ("failure.type", &[Rule::Nullable, Rule::String]),
    ("failure.class", &[Rule::Nullable, Rule::String]),
    ("failure.code", &[Rule::Nullable, Rule::Integer]),
    ("failure.stack_trace", &[Rule::Nullable, Rule::String]),
    ("failure.non_retryable", &[Rule::Nullable, Rule::Boolean]),
    ("failure.retryable", &[Rule::Nullable, Rule::Boolean]),
    ("failure.kind", &[Rule::Nullable, Rule::String, Rule::In(FAILURE_KINDS)]),
    ("failure.timeout_type", &[Rule::Nullable, Rule::String, Rule::In(TIMEOUT_TYPES)]),
    ("failure.cancelled", &[Rule::Nullable, Rule::Boolean]),
    ("failure.malformed_output", &[Rule::Nullable, Rule::Boolean]),
    ("failure.details", &[Rule::Nullable]),
    ("failure.diagnostics", &[Rule::Nullable, Rule::Array]),
    ("failure.runtime_diagnostics", &[Rule::Nullable, Rule::Array]),
];

fn no_custom(_: &str, _: Rule) -> Option<&'static str> {
    None
}

fn invalid(field: &str, message: impl Into<String>) -> super::RuntimeError {
    failure_messages(vec![(field.to_owned(), vec![message.into()])]).expect("one message")
}

/// Validates the trimmed request with PHP's rules. Laravel shows a nested
/// attribute such as `failure.non_retryable` as `failure.non retryable`.
fn validate_failure(body: &Value) -> Result<()> {
    let mut flat = body.clone();
    if let (Some(flat), Some(failure)) = (flat.as_object_mut(), body["failure"].as_object()) {
        for (key, value) in failure {
            flat.insert(format!("failure.{key}"), value.clone());
        }
    }
    let errors = rule_errors(&flat, FAILURE_RULES, no_custom)
        .into_iter()
        .map(|(field, messages)| {
            let shown = field.replace('_', " ");
            let messages = messages.into_iter().map(|message| message.replace(&field, &shown)).collect();
            (field, messages)
        })
        .collect();
    match failure_messages(errors) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// `AvroPayloadEnvelopeResolver::resolveCommandPayloadWithCodec` for
/// `failure.details`: an Avro envelope becomes its blob and codec, any other
/// value is kept as given.
fn resolve_details(details: &Value) -> Result<(Value, Option<&'static str>)> {
    let Some(fields) = details.as_object() else {
        return Ok((details.clone(), None));
    };
    if let Some(message) = fields.get("codec").and_then(super::input_envelope::codec_refusal) {
        return Err(invalid("failure.details.codec", message));
    }
    if fields.contains_key("external_storage") {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "external_payload_unsupported"));
    }
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["blob", "codec"] {
        return Ok((details.clone(), None));
    }
    if !fields["codec"].as_str().is_some_and(|codec| !codec.is_empty()) {
        return Err(invalid("failure.details.codec", "The payload envelope codec must be a non-empty string."));
    }
    let Some(blob) = fields["blob"].as_str() else {
        return Err(invalid("failure.details.blob", "The payload envelope blob must be a string."));
    };
    let decodable = crate::codec::ValueCodec::new().and_then(|codec| codec.decode(blob)).is_ok();
    if !decodable {
        return Err(invalid(
            "failure.details.blob",
            "The payload must contain one complete Avro Value encoded with the official codec. JSON is only the HTTP document transport.",
        ));
    }
    Ok((json!(blob), Some("avro")))
}

/// A PHP array round trip: an object keyed 0..n, including an empty one,
/// comes back as a list.
pub(super) fn php_array(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(php_array).collect()),
        Value::Object(fields) => {
            if (0..fields.len()).all(|index| fields.contains_key(&index.to_string())) {
                let mut fields = fields;
                Value::Array((0..fields.len()).map(|index| php_array(fields.remove(&index.to_string()).expect("contiguous key"))).collect())
            } else {
                Value::Object(fields.into_iter().map(|(key, value)| (key, php_array(value))).collect())
            }
        }
        other => other,
    }
}

/// `FailureFactory::normalizePayload` of PHP's external worker failure: the
/// reported class and type, null when absent (Server #2114), message and a
/// JSON integer code, then the optional fields PHP keeps. The stack trace
/// and the classification flags are validated but not kept.
fn normalized_failure(failure: &Value) -> Result<Value> {
    let mut normalized = json!({
        "class": failure["class"].as_str(),
        "type": failure["type"].as_str(),
        "message": failure["message"],
        "code": failure["code"].as_i64().unwrap_or(0),
    });
    if let Some(file) = failure["file"].as_str().filter(|file| !file.is_empty()) {
        normalized["file"] = json!(file);
    }
    if let Some(line) = failure["line"].as_i64() {
        normalized["line"] = json!(line);
    }
    for frames in ["trace", "properties"] {
        if let Some(value) = failure.get(frames) {
            let kept: Vec<Value> = match php_array(value.clone()) {
                Value::Array(items) => items.into_iter().filter(|item| item.is_array() || item.is_object()).collect(),
                Value::Object(fields) => fields.into_values().filter(|item| item.is_array() || item.is_object()).collect(),
                _ => Vec::new(),
            };
            normalized[frames] = json!(kept);
        }
    }
    if let Some(details) = failure.get("details") {
        let (payload, codec) = resolve_details(details)?;
        normalized["details"] = php_array(payload);
        if let Some(codec) = codec {
            normalized["details_payload_codec"] = json!(codec);
        }
    }
    if let Some(flag) = failure["non_retryable"].as_bool() {
        normalized["non_retryable"] = json!(flag);
    }
    for field in ["diagnostics", "runtime_diagnostics"] {
        if let Some(value) = failure.get(field).filter(|value| value.is_array() || value.is_object()) {
            normalized[field] = php_array(value.clone());
        }
    }
    Ok(normalized)
}

/// The failure as history presents it: without its class, which history
/// carries as `exception_class`, and with a string `details` as its envelope.
pub(super) fn presented_failure(stored: &Value) -> Value {
    let mut presented = stored.clone();
    if let Some(fields) = presented.as_object_mut() {
        fields.remove("class");
        if let Some(blob) = fields.get("details").and_then(Value::as_str).map(str::to_owned) {
            let codec = fields.get("details_payload_codec").and_then(Value::as_str).unwrap_or("avro").to_owned();
            fields.insert("details".into(), json!({"codec":codec,"blob":blob}));
        }
    }
    presented
}

/// Server #1477: an admitted chain is retained once, at the event's
/// `exception.causes`. The activity snapshot, the Avro exception on the
/// execution and the failure row stay without it.
fn retain_causes(payload: &mut Value, causes: Option<&super::failure_causes::Causes>) {
    if let Some(causes) = causes {
        payload["exception"]["causes"] = causes.list.clone();
    }
}

/// The failure as the activity snapshot keeps it: without its class.
pub(super) fn snapshot_failure(stored: &Value) -> Value {
    let mut snapshot = stored.clone();
    if let Some(fields) = snapshot.as_object_mut() {
        fields.remove("class");
    }
    snapshot
}

/// `ActivityOutcomeRecorder`: a result over the payload ceiling fails its
/// activity as `structural_limit_exceeded` instead.
pub(super) async fn structural_failure(
    exceeded: &super::memo_limits::Exceeded,
    semaphore: Arc<Semaphore>,
) -> Result<(Value, String)> {
    let failure = json!({"type":super::failure_commands::STRUCTURAL_LIMIT_EXCEEDED,
        "message":exceeded.message,"code":0});
    let stored = failure.clone();
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "failure_codec_unavailable"))?;
    let blob = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        super::memos::from_json(stored)
            .and_then(|value| {
                crate::codec::ValueCodec::new()
                    .and_then(|codec| codec.encode(&value))
                    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "failure_codec_unavailable"))
            })
    })
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "failure_codec_unavailable"))??;
    Ok((failure, blob))
}

/// Validates a reported failure like published PHP and returns its
/// normalized form with the Avro blob stored on the execution.
pub(super) async fn prepare_failure(
    body: &Value,
    semaphore: Arc<Semaphore>,
) -> Result<(Value, String)> {
    let body = super::laravel_validation::request_fields(body.clone());
    validate_failure(&body)?;
    let normalized = normalized_failure(&body["failure"])?;
    let stored = normalized.clone();
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "failure_codec_unavailable"))?;
    let blob = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let value = super::memos::from_json(stored)
            .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_activity_failure"))?;
        crate::codec::ValueCodec::new()
            .and_then(|codec| codec.encode(&value))
            .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_activity_failure"))
    })
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "failure_codec_unavailable"))??;
    Ok((normalized, blob))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_takes_the_default_for_what_it_does_not_name() {
        let policy = |named: Value| {
            let policy = retry_policy(&json!({"retry_policy": named})).unwrap();
            super::super::activity_deadlines::validate_policy(&policy).unwrap();
            (policy["max_attempts"].clone(), policy["backoff_seconds"].clone())
        };
        let waits = json!(activity_attempts::DEFAULT_WAITS);
        for unnamed in [Value::Null, json!([]), json!({}), json!({"non_retryable_error_types": ["CardDeclined"]})] {
            assert_eq!(policy(unnamed), (Value::Null, waits.clone()));
        }
        assert_eq!(policy(json!({"max_attempts": 3})), (json!(3), waits));
        assert_eq!(policy(json!({"backoff_seconds": [5]})), (Value::Null, json!([5])));
        assert_eq!(policy(json!({"max_attempts": 3, "backoff_seconds": []})), (json!(3), json!([])));
        assert_eq!(local_retry_policy(&json!({"retry_policy": {}})).unwrap(), None);
        let local = local_retry_policy(&json!({"start_to_close_timeout": 5})).unwrap().unwrap();
        assert_eq!((&local["max_attempts"], &local["backoff_seconds"]), (&json!(1), &json!([])));
    }

    #[test]
    fn php_error_filter_normalization_preserves_unicode_and_strips_nul() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/Fixtures/Normalization/error-filter-types.json"
        ))
        .unwrap();
        let normalized = retry_policy(&json!({"retry_policy": {
            "max_attempts":2,"backoff_seconds":[1],"non_retryable_error_types":fixture["input"]
        }}))
        .unwrap();
        assert_eq!(normalized["non_retryable_error_types"], fixture["expected"]);
        for rejected in fixture["rejected"].as_array().unwrap() {
            assert!(
                retry_policy(&json!({"retry_policy": {
                    "max_attempts":2,"non_retryable_error_types":[rejected]
                }}))
                .is_err()
            );
        }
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
    pub(crate) async fn fail_activity(
        &self,
        task_id: &str,
        body: Value,
        failure: Value,
        blob: String,
        limit: Option<super::memo_limits::Exceeded>,
        causes: Option<super::failure_causes::Causes>,
    ) -> Result<Value> {
        // An oversized result is still answered as the completion it was.
        let reported = if limit.is_some() { "completed" } else { "failed" };
        let attempt_id = text(&body, "activity_attempt_id")?;
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "activity" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::cancelled_activity_outcome(&mut tx, &task, &body).await?;
        // A repeat of the failure that finished the attempt is stale, as in
        // published PHP (see `complete_activity`).
        let attempt =
            Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_task_id=$2")
                .bind(attempt_id)
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "stale_attempt"))?;
        let count = DB::number(&attempt, "attempt_number")?;
        // As for completions, PHP judges the attempt before the task's lease.
        if DB::string(&attempt, "status")? != "running" || count != DB::number(&task, "attempt_count")? {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"task_id":task_id,"activity_attempt_id":attempt_id,"outcome":reported,
                    "recorded":false,"reason":"stale_attempt","next_task_id":null,
                    "protocol_version":super::WORKER_PROTOCOL_VERSION,"server_capabilities":super::store::capabilities_slot()}),
            });
        }
        Self::closed_run_outcome(&mut tx, &task, &body, reported).await?;
        Self::fence_activity(&mut tx, &task, &body).await?;
        let run_id = DB::string(&task, "workflow_run_id")?;
        let activity_id = DB::string(&attempt, "activity_execution_id")?;
        let activity =
            Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
                .bind(&activity_id)
                .bind(&run_id)
                .fetch_one(&mut *tx)
                .await?;
        // After its run's cooperative close, an abandoned activity still
        // retries under its own policy, and its terminal failure resumes
        // nothing (Server #971).
        let (run, run_closed) = Self::activity_run(&mut tx, &run_id, &activity).await?;
        if DB::string(&attempt, "status")? != "running"
            || count < 1
            || count != DB::number(&task, "attempt_count")?
            || DB::string(&attempt, "workflow_run_id")? != run_id
            || DB::optional_string(&activity, "current_attempt_id")?.as_deref() != Some(attempt_id)
            || DB::number(&activity, "attempt_count")? != count
            || DB::string(&activity, "status")? != "running"
        {
            return Err(refuse(StatusCode::CONFLICT, "stale_attempt"));
        }
        super::activity_deadlines::fence::<DB>(&activity)?;
        if causes.is_some() {
            self.admit_cause_readers(&mut tx, &run, task_id, attempt_id).await?;
        }
        let metadata = super::selections::activity_metadata(DB::optional_document_row(
            &activity,
            "parallel_group_path",
        )?)?;
        let selection_member = super::selections::is_selection(&metadata);
        let policy = DB::optional_document_row(&activity, "retry_policy")?.unwrap_or(Value::Null);
        super::activity_deadlines::validate_policy(&policy)?;
        let max = activity_attempts::max_attempts(&policy);
        // Class/type filters use exact PHP matching. Preserve the original
        // report's flag in its payload; the derived terminal classification
        // also accounts for the immutable execution policy.
        // `isNonRetryableFailure` matches the reported class or type.
        let non_retryable = limit.is_some()
            || failure["non_retryable"] == true
            || policy["non_retryable_error_types"].as_array().is_some_and(|types| {
                types.contains(&failure["class"]) || types.contains(&failure["type"])
            });
        let terminal = non_retryable || activity_attempts::exhausted(&policy, count);
        let backoff = activity_attempts::wait_after(&policy, count);
        let closed_at = now();
        let available = chrono::Duration::try_seconds(backoff)
            .and_then(|duration| closed_at.checked_add_signed(duration))
            .ok_or_else(|| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_activity_retry_policy",
                )
            })?;
        Self::query("UPDATE activity_attempts SET status='failed',lease_expires_at=NULL,closed_at=$1 WHERE id=$2")
            .bind(DB::bind_time(closed_at))
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
        Self::query(
            "UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1",
        )
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
        Self::record_completion(&mut tx, task_id, &body).await?;
        if terminal {
            Self::query("UPDATE activity_executions SET status='failed',exception=$1,last_heartbeat_at=NULL,closed_at=$2 WHERE id=$3")
                .bind(blob).bind(DB::bind_time(closed_at)).bind(&activity_id).execute(&mut *tx).await?;
            let failure_id = super::store::id();
            let (category, file) = if limit.is_some() { ("structural_limit", "") } else { ("activity", "external-worker") };
            Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,exception_class,message,non_retryable,handled,file,line,created_at,updated_at) VALUES ($1,$2,'activity_execution',$3,'activity',$4,$5,$6,CASE WHEN $7='true' THEN TRUE ELSE FALSE END,FALSE,$8,0,$9,$10)")
                .bind(&failure_id).bind(&run_id).bind(&activity_id).bind(category).bind(failure["class"].as_str().unwrap_or_default())
                .bind(super::workflow_failures::stored_message(failure["message"].as_str().unwrap()).as_ref()).bind(if non_retryable {"true"} else {"false"}).bind(file)
                .bind(DB::bind_time(closed_at)).bind(DB::bind_time(closed_at)).execute(&mut *tx).await?;
            let updated = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(&activity_id)
                .fetch_one(&mut *tx)
                .await?;
            let mut payload = Self::activity_payload(&updated)?;
            payload["activity_attempt_id"] = json!(attempt_id);
            payload["attempt_number"] = json!(count);
            payload["failure_id"] = json!(failure_id);
            payload["failure_category"] = json!(category);
            payload["non_retryable"] = json!(non_retryable);
            payload["exception_type"] = failure["type"].clone();
            payload["exception_class"] = failure["class"].clone();
            payload["message"] = failure["message"].clone();
            payload["code"] = failure["code"].clone();
            payload["exception"] = presented_failure(&failure);
            retain_causes(&mut payload, causes.as_ref());
            payload["activity"]["exception"] = snapshot_failure(&failure);
            if let Some(limit) = &limit {
                payload.as_object_mut().unwrap().extend(limit.fields().as_object().unwrap().clone());
            }
            payload["task"] = json!({"id":task_id,"type":"activity","status":"leased",
                "available_at":DB::optional_instant(&task,"available_at")?,"leased_at":DB::optional_instant(&task,"leased_at")?,
                "lease_owner":DB::optional_string(&task,"lease_owner")?,"lease_expires_at":DB::optional_instant(&task,"lease_expires_at")?,
                "attempt_count":count,"repair_count":DB::number(&task,"repair_count")?,"queue":DB::string(&task,"queue")?,
                "connection":DB::PHP_CONNECTION});
            let failed_event = payload.clone();
            Self::append(
                &mut tx,
                &run_id,
                "ActivityFailed",
                payload,
                Some(task_id),
                None,
            )
            .await?;
            let won_selection = selection_member
                && !run_closed
                && Self::resolve_selection(
                    &mut tx,
                    &run_id,
                    &metadata,
                    "activity",
                    &activity_id,
                    "ActivityFailed",
                )
                .await?;
            let host = super::standalone_activities::HostClose::Failed {
                payload: super::standalone_activities::failed_payload(&failed_event, &activity_id),
                closed_reason: "failed",
            };
            let next = if run_closed
                || Self::close_standalone_host(&mut tx, &run_id, host).await?
                || (selection_member && !won_selection)
            {
                None
            } else {
                Self::selection_resume(
                    &mut tx,
                    &run_id,
                    &DB::string(&run, "queue")?,
                    super::activity_results::resolution(&failed_event, "ActivityFailed"),
                    &metadata,
                    false,
                )
                .await?
            };
            tx.commit().await?;
            self.wake.notify_waiters();
            return Ok(
                json!({"task_id":task_id,"activity_attempt_id":attempt_id,"outcome":reported,"recorded":true,"reason":null,"next_task_id":next}),
            );
        }
        Self::query("UPDATE activity_executions SET status='pending',exception=$1,last_heartbeat_at=NULL,close_deadline_at=NULL,heartbeat_deadline_at=NULL,schedule_deadline_at=$2 WHERE id=$3")
            .bind(blob).bind(DB::optional_time(super::activity_deadlines::deadline(&policy, "schedule_to_start_timeout", available)?))
            .bind(&activity_id).execute(&mut *tx).await?;
        let retry_task = Self::create_task(&mut tx,&run_id,&DB::string(&activity,"queue")?,"activity",
            json!({"activity_execution_id":activity_id,"retry_of_task_id":task_id,"retry_after_attempt_id":attempt_id,
                "retry_after_attempt":count,"retry_backoff_seconds":backoff,"max_attempts":max,"retry_policy":policy})).await?;
        Self::query("UPDATE workflow_tasks SET available_at=$1,ready_origin_at=$2,attempt_count=$3 WHERE id=$4")
            .bind(DB::bind_time(available))
            .bind(DB::bind_time(available))
            .bind(count)
            .bind(&retry_task)
            .execute(&mut *tx)
            .await?;
        let updated = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(&activity_id)
            .fetch_one(&mut *tx)
            .await?;
        let mut payload = Self::activity_payload(&updated)?;
        payload["activity_attempt_id"] = json!(attempt_id);
        payload["retry_task_id"] = json!(retry_task);
        payload["retry_of_task_id"] = json!(task_id);
        payload["retry_available_at"] = json!(available);
        payload["retry_backoff_seconds"] = json!(backoff);
        payload["retry_after_attempt_id"] = json!(attempt_id);
        payload["retry_after_attempt"] = json!(count);
        payload["max_attempts"] = json!(max);
        payload["retry_policy"] = policy;
        payload["exception_type"] = failure["type"].clone();
        payload["exception_class"] = failure["class"].clone();
        payload["message"] = failure["message"].clone();
        payload["code"] = failure["code"].clone();
        payload["exception"] = presented_failure(&failure);
        retain_causes(&mut payload, causes.as_ref());
        payload["activity"]["exception"] = snapshot_failure(&failure);
        payload["activity_attempt"] = json!({"id":attempt_id,"activity_execution_id":activity_id,"task_id":task_id,
            "status":"failed","lease_owner":DB::optional_string(&task,"lease_owner")?,"closed_at":closed_at});
        Self::append(
            &mut tx,
            &run_id,
            "ActivityRetryScheduled",
            payload,
            Some(task_id),
            None,
        )
        .await?;
        // No workflow resumption until the activity has a terminal result.
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(
            json!({"task_id":task_id,"activity_attempt_id":attempt_id,"outcome":"failed","recorded":true,"reason":null,"next_task_id":retry_task,
                // For the worker's log: which attempt failed and when the next one is due.
                "attempt_number":count,"max_attempts":max,"next_attempt_at":activity_attempts::timestamp(available)}),
        )
    }
}

store_methods! {
    /// Server #1477: before a report's cause chain may be retained, every
    /// live worker that can claim the run's workflow tasks must have
    /// registered as a cause reader, and at least one must be live. The
    /// registrations are server-owned state; the report asserts nothing about
    /// its readers. A refusal writes nothing, so the worker may report the
    /// same failure again without the list.
    pub(super) async fn admit_cause_readers(
        &self, tx: &mut super::transaction::Transaction<'_, DB>, run: &DB::Row, task_id: &str, attempt_id: &str,
    ) -> Result<()> {
        let cutoff = now() - chrono::Duration::seconds(self.worker_stale_after_seconds);
        let workflow_type = DB::string(run, "workflow_type")?;
        let rows = Self::query("SELECT supported_workflow_types,capabilities FROM workflow_worker_registrations
            WHERE namespace=$1 AND task_queue=$2 AND status='active' AND last_heartbeat_at >= $3")
            .bind(DB::string(run, "namespace")?).bind(DB::string(run, "queue")?).bind(DB::bind_time(cutoff))
            .fetch_all(&mut **tx).await?;
        let mut readers = 0;
        for row in &rows {
            let claims_run = DB::optional_document_row(row, "supported_workflow_types")?
                .as_ref().and_then(Value::as_array)
                .is_some_and(|types| types.iter().any(|kind| kind.as_str() == Some(&workflow_type)));
            if !claims_run {
                continue;
            }
            if !super::failure_causes::declares_reader(&DB::optional_document_row(row, "capabilities")?) {
                readers = 0;
                break;
            }
            readers += 1;
        }
        if readers > 0 {
            return Ok(());
        }
        Err(super::RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id":task_id,"activity_attempt_id":attempt_id,"outcome":"failed","recorded":false,
                "reason":super::failure_causes::READER_UNAVAILABLE,"next_task_id":null,
                "message":"No qualified cause reader can claim this workflow run. Report the failure again without causes.",
                "protocol_version":super::WORKER_PROTOCOL_VERSION,"server_capabilities":super::store::capabilities_slot()}),
        })
    }
}

store_methods! {
    /// Keeps an activity's own record up to date with an event about it.
    /// Returns whether the event stays out of history. The event that ends
    /// an activity first takes its last attempt into history and names the
    /// last failure.
    pub(super) async fn record_activity_step(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: &mut Value,
        task_id: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let Some(step) = activity_attempts::step(event_type, payload) else {
            return Ok(false);
        };
        let Some(execution) = payload["activity_execution_id"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        let Some(row) = Self::query("SELECT activity_options,arguments FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
            .bind(&execution).bind(run_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(false);
        };
        let mut options = DB::optional_document_row(&row, "activity_options")?.unwrap_or_else(|| json!({}));
        let mut record = options[activity_attempts::RECORD].take();
        if !record.is_object() {
            record = json!({});
        }
        let count = payload["activity"]["attempt_count"].as_i64().unwrap_or(0);
        let late = count > activity_attempts::IN_HISTORY;
        match step {
            activity_attempts::Step::Attempt => {
                if event_type == "ActivityRetryScheduled" {
                    record["last_failure"] = activity_attempts::failure_of(payload, at);
                }
                if late {
                    // The arguments stay in their own column.
                    let mut kept = payload.clone();
                    if let Some(activity) = kept["activity"].as_object_mut() {
                        activity.remove("arguments");
                    }
                    let kept = json!({"event_type": event_type, "payload": kept, "task_id": task_id});
                    match event_type {
                        "ActivityStarted" => {
                            if record["first_left_out"].is_null() {
                                record["first_left_out"] = json!(count);
                            }
                            record["attempt"] = json!([kept]);
                        }
                        _ => {
                            if event_type == "ActivityHeartbeatRecorded" && !payload["progress"]["details"].is_null() {
                                record["heartbeat"] = json!({"details": payload["progress"]["details"], "heartbeat_at": payload["heartbeat_at"]});
                            }
                            // One heartbeat stands for all of its attempt.
                            if let Some(events) = record["attempt"].as_array_mut() {
                                events.retain(|event| event["event_type"] != event_type);
                                events.push(kept);
                            }
                        }
                    }
                }
            }
            activity_attempts::Step::End => {
                if let Some(Value::Array(events)) = record.as_object_mut().and_then(|record| record.remove("attempt")) {
                    let arguments = DB::optional_string(&row, "arguments")?.map(|arguments| super::wire(&arguments));
                    let first = record["first_left_out"].as_i64().unwrap_or(count);
                    for event in events {
                        Self::attempt_into_history(tx, run_id, event, arguments.as_ref(), first..count).await?;
                    }
                }
                if let Some(mut failure) = record.get("last_failure").filter(|failure| failure.is_object()).cloned() {
                    if let Some(fields) = failure.as_object_mut() {
                        fields.remove("next_attempt_at");
                    }
                    payload["last_failure"] = failure;
                }
            }
        }
        options[activity_attempts::RECORD] = record;
        Self::query("UPDATE activity_executions SET activity_options=$1 WHERE id=$2")
            .bind(DB::document(&options)).bind(&execution).execute(&mut **tx).await?;
        if !(late && matches!(step, activity_attempts::Step::Attempt)) {
            return Ok(false);
        }
        Self::project_event(tx, run_id, event_type, payload, at).await?;
        tx.summary_changed(run_id);
        Ok(true)
    }

    async fn attempt_into_history(
        tx: &mut Transaction<'_, DB>, run_id: &str, mut event: Value, arguments: Option<&Value>, left_out: std::ops::Range<i64>,
    ) -> Result<()> {
        let kind = event["event_type"].as_str().unwrap_or_default().to_owned();
        let task = event["task_id"].as_str().map(str::to_owned);
        let mut payload = event["payload"].take();
        if let Some(arguments) = arguments {
            payload["activity"]["arguments"] = arguments.clone();
        }
        // The attempts between the tenth and this one are counted, not kept.
        if kind == "ActivityStarted" && !left_out.is_empty() {
            payload["attempts_not_recorded"] = json!({"first": left_out.start, "last": left_out.end - 1});
        }
        let sequence = Self::allocate_history_sequence(tx, run_id).await?;
        Self::record_allocated(tx, run_id, sequence, &kind, payload, task.as_deref(), None, None, false).await?;
        Ok(())
    }

    /// Before attempt `count` starts: drops the row and the task of the
    /// attempt that is now neither one of the first nor of the latest ones.
    pub(super) async fn drop_old_attempt(tx: &mut Transaction<'_, DB>, activity: &DB::Row, count: i64) -> Result<()> {
        let old = count - activity_attempts::LATEST_KEPT;
        if old <= activity_attempts::IN_HISTORY {
            return Ok(());
        }
        let execution = DB::string(activity, "id")?;
        let Some(attempt) = Self::query("SELECT id,workflow_task_id FROM activity_attempts WHERE activity_execution_id=$1 AND attempt_number=$2 AND status<>'running'")
            .bind(&execution).bind(old).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        Self::query("DELETE FROM activity_attempts WHERE id=$1").bind(DB::string(&attempt, "id")?).execute(&mut **tx).await?;
        if let Some(task) = DB::optional_string(&attempt, "workflow_task_id")? {
            Self::query("DELETE FROM workflow_tasks WHERE id=$1 AND status IN ('completed','cancelled','failed')")
                .bind(task).execute(&mut **tx).await?;
        }
        Ok(())
    }
}
