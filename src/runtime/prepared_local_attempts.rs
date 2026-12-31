//! Prepared local activities (Server #1827): the worker routes
//! `…/local-activities/prepare` and `…/local-activities/{attempt}/control`,
//! `heartbeat` and `outcome`, as the retired Laravel Server's
//! `PreparedLocalActivityController` answered them over Workflow's
//! `PortableLocalActivityPreparation`, `PortableLocalActivityControl` and
//! `LocalActivityExecutor::recordPortableOutcome` (contract 1).
//!
//! The worker asks the server to admit each local attempt before its
//! callback runs. Preparation records `ActivityScheduled` and
//! `ActivityStarted` under the worker's workflow claim, with a running
//! execution and attempt row, and keeps the claim's issued authority in the
//! task payload (`_server_prepared_local_activity_claims`). The supervisor
//! then polls `control`, the callback `heartbeat`s, and `outcome` records the
//! result: `ActivityCompleted`, a terminal `ActivityFailed`, or
//! `ActivityRetryScheduled`, which releases the claim to a new workflow task.
//!
//! A group checkpoint (`…/checkpoint-group`) admits a group's members
//! together, pending; prepare then starts each admitted member. When a
//! sibling's recovery released the claim that hosted the group, an earlier
//! member's retry passes along the group's chain of recoveries to the final
//! claim (`retryTaskMatches`). Contract 2 is not served.
//!
//! The descriptor and report fingerprints identify a retry of the same
//! request on this server. Core hashes its own normalized arrays; native
//! hashes its normalized descriptor, so the two values differ. No client
//! computes or compares them.
use super::external_resolution::PreparedCommands;
use super::validation::{self, Rule};
use super::local_activities::PreparedFields;
use super::prepared_local::{Capability, refused};
use super::store::{id, now};
use super::transaction::Transaction;
use super::{Result, RuntimeError, refuse};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The task payload key of each prepared attempt's issued authority.
const CLAIMS_KEY: &str = "_server_prepared_local_activity_claims";
/// `PreparedLocalActivityPolicy::remember`'s receipt schema.
const AUTHORITY_SCHEMA: &str = "durable-workflow.server.prepared-local-authority/v1";

const PREPARE_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("sequence", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("worker_attempt_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("descriptor", &[Rule::Required, Rule::Object]),
    ("descriptor.cancellation_scope_id", &[Rule::Sometimes, Rule::Required, Rule::String, Rule::Max(255)]),
];

const RECOVER_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("sequence", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("worker_attempt_id", &[Rule::Nullable, Rule::String, Rule::Max(255)]),
    ("descriptor", &[Rule::Required, Rule::Object]),
    ("descriptor.cancellation_scope_id", &[Rule::Sometimes, Rule::Required, Rule::String, Rule::Max(255)]),
];

/// The local cancellation policies Core serves, in canonical order.
pub(super) const LOCAL_CANCELLATION_POLICIES: &[&str] = &["try_cancel", "wait_cancellation_completed"];
pub(super) const POLICIES_CAPABILITY: &str = "prepared_local_activity_cancellation_policies";

/// `LocalActivityExecutor::recordInterruptedAttempt`'s failure.
const INTERRUPTED: &str = "Local activity attempt was interrupted before a terminal event.";
/// Its type, in a retry and in the final failure.
const INTERRUPTED_TYPE: &str = "interrupted";

/// The descriptor keys `normalizeDescriptor` admits.
const DESCRIPTOR_KEYS: &[&str] = &["type", "activity_type", "arguments", "payload_codec", "retry_policy",
    "start_to_close_timeout", "schedule_to_close_timeout", "heartbeat_timeout", "execution_mode",
    "cancellation_cleanup", "cancellation_policy", "cancellation_scope_id", "parallel_group_id", "parallel_group_kind",
    "parallel_group_mode", "parallel_group_base_sequence", "parallel_group_size", "parallel_group_index",
    "parallel_group_path"];

/// Contract 2's retry policy keys (`PreparedLocalRetryAdmission::descriptorIntent`).
const VERSIONED_RETRY_KEYS: &[&str] = &["contract_version", "snapshot_version", "mode", "maximum_interval_seconds"];

/// What a prepared attempt route does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Operation {
    Control,
    Heartbeat,
    Outcome,
    Acknowledge,
}

/// `PreparedLocalActivityPolicy::canReplayRun`'s capability half: a worker
/// that serves local policies replays any run without a read.
pub(super) fn serves_local_policies(capabilities: &Value) -> bool {
    let has = |capability: &str| capabilities.as_array().is_some_and(|items| items.iter().any(|item| item == capability));
    super::cooperative::supports(capabilities) && has(super::prepared_local::CAPABILITY) && has(POLICIES_CAPABILITY)
}

/// PHP's `toISOString()`: UTC, microseconds and `Z`.
fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn instant(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok()).map(|at| at.with_timezone(&Utc))
}

fn optional_iso(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |at| json!(iso(at)))
}

fn sha256(value: &Value) -> String {
    // A `Value` always serializes.
    let encoded = serde_json::to_vec(&super::json_order::sorted_keys(value)).unwrap_or_default();
    super::bundle_verifier::hex(&Sha256::digest(&encoded))
}

/// A descriptor after `normalizeDescriptor` (contract 1).
#[derive(Debug, Clone)]
struct Descriptor {
    fields: PreparedFields,
    retry_policy: Option<Value>,
    cancellation_policy: Option<String>,
    cancellation_scope_id: Option<String>,
    cancellation_cleanup: Option<Value>,
    grouped: bool,
    fingerprint: String,
}

/// `PortableLocalActivityPreparation::normalizeDescriptor` for contract 1, or
/// None when Core answers `invalid_local_activity_preparation`.
fn descriptor(raw: &Value, external: &PreparedCommands) -> Option<Descriptor> {
    let fields = raw.as_object()?;
    if raw["type"] != "record_local_activity"
        || fields.keys().any(|key| !DESCRIPTOR_KEYS.contains(&key.as_str()))
        || raw.get("execution_mode").is_some_and(|mode| mode != "local")
    {
        return None;
    }
    let cancellation_policy = match raw.get("cancellation_policy") {
        None => None,
        Some(Value::String(policy)) if matches!(policy.as_str(), "try_cancel" | "wait_cancellation_completed") => Some(policy.clone()),
        Some(_) => return None,
    };
    let cancellation_scope_id = match raw.get("cancellation_scope_id") {
        None => None,
        Some(Value::String(scope)) if !scope.trim().is_empty() && scope.len() <= 255 => Some(scope.clone()),
        Some(_) => return None,
    };
    if raw["retry_policy"].as_object().is_some_and(|policy| policy.keys().any(|key| VERSIONED_RETRY_KEYS.contains(&key.as_str()))) {
        return None;
    }
    let prepared = super::local_activities::prepared_fields(raw, external)?;
    let retry_policy = super::activity_failures::local_retry_policy(raw).ok()?;
    let cancellation_cleanup = match raw.get("cancellation_cleanup") {
        None => None,
        Some(proof) => {
            let proof = proof.as_object()?;
            let text = |field: &str| proof.get(field).and_then(Value::as_str).filter(|text| !text.trim().is_empty());
            if proof.keys().any(|key| !matches!(key.as_str(), "request_id" | "delivery_history_event_id" | "scope_id"))
                || text("request_id").is_none()
                || text("delivery_history_event_id").is_none()
                || proof.contains_key("scope_id") && text("scope_id").is_none_or(|scope| scope == "root")
            {
                return None;
            }
            let mut canonical = json!({"request_id": proof["request_id"], "delivery_history_event_id": proof["delivery_history_event_id"]});
            if let Some(scope) = proof.get("scope_id") {
                canonical["scope_id"] = scope.clone();
            }
            Some(canonical)
        }
    };
    let grouped = raw["parallel_group_path"].as_array().is_some_and(|path| !path.is_empty());
    let normalized = json!({
        "type": "record_local_activity",
        "execution_mode": "local",
        "activity_type": prepared.activity_type,
        "arguments": prepared.arguments,
        "payload_codec": prepared.payload_codec,
        "retry_policy": retry_policy,
        "cancellation_policy": cancellation_policy,
        "cancellation_scope_id": cancellation_scope_id,
        "cancellation_cleanup": cancellation_cleanup,
        "parallel_group_path": raw.get("parallel_group_path").cloned().unwrap_or(Value::Null),
    });
    Some(Descriptor {
        fields: prepared,
        retry_policy,
        cancellation_policy,
        cancellation_scope_id,
        cancellation_cleanup,
        grouped,
        fingerprint: sha256(&normalized),
    })
}

/// `parsePreparedLocalGroupCommands` for one member: a `prepare_local_activity`
/// that is a valid local descriptor inside an `all` parallel group, as the
/// `schedule_activity` shadow the completion rules check. None when Core
/// refuses the group's commands.
pub(super) fn group_member_shadow(raw: &Value) -> Option<Value> {
    let mut local = raw.as_object()?.clone();
    local.insert("type".into(), json!("record_local_activity"));
    let local = Value::Object(local);
    // Before its reference is verified, only the other fields count.
    let mut readable = local.clone();
    if readable["arguments"].get("external_payload").is_some() {
        readable["arguments"] = json!(crate::codec::ValueCodec::new().ok()?.encode(&crate::codec::Value::Null).ok()?);
    }
    let descriptor = descriptor(&readable, &PreparedCommands::new())?;
    let path = local["parallel_group_path"].as_array()?;
    if !descriptor.grouped || path.iter().any(|entry| !entry.is_object()
        || entry.get("parallel_group_mode").is_some_and(|mode| mode != "all"))
    {
        return None;
    }
    let Value::Object(mut shadow) = local else { return None };
    for key in ["execution_mode", "cancellation_cleanup", "cancellation_scope_id"] {
        shadow.remove(key);
    }
    // PHP's normalizer reads the arguments and their codec as one payload
    // (the descriptor has already checked they agree); native's activity
    // command takes that payload as an envelope.
    if let Some(codec) = shadow.remove("payload_codec") {
        if let Some(Value::String(blob)) = shadow.get("arguments").cloned() {
            shadow.insert("arguments".into(), json!({"codec": codec, "blob": blob}));
        }
    }
    shadow.insert("type".into(), json!("schedule_activity"));
    Some(Value::Object(shadow))
}

/// A group member's descriptor: its `prepare_local_activity` read as the
/// local descriptor `admitGroupMember` normalizes.
fn group_descriptor(raw: &Value, external: &PreparedCommands) -> Option<Descriptor> {
    let mut local = raw.as_object()?.clone();
    local.insert("type".into(), json!("record_local_activity"));
    descriptor(&Value::Object(local), external).filter(|descriptor| descriptor.grouped)
}

/// What a group admission adds to its member's `ActivityScheduled`.
pub(super) struct GroupAdmission<'a> {
    /// The member's normalized parallel group metadata.
    metadata: &'a Value,
    /// `local_group_admission`.
    admission: Value,
}

/// `normalizePortableReport` for contract 1, or None when Core answers
/// `invalid_local_activity_outcome`.
fn report(raw: &Value, external: &PreparedCommands) -> Option<Value> {
    let fields = raw.as_object()?;
    let allowed: &[&str] = match raw["outcome"].as_str() {
        Some("completed") => &["outcome", "result", "payload_codec"],
        Some("failed") => &["outcome", "message", "exception_type", "non_retryable"],
        Some("timed_out") => &["outcome"],
        _ => return None,
    };
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    match raw["outcome"].as_str()? {
        "completed" if raw["result"].get("external_payload").is_some() => {
            let result = external.get(&raw["result"]).filter(|prepared| !prepared.protected)?.stored();
            Some(json!({"outcome": "completed", "result": result, "payload_codec": "avro"}))
        }
        "completed" => {
            let (blob, codec) = match &raw["result"] {
                Value::String(blob) => (blob.clone(), raw["payload_codec"].as_str().map(str::to_owned)),
                Value::Object(envelope) if envelope.len() == 2 && envelope.get("blob").is_some_and(Value::is_string) => (
                    envelope["blob"].as_str()?.to_owned(),
                    envelope.get("codec").and_then(Value::as_str).map(str::to_owned),
                ),
                _ => return None,
            };
            if blob.is_empty() || codec.as_deref() != Some("avro") || crate::codec::check_levels(&blob).is_err()
                || raw.get("payload_codec").is_some_and(|explicit| explicit != "avro")
            {
                return None;
            }
            Some(json!({"outcome": "completed", "result": blob, "payload_codec": "avro"}))
        }
        "failed" => {
            let message = raw["message"].as_str()?;
            let exception_type = match raw.get("exception_type") {
                None => None,
                Some(value) => Some(value.as_str().filter(|text| !text.trim().is_empty())?),
            };
            let non_retryable = match raw.get("non_retryable") {
                None => false,
                Some(value) => value.as_bool()?,
            };
            Some(json!({"outcome": "failed", "message": message, "exception_type": exception_type, "non_retryable": non_retryable}))
        }
        _ => Some(json!({"outcome": "timed_out"})),
    }
}

/// Core's preparation answer (`PortableLocalActivityPreparation::response`).
fn preparation(reason: Option<&str>, execution: Option<&Value>, attempt: Option<&Value>, duplicate: bool, task_attempt: Option<i64>) -> Value {
    let field = |row: Option<&Value>, key: &str| row.map_or(Value::Null, |row| row[key].clone());
    json!({
        "prepared": reason.is_none(),
        "duplicate": duplicate,
        "reason": reason,
        "activity_execution_id": field(execution, "id"),
        "activity_attempt_id": field(attempt, "id"),
        "worker_attempt_id": field(attempt, "worker_attempt_id"),
        "attempt_number": field(attempt, "attempt_number"),
        "workflow_task_id": field(attempt, "workflow_task_id"),
        "workflow_task_attempt": task_attempt,
        "lease_owner": field(attempt, "lease_owner"),
        "lease_expires_at": field(attempt, "lease_expires_at"),
        "start_to_close_deadline_at": field(execution, "close_deadline_at"),
        "schedule_to_close_deadline_at": field(execution, "schedule_to_close_deadline_at"),
        "heartbeat_deadline_at": field(execution, "heartbeat_deadline_at"),
        "cancellation_cleanup": execution.map_or(Value::Null, |execution| execution["activity_options"]["cancellation_cleanup"].clone()),
        "server_time": iso(now()),
    })
}

fn refused_preparation(reason: &str) -> Value {
    preparation(Some(reason), None, None, false, None)
}

fn refused_recovery(reason: &str) -> Value {
    json!({"recovered": false, "duplicate": false, "reason": reason, "claim_released": false, "created_task_ids": []})
}

/// `PortableLocalActivityPreparation::recoveryReceipt`.
fn recovery_receipt(event_id: &str, event_type: &str, task_id: &Value, recorded_at: &Value, payload: &Value, duplicate: bool) -> Value {
    json!({
        "recovered": true,
        "duplicate": duplicate,
        "reason": null,
        "event_id": event_id,
        "event_type": event_type,
        "activity_execution_id": payload["activity_execution_id"],
        "activity_attempt_id": payload["activity_attempt_id"],
        "workflow_task_id": task_id,
        "recorded_at": recorded_at,
        "callback_stop_state": "unknown",
        "claim_released": event_type == "ActivityRetryScheduled",
        "created_task_ids": payload["retry_task_id"].as_str().map_or(json!([]), |task| json!([task])),
    })
}

/// `LocalActivityExecutor::timeoutKind`: the first due deadline, in Core's order.
fn local_timeout_kind<DB: super::backend::Backend>(execution: &DB::Row, at: DateTime<Utc>) -> Result<Option<&'static str>> {
    for (kind, field) in [("schedule_to_close", "schedule_to_close_deadline_at"), ("heartbeat", "heartbeat_deadline_at"),
        ("start_to_close", "close_deadline_at")]
    {
        if DB::optional_instant(execution, field)?.is_some_and(|deadline| at >= deadline) {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

/// `LocalActivityExecutor::timeoutMessage`.
fn local_timeout_message<DB: super::backend::Backend>(execution: &DB::Row, kind: &str) -> Result<String> {
    let label = DB::string(execution, "activity_type")?;
    let at = |field: &str| -> Result<String> {
        Ok(DB::optional_instant(execution, field)?
            .map_or_else(|| "unknown".to_owned(), |at| at.to_rfc3339_opts(SecondsFormat::Secs, false)))
    };
    Ok(match kind {
        "schedule_to_close" => format!("Local activity {label} schedule-to-close deadline expired at {}.", at("schedule_to_close_deadline_at")?),
        "heartbeat" => format!("Local activity {label} heartbeat deadline expired at {} (last heartbeat: {}).",
            at("heartbeat_deadline_at")?,
            DB::optional_instant(execution, "last_heartbeat_at")?.map_or_else(|| "never".to_owned(), |at| at.to_rfc3339_opts(SecondsFormat::Secs, false))),
        _ => format!("Local activity {label} start-to-close deadline expired at {}.", at("close_deadline_at")?),
    })
}

/// The original cleanup deadline a prepared cleanup execution runs under.
fn cleanup_deadline(options: &Value, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    step_deadline(&options["cancellation_cleanup"], at)
}

/// The deadline a cleanup snapshot sets for a step that begins at `at`. A
/// scope's date limits none of its steps, but an older Server recorded one
/// that may have passed (Server #2054).
fn step_deadline(snapshot: &Value, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    snapshot_deadline(snapshot).filter(|deadline| snapshot.get("scope_id").is_none() || at < *deadline)
}

/// `PortableLocalActivityCleanup::snapshotDeadline`: a snapshot's cleanup
/// deadline, under its scope authority's ceiling when scoped.
fn snapshot_deadline(snapshot: &Value) -> Option<DateTime<Utc>> {
    let deadline = instant(&snapshot["cleanup_deadline_at"])?;
    Some(instant(&snapshot["authority_deadline_at"]).map_or(deadline, |ceiling| deadline.min(ceiling)))
}

/// `PortableLocalActivityCleanup::bound`: the earlier of a deadline and the
/// cleanup deadline, which stands in for an absent deadline.
fn bound_by_cleanup(deadline: Option<DateTime<Utc>>, cleanup: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (deadline, cleanup) {
        (Some(deadline), Some(cleanup)) => Some(deadline.min(cleanup)),
        (deadline, cleanup) => cleanup.or(deadline),
    }
}

/// The controller's reply: the history refresh cursor, and 200 for an
/// accepted answer or a cancellation the attempt must stop for, 404 for an
/// unknown task or attempt, otherwise 409
/// (`PreparedLocalActivityController::reply`).
fn reply(mut response: Value) -> (StatusCode, Value) {
    response["history_refresh_page_token"] = json!("MA==");
    let reason = response["reason"].as_str();
    let stop = response.get("cancellation_request").is_some_and(|context| !context.is_null())
        || response["fenced"] == true && response["cancellation_scope"].is_object()
            && matches!(reason, Some("cancellation_scope_requested" | "cancellation_scope_deadline_expired"));
    let status = match reason {
        None => StatusCode::OK,
        Some(_) if stop => StatusCode::OK,
        Some("task_not_found" | "activity_attempt_not_found") => StatusCode::NOT_FOUND,
        Some(_) => StatusCode::CONFLICT,
    };
    (status, super::cancellation_scopes::enveloped(response))
}

fn not_found(reason: &str) -> (StatusCode, Value) {
    (StatusCode::NOT_FOUND, super::cancellation_scopes::enveloped(json!({"reason": reason})))
}

/// Laravel's 422, in the worker envelope.
fn validation(body: &Value, rules: &validation::Rules) -> Option<(StatusCode, Value)> {
    match validation::validate(body, rules) {
        Err(RuntimeError::Protocol { status, response }) => Some((status, super::cancellation_scopes::enveloped(response))),
        _ => None,
    }
}

/// Columns read back as the JSON the answers and history carry.
struct Rows;

impl Rows {
    fn execution<DB: super::backend::Backend>(row: &DB::Row) -> Result<Value> {
        Ok(json!({
            "id": DB::string(row, "id")?,
            "workflow_run_id": DB::string(row, "workflow_run_id")?,
            "sequence": DB::number(row, "sequence")?,
            "activity_type": DB::string(row, "activity_type")?,
            "activity_class": DB::string(row, "activity_class")?,
            "status": DB::string(row, "status")?,
            "attempt_count": DB::number(row, "attempt_count")?,
            "current_attempt_id": DB::optional_string(row, "current_attempt_id")?,
            "retry_policy": DB::optional_document_row(row, "retry_policy")?,
            "activity_options": DB::optional_document_row(row, "activity_options")?.unwrap_or(json!({})),
            "close_deadline_at": optional_iso(DB::optional_instant(row, "close_deadline_at")?),
            "schedule_to_close_deadline_at": optional_iso(DB::optional_instant(row, "schedule_to_close_deadline_at")?),
            "heartbeat_deadline_at": optional_iso(DB::optional_instant(row, "heartbeat_deadline_at")?),
        }))
    }

    fn attempt<DB: super::backend::Backend>(row: &DB::Row) -> Result<Value> {
        Ok(json!({
            "id": DB::string(row, "id")?,
            "workflow_run_id": DB::string(row, "workflow_run_id")?,
            "activity_execution_id": DB::string(row, "activity_execution_id")?,
            "workflow_task_id": DB::optional_string(row, "workflow_task_id")?,
            "worker_attempt_id": DB::optional_string(row, "worker_attempt_id")?,
            "attempt_number": DB::number(row, "attempt_number")?,
            "status": DB::string(row, "status")?,
            "lease_owner": DB::optional_string(row, "lease_owner")?,
            "started_at": optional_iso(DB::optional_instant(row, "started_at")?),
            "last_heartbeat_at": optional_iso(DB::optional_instant(row, "last_heartbeat_at")?),
            "lease_expires_at": optional_iso(DB::optional_instant(row, "lease_expires_at")?),
            "closed_at": optional_iso(DB::optional_instant(row, "closed_at")?),
        }))
    }
}

/// `LocalActivityExecutor::attemptSnapshot`.
fn attempt_snapshot(attempt: &Value) -> Value {
    json!({
        "id": attempt["id"],
        "activity_execution_id": attempt["activity_execution_id"],
        "task_id": attempt["workflow_task_id"],
        "attempt_number": attempt["attempt_number"],
        "status": attempt["status"],
        "lease_owner": attempt["lease_owner"],
        "worker_attempt_id": attempt["worker_attempt_id"],
        "started_at": attempt["started_at"],
        "last_heartbeat_at": attempt["last_heartbeat_at"],
        "lease_expires_at": attempt["lease_expires_at"],
        "closed_at": attempt["closed_at"],
    })
}

/// `LocalActivityRuntime::eventPayload`: the local markers before the event's
/// own fields.
fn local_event(fields: Value) -> Value {
    let mut payload = json!({"execution_mode": "local", "local_activity": true});
    if let Value::Object(fields) = fields {
        for (key, value) in fields {
            payload[key] = value;
        }
    }
    payload
}

store_methods! {
    /// An execution's `activity` snapshot, with the local markers PHP's
    /// `ActivitySnapshot::fromExecution` gives a local execution.
    fn local_snapshot(row: &DB::Row) -> Result<Value> {
        let mut snapshot = Self::activity_payload(row)?["activity"].take();
        snapshot["payload_codec"] = json!(DB::optional_string(row, "payload_codec")?.unwrap_or_else(|| "avro".to_owned()));
        Ok(snapshot)
    }

    /// `PreparedLocalActivityPolicy::currentClaim`: the task's claim, when it
    /// supports cooperative cancellation and was issued to a worker that
    /// registered `prepared_local_activities`.
    fn prepared_claim(task: &DB::Row) -> Result<Option<Value>> {
        let payload = DB::document_row(task, "payload")?;
        Ok((Self::claim_supports_cancellation(task)? && super::prepared_local::claim_prepared(&payload))
            .then(|| payload[super::cooperative::CLAIM_KEY].clone()))
    }

    /// `PreparedLocalActivityPolicy::canReplayRun`: a run whose local
    /// activity authored a cancellation policy replays only on a worker that
    /// serves local policies.
    pub(super) async fn replays_local_policies(connection: &mut DB::Connection, run_id: &str, capabilities: &Value) -> Result<bool> {
        if serves_local_policies(capabilities) {
            return Ok(true);
        }
        Ok(Self::scalar(DB::LOCAL_POLICY_EXECUTIONS).bind(run_id).fetch_one(&mut *connection).await? == 0)
    }

    /// `supportsCancellationPolicies` for the task's current claim.
    fn claim_supports_cancellation_policies(task: &DB::Row) -> Result<bool> {
        Ok(Self::prepared_claim(task)?.is_some_and(|claim| claim["capabilities"].as_array()
            .is_some_and(|capabilities| capabilities.iter().any(|capability| capability == POLICIES_CAPABILITY))))
    }

    /// `PreparedLocalActivityPolicy::originalClaim`: the claim that admitted
    /// this attempt, whatever claim the task holds now.
    fn original_claim(task: &DB::Row, attempt: &Value, owner: &str, task_attempt: i64) -> Result<Option<Value>> {
        let payload = DB::document_row(task, "payload")?;
        let receipt = &payload[CLAIMS_KEY][attempt["id"].as_str().unwrap_or_default()];
        let claim = &receipt["claim"];
        let task_id = DB::string(task, "id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let matches = claim.is_object()
            && receipt["schema"] == AUTHORITY_SCHEMA
            && receipt["activity_execution_id"] == attempt["activity_execution_id"]
            && receipt["activity_attempt_id"] == attempt["id"]
            && receipt["worker_attempt_id"] == attempt["worker_attempt_id"]
            && attempt["workflow_task_id"] == json!(task_id)
            && attempt["workflow_run_id"] == json!(run_id)
            && attempt["lease_owner"] == json!(owner)
            && task_attempt >= 1
            && claim["task_id"] == json!(task_id)
            && claim["run_id"] == json!(run_id)
            && claim["namespace"] == json!(DB::string(task, "namespace")?)
            && claim["worker_id"] == json!(owner)
            && claim["lease_owner"] == json!(owner)
            && claim["attempt"].as_i64() == Some(task_attempt)
            && super::cooperative::supports(&claim["capabilities"])
            && super::prepared_local::claim_prepared(&payload);
        Ok(matches.then(|| claim.clone()))
    }

    /// POST …/local-activities/prepare and recover.
    /// `PreparedLocalActivityController::admit` (contract 1).
    pub(crate) async fn admit_local_activity(&self, task_id: &str, body: Value, protocol: &str, recover: bool,
        external: PreparedCommands) -> Result<(StatusCode, Value)>
    {
        let body = validation::request_fields(body.clone());
        if let Some(invalid) = validation(&body, if recover { RECOVER_RULES } else { PREPARE_RULES }) {
            return Ok(invalid);
        }
        let raw = &body["descriptor"];
        if raw["retry_policy"].as_object().is_some_and(|policy| policy.keys().any(|key| VERSIONED_RETRY_KEYS.contains(&key.as_str()))) {
            return Ok(refused(&body, &["installed_runtime_prepared_local_retry"], Capability::Retry));
        }
        let owner = body["lease_owner"].as_str().unwrap_or_default().to_owned();
        let task_attempt = body["workflow_task_attempt"].as_i64().unwrap_or_default();
        let sequence = body["sequence"].as_i64().unwrap_or_default();
        let worker_attempt_id = body["worker_attempt_id"].as_str().unwrap_or_default().to_owned();
        let mut tx = self.begin().await?;
        let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?
        else {
            tx.rollback().await?;
            return Ok(not_found("task_not_found"));
        };
        // `cancellationPolicyRefusal`: an authored policy needs a claim
        // issued with the policy capability.
        if raw.get("cancellation_policy").is_some() {
            let mut unavailable = Vec::new();
            if !matches!(raw["cancellation_policy"].as_str(), Some(policy) if LOCAL_CANCELLATION_POLICIES.contains(&policy)) {
                unavailable.push("local_activity_cancellation_policy");
            }
            if !Self::claim_supports_cancellation_policies(&task)? {
                unavailable.push("worker_claim_cancellation_policy_capability");
            }
            if !unavailable.is_empty() {
                tx.rollback().await?;
                return Ok((StatusCode::CONFLICT, super::cancellation_scopes::enveloped(json!({
                    "reason": "prepared_local_activity_cancellation_policy_not_supported",
                    "recorded": false,
                    "worker_id": DB::optional_string(&task, "lease_owner")?.unwrap_or_else(|| owner.clone()),
                    "requested_policy": raw["cancellation_policy"],
                    "supported_policies": LOCAL_CANCELLATION_POLICIES,
                    "required_capability": POLICIES_CAPABILITY,
                    "minimum_protocol_version": "1.20",
                    "requested_version": protocol,
                    "unavailable": unavailable,
                    "remediation": "Use an installed backend with the requested local policy and a new protocol 1.20 claim issued with prepared_local_activity_cancellation_policies. Local abandon requires independently bounded remote work.",
                }))));
            }
        }
        let Some(claim) = Self::prepared_claim(&task)? else {
            tx.rollback().await?;
            return Ok(refused(&body, &["worker_claim_capability"], Capability::Prepared));
        };
        Self::verify_lease_credential(&mut tx, self.namespace.as_ref(), &owner, &body).await?;
        if let Some(reason) = self.lease_owner_refusal(&mut tx, &self.namespace, &owner).await? {
            tx.rollback().await?;
            return Ok((StatusCode::CONFLICT, super::cancellation_scopes::enveloped(json!({"reason": reason}))));
        }
        let answer = if recover {
            self.recover_in(&mut tx, &task, &owner, task_attempt, sequence, raw, &external).await?
        } else {
            self.prepare_in(&mut tx, &task, &claim, &owner, task_attempt, sequence, &worker_attempt_id, raw, &external).await?
        };
        // A refusal that recorded an event (`expirePortableRetry`) keeps it.
        if answer["prepared"] == true || answer["recovered"] == true || answer.get("event_id").is_some() || answer["fenced"] == true {
            tx.commit().await?;
            self.wake.notify_waiters();
        } else {
            tx.rollback().await?;
        }
        Ok(reply(answer))
    }

    /// Core's `prepareForContract` (contract 1), in the route's transaction,
    /// then the claim's authority receipt (`PreparedLocalActivityPolicy::remember`).
    #[allow(clippy::too_many_arguments)]
    async fn prepare_in(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row, claim: &Value, owner: &str, task_attempt: i64,
        sequence: i64, worker_attempt_id: &str, raw: &Value, external: &PreparedCommands) -> Result<Value>
    {
        if worker_attempt_id.trim().is_empty() {
            return Ok(refused_preparation("invalid_local_activity_preparation"));
        }
        let Some(descriptor) = descriptor(raw, external) else {
            return Ok(refused_preparation("invalid_local_activity_preparation"));
        };
        let task_id = DB::string(task, "id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let Some(run) = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_optional(&mut **tx).await? else {
            return Ok(refused_preparation("workflow_claim_not_found"));
        };
        let at = now();
        let expires = DB::optional_instant(task, "lease_expires_at")?;
        if DB::string(task, "task_type")? != "workflow" || DB::string(task, "status")? != "leased"
            || DB::optional_string(task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(task, "attempt_count")? != task_attempt
        {
            return Ok(refused_preparation("workflow_claim_mismatch"));
        }
        if expires.is_none_or(|expires| at >= expires) {
            return Ok(refused_preparation("workflow_claim_expired"));
        }
        if super::run_observation_store::terminal(&DB::string(&run, "status")?) {
            return Ok(refused_preparation("run_closed"));
        }
        // A scoped local activity is a member of its recorded scope, or
        // cleanup proving that scope's delivery (Server #1808).
        let operation_scope = descriptor.cancellation_scope_id.as_deref().unwrap_or(super::cancellation_scopes::ROOT);
        let proof = Self::cleanup_proof(tx, &run, &descriptor, sequence).await?;
        let scoped_proof = proof.as_ref().is_some_and(|proof| proof.get("scope_id").is_some());
        if !Self::scope_recorded_before(tx, &run_id, operation_scope, sequence).await? {
            return Ok(refused_preparation("local_activity_scope_not_recorded"));
        }
        let cleanup = match &proof {
            None => None,
            Some(proof) => {
                let snapshot = if scoped_proof {
                    Self::scoped_cleanup_snapshot(tx, &run_id, proof, sequence, operation_scope).await?
                } else {
                    Self::cleanup_snapshot(tx, &run, proof, sequence).await?
                };
                match snapshot {
                    Some(snapshot) => Some(snapshot),
                    None => return Ok(refused_preparation("local_activity_cleanup_authority_mismatch")),
                }
            }
        };
        if operation_scope != super::cancellation_scopes::ROOT
            && let Some(refusal) = Self::operation_admission_refusal(tx, &run_id, operation_scope, sequence, proof.as_ref()).await?
        {
            return Ok(refused_preparation(refusal));
        }
        let mut shielded = None;
        if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() {
            shielded = Self::shielded_work(tx, &run, operation_scope).await?;
            let belongs = match &cleanup {
                Some(snapshot) => Self::cleanup_belongs(tx, &run, snapshot).await?,
                None => shielded.is_some(),
            };
            if !belongs {
                return Ok(refused_preparation(if cleanup.is_some() && !scoped_proof { "local_activity_cleanup_authority_mismatch" } else { "cancellation_requested" }));
            }
        }
        if let Some(snapshot) = cleanup.as_ref().or(shielded.as_ref())
            && Self::cleanup_ends(&run, snapshot)?.is_some_and(|deadline| at >= deadline)
        {
            return Ok(refused_preparation(if scoped_proof { "local_activity_cleanup_deadline_expired" } else { "cancellation_deadline_expired" }));
        }
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter().flatten().any(|deadline| at >= deadline)
        {
            return Ok(refused_preparation("run_deadline_expired"));
        }
        let existing = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND sequence=$2")
            .bind(&run_id).bind(sequence).fetch_optional(&mut **tx).await?;
        let (execution, attempt, duplicate) = if let Some(existing) = existing {
            let execution = Rows::execution::<DB>(&existing)?;
            let Some(current) = execution["current_attempt_id"].as_str() else {
                // A group member its checkpoint admitted without an attempt.
                if !descriptor.grouped {
                    return Ok(refused_preparation("local_activity_previous_attempt_unresolved"));
                }
                let attempt = match self.prepare_admitted_member(tx, task, &run, &existing, &execution, worker_attempt_id, &descriptor, cleanup.as_ref(), task_attempt, at).await? {
                    Ok(attempt) => attempt,
                    Err(refusal) => return Ok(refusal),
                };
                if !Self::remember_authority(tx, &task_id, claim, &attempt).await? {
                    return Ok(refused(&json!({"lease_owner": owner}), &["original_claim_persistence"], Capability::Prepared).1);
                }
                let execution = Self::execution_json(tx, &execution["id"]).await?;
                return Ok(preparation(None, Some(&execution), Some(&attempt), false, Some(task_attempt)));
            };
            let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(current).fetch_optional(&mut **tx).await? else {
                return Ok(refused_preparation("local_activity_previous_attempt_unresolved"));
            };
            let attempt = Rows::attempt::<DB>(&attempt)?;
            if execution["status"] == "pending" {
                match self.prepare_retry(tx, task, &run, &existing, &execution, &attempt, worker_attempt_id, &descriptor, at).await? {
                    Ok(started) => (Self::execution_json(tx, &execution["id"]).await?, started, false),
                    Err(refusal) => return Ok(refusal),
                }
            } else {
                if let Some(reason) = self.duplicate_refusal(tx, task, &run, &execution, &attempt, worker_attempt_id, &descriptor, task_attempt, at).await? {
                    return Ok(refused_preparation(reason));
                }
                (execution, attempt, true)
            }
        } else {
            if Self::authored_sequence(tx, &run_id).await? + 1 != sequence {
                return Ok(refused_preparation("local_activity_command_prefix_not_recorded"));
            }
            if descriptor.grouped {
                return Ok(refused_preparation("local_activity_group_not_admitted"));
            }
            self.claim_payload(tx, external, &raw["arguments"]).await?;
            let execution_id = self.create_prepared_execution(tx, &run, &task_id, sequence, &descriptor, cleanup.as_ref(), task_attempt, worker_attempt_id, at, None).await?;
            let execution_row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
            let attempt = self.start_prepared_attempt(tx, &run_id, task, &execution_row, worker_attempt_id, &descriptor.fingerprint, task_attempt, at).await?;
            (Self::execution_json(tx, &json!(execution_id)).await?, attempt, false)
        };
        if !Self::remember_authority(tx, &task_id, claim, &attempt).await? {
            return Ok(refused(&json!({"lease_owner": owner}), &["original_claim_persistence"], Capability::Prepared).1);
        }
        Ok(preparation(None, Some(&execution), Some(&attempt), duplicate, Some(task_attempt)))
    }

    /// `admitGroupMember`: one prepared member of a group checkpoint, at the
    /// next sequence, as a pending local execution with no attempt. Its
    /// callback starts only when the worker prepares it. Err names Core's
    /// refusal of the whole checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn admit_group_member(&self, tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, sequence: &mut i64,
        raw: &Value, shadow: &Value, external: &PreparedCommands, checkpoint_id: &str, batch_fingerprint: &str, task_attempt: i64)
        -> Result<std::result::Result<Value, &'static str>>
    {
        let invalid = "invalid_local_activity_checkpoint_commands";
        let Some(descriptor) = group_descriptor(raw, external) else {
            return Ok(Err(invalid));
        };
        let run_id = DB::string(run, "id")?;
        let task_id = DB::string(task, "id")?;
        *sequence += 1;
        let at = *sequence;
        let metadata = super::selections::metadata(shadow, "activity")?;
        if super::selections::check_sequence(&metadata, at).is_err() || metadata["parallel_group_path"].as_array().is_none_or(Vec::is_empty) {
            return Ok(Err(invalid));
        }
        let scope = descriptor.cancellation_scope_id.as_deref().unwrap_or(super::cancellation_scopes::ROOT);
        if !Self::scope_recorded_before(tx, &run_id, scope, at).await? {
            return Ok(Err("local_activity_scope_not_recorded"));
        }
        let proof = Self::cleanup_proof(tx, run, &descriptor, at).await?;
        let cleanup = match &proof {
            None => None,
            Some(proof) => match Self::member_cleanup(tx, run, proof, at, scope).await? {
                Some(snapshot) => Some(snapshot),
                None => return Ok(Err("local_activity_cleanup_authority_mismatch")),
            },
        };
        // Its prepare would be refused, and the recorded member never start.
        if scope != super::cancellation_scopes::ROOT
            && let Some(refusal) = Self::operation_admission_refusal(tx, &run_id, scope, at, proof.as_ref()).await?
        {
            return Ok(Err(refusal));
        }
        let mut admission = json!({
            "version": 1,
            "descriptor_fingerprint": descriptor.fingerprint,
            "checkpoint_id": checkpoint_id,
            "batch_fingerprint": batch_fingerprint,
            "workflow_task_attempt": task_attempt,
        });
        if let Some(cleanup) = &cleanup {
            admission["cancellation_cleanup"] = cleanup.clone();
        }
        let group = GroupAdmission { metadata: &metadata, admission };
        self.claim_payload(tx, external, &raw["arguments"]).await?;
        let execution_id = self.create_prepared_execution(tx, run, &task_id, at, &descriptor, cleanup.as_ref(), task_attempt, "", now(), Some(&group)).await?;
        Ok(Ok(json!({"sequence": at, "activity_execution_id": execution_id})))
    }

    /// When the run ends a cleanup with this snapshot. For a scope's cleanup
    /// that is only the run's own cancellation, not the scope's date (Server
    /// #2054).
    fn cleanup_ends(run: &DB::Row, snapshot: &Value) -> Result<Option<DateTime<Utc>>> {
        if snapshot.get("scope_id").is_none() {
            return Ok(snapshot_deadline(snapshot));
        }
        DB::optional_instant(run, "cancellation_deadline_at")
    }

    /// A member's cleanup proof as `PortableLocalActivityCleanup::snapshot`
    /// reads it: scoped when it names a scope, otherwise the run's request.
    async fn member_cleanup(tx: &mut Transaction<'_, DB>, run: &DB::Row, proof: &Value, sequence: i64, scope: &str) -> Result<Option<Value>> {
        if proof.get("scope_id").is_some() {
            Self::scoped_cleanup_snapshot(tx, &DB::string(run, "id")?, proof, sequence, scope).await
        } else {
            Self::cleanup_snapshot(tx, run, proof, sequence).await
        }
    }

    /// The proof that a local activity belongs to the cleanup of its cancelled
    /// run: the worker's own, or once the request is delivered the delivery
    /// itself, because a cleanup may use every step (Server #2073).
    async fn cleanup_proof(tx: &mut Transaction<'_, DB>, run: &DB::Row, descriptor: &Descriptor, sequence: i64) -> Result<Option<Value>> {
        if descriptor.cancellation_cleanup.is_some() {
            return Ok(descriptor.cancellation_cleanup.clone());
        }
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        let Some(delivery) = Self::query("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' AND workflow_command_id=$2 ORDER BY sequence LIMIT 1")
            .bind(DB::string(run, "id")?).bind(&request_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let proof = json!({"request_id": request_id, "delivery_history_event_id": DB::string(&delivery, "id")?});
        Ok(Self::cleanup_snapshot(tx, run, &proof, sequence).await?.map(|_| proof))
    }

    /// Why a group can't start after the run's cancellation was requested:
    /// before the delivery, or once the time for the cleanup is over. None
    /// admits it.
    pub(super) async fn group_cleanup_refusal(tx: &mut Transaction<'_, DB>, run: &DB::Row,
        members: &std::collections::BTreeMap<usize, Value>, external: &PreparedCommands, start_sequence: i64) -> Result<Option<&'static str>>
    {
        for (index, raw) in members {
            let sequence = start_sequence + i64::try_from(*index).unwrap_or(i64::MAX - start_sequence);
            let Some(descriptor) = group_descriptor(raw, external) else {
                return Ok(Some("cancellation_requested"));
            };
            let scope = descriptor.cancellation_scope_id.as_deref().unwrap_or(super::cancellation_scopes::ROOT);
            let Some(proof) = Self::cleanup_proof(tx, run, &descriptor, sequence).await? else {
                match Self::shielded_work(tx, run, scope).await? {
                    Some(work) if snapshot_deadline(&work).is_some_and(|deadline| now() < deadline) => continue,
                    Some(_) => return Ok(Some("cancellation_deadline_expired")),
                    None => return Ok(Some("cancellation_requested")),
                }
            };
            let Some(snapshot) = Self::member_cleanup(tx, run, &proof, sequence, scope).await? else {
                return Ok(Some("cancellation_requested"));
            };
            if !Self::cleanup_belongs(tx, run, &snapshot).await? {
                return Ok(Some("cancellation_requested"));
            }
            if Self::cleanup_ends(run, &snapshot)?.is_some_and(|deadline| now() >= deadline) {
                return Ok(Some(if proof.get("scope_id").is_some() { "local_activity_cleanup_authority_expired" } else { "cancellation_deadline_expired" }));
            }
        }
        Ok(members.is_empty().then_some("cancellation_requested"))
    }

    /// `prepareAdmittedMember`: the first attempt of a member its group
    /// checkpoint admitted, when the member, its group's receipt and this
    /// descriptor all agree.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_admitted_member(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row, run: &DB::Row, execution_row: &DB::Row,
        execution: &Value, worker_attempt_id: &str, descriptor: &Descriptor, cleanup: Option<&Value>, task_attempt: i64,
        at: DateTime<Utc>) -> Result<std::result::Result<Value, Value>>
    {
        let mismatch = || Ok(Err(refused_preparation("local_activity_group_admission_mismatch")));
        let run_id = DB::string(run, "id")?;
        let mut scheduled = None;
        for row in Self::query("SELECT payload,workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityScheduled' ORDER BY sequence")
            .bind(&run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_execution_id"] == execution["id"] {
                scheduled = Some((payload, DB::optional_string(&row, "workflow_task_id")?));
                break;
            }
        }
        let Some((scheduled, Some(original_task))) = scheduled else {
            return mismatch();
        };
        let Some(original) = Self::query("SELECT payload FROM workflow_tasks WHERE id=$1").bind(&original_task).fetch_optional(&mut **tx).await? else {
            return mismatch();
        };
        let receipt = &DB::document_row(&original, "payload")?["portable_local_group_checkpoint"];
        let admission = &scheduled["local_group_admission"];
        let member = receipt["local_activities"].as_array().is_some_and(|members| members.iter().any(|member| {
            member["sequence"] == execution["sequence"] && member["activity_execution_id"] == execution["id"]
        }));
        let stored_cleanup = &execution["activity_options"]["cancellation_cleanup"];
        let path = DB::optional_document_row(execution_row, "parallel_group_path")?.unwrap_or(Value::Null);
        if execution["activity_options"]["execution_mode"] != "local" || execution["status"] != "pending"
            || execution["attempt_count"] != 0 || !execution["current_attempt_id"].is_null()
            || admission["version"] != 1 || admission["descriptor_fingerprint"] != json!(descriptor.fingerprint)
            || admission["checkpoint_id"] != receipt["checkpoint_id"] || admission["batch_fingerprint"] != receipt["fingerprint"]
            || admission["workflow_task_attempt"] != receipt["workflow_task_attempt"]
            || receipt["task_id"] != json!(original_task) || receipt["workflow_run_id"] != json!(run_id) || !member
            || scheduled["sequence"] != execution["sequence"] || scheduled["local_activity"] != true
            || *stored_cleanup != cleanup.cloned().unwrap_or(Value::Null)
            || path.as_array().is_none_or(Vec::is_empty) || scheduled["parallel_group_path"] != path
        {
            return mismatch();
        }
        let deadline = execution["schedule_to_close_deadline_at"].as_str()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok()).map(|deadline| deadline.with_timezone(&Utc));
        if deadline.is_some_and(|deadline| at >= deadline) {
            return Ok(Err(refused_preparation("local_activity_deadline_expired")));
        }
        let attempt = self.start_prepared_attempt(tx, &run_id, task, execution_row, worker_attempt_id, &descriptor.fingerprint, task_attempt, at).await?;
        Ok(Ok(attempt))
    }

    async fn execution_json(tx: &mut Transaction<'_, DB>, execution_id: &Value) -> Result<Value> {
        let row = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(execution_id.as_str().unwrap_or_default()).fetch_one(&mut **tx).await?;
        Rows::execution::<DB>(&row)
    }

    /// `PreparedLocalActivityPolicy::remember`: keep the claim that admitted
    /// this attempt on the task, once.
    async fn remember_authority(tx: &mut Transaction<'_, DB>, task_id: &str, claim: &Value, attempt: &Value) -> Result<bool> {
        let row = Self::query("SELECT payload FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_one(&mut **tx).await?;
        let mut payload = DB::document_row(&row, "payload")?;
        if !payload.is_object() {
            payload = json!({});
        }
        let attempt_id = attempt["id"].as_str().unwrap_or_default();
        if attempt["workflow_task_id"] != json!(task_id) || attempt["lease_owner"] != claim["lease_owner"]
            || attempt["worker_attempt_id"].as_str().is_none_or(str::is_empty)
        {
            return Ok(false);
        }
        if let Some(existing) = payload[CLAIMS_KEY].get(attempt_id) {
            return Ok(&existing["claim"] == claim);
        }
        if !payload[CLAIMS_KEY].is_object() {
            payload[CLAIMS_KEY] = json!({});
        }
        payload[CLAIMS_KEY][attempt_id] = json!({
            "schema": AUTHORITY_SCHEMA,
            "claim": claim,
            "activity_execution_id": attempt["activity_execution_id"],
            "activity_attempt_id": attempt_id,
            "worker_attempt_id": attempt["worker_attempt_id"],
        });
        Self::query("UPDATE workflow_tasks SET payload=$1 WHERE id=$2")
            .bind(DB::document(&payload)).bind(task_id).execute(&mut **tx).await?;
        Ok(true)
    }

    /// `createExecution`: a pending local execution and its `ActivityScheduled`.
    /// A group member keeps its parallel group, and its event carries the
    /// group admission instead of a preparation.
    #[allow(clippy::too_many_arguments)]
    async fn create_prepared_execution(&self, tx: &mut Transaction<'_, DB>, run: &DB::Row, task_id: &str, sequence: i64,
        descriptor: &Descriptor, cleanup: Option<&Value>, task_attempt: i64, worker_attempt_id: &str, at: DateTime<Utc>,
        group: Option<&GroupAdmission<'_>>) -> Result<String>
    {
        let run_id = DB::string(run, "id")?;
        let execution_id = id();
        let mut schedule_to_close = descriptor.fields.timeouts[1]
            .and_then(chrono::Duration::try_seconds)
            .and_then(|timeout| at.checked_add_signed(timeout));
        let mut options = json!({"execution_mode": "local", "queue_bypassed": true, "routing": "workflow_worker_process"});
        if let Some(policy) = &descriptor.cancellation_policy {
            options["cancellation_policy"] = json!(policy);
        }
        // Scoped cleanup keeps its authored scope, as replay reads it.
        if let Some(scope) = descriptor.cancellation_scope_id.as_deref().filter(|scope| *scope != super::cancellation_scopes::ROOT) {
            options["cancellation_scope_id"] = json!(scope);
        }
        // Cleanup runs no later than its request's cleanup deadline.
        if let Some(cleanup) = cleanup {
            let deadline = step_deadline(cleanup, at);
            schedule_to_close = match (schedule_to_close, deadline) {
                (Some(own), Some(deadline)) => Some(own.min(deadline)),
                (own, deadline) => deadline.or(own),
            };
            options["cancellation_cleanup"] = cleanup.clone();
        }
        tx.charge_rows(1)?;
        let path = group.map_or(Value::Null, |group| group.metadata["parallel_group_path"].clone());
        Self::query("INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_class,activity_type,status,payload_codec,arguments,connection,queue,attempt_count,retry_policy,activity_options,schedule_to_close_deadline_at,created_at,updated_at,parallel_group_path) VALUES ($1,$2,$3,$4,$5,'pending',$6,$7,$8,$9,0,$10,$11,$12,$13,$14,$15)")
            .bind(&execution_id).bind(&run_id).bind(sequence).bind(&descriptor.fields.activity_type).bind(&descriptor.fields.activity_type)
            .bind(&descriptor.fields.payload_codec).bind(&descriptor.fields.arguments)
            .bind(DB::optional_string(run, "connection")?.as_deref()).bind(DB::optional_string(run, "queue")?.as_deref())
            .bind(descriptor.retry_policy.as_ref().map(DB::document)).bind(DB::document(&options))
            .bind(DB::optional_time(schedule_to_close)).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(DB::optional_document(&path))
            .execute(&mut **tx).await?;
        let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
        let mut payload = local_event(json!({
            "activity_execution_id": execution_id,
            "activity_class": descriptor.fields.activity_type,
            "activity_type": descriptor.fields.activity_type,
            "sequence": sequence,
            "workflow_task_id": task_id,
            "activity": Self::local_snapshot(&row)?,
        }));
        if let Some(group) = group {
            // `LocalActivityRuntime::eventPayload`: the innermost group's
            // fields and the path, then the admission (`admitGroupMember`).
            for (key, value) in super::activity_metadata::payload_for_path(group.metadata) {
                payload[key] = value;
            }
            payload["local_group_admission"] = group.admission.clone();
        } else {
            payload["local_preparation"] = json!({
                "version": 1,
                "descriptor_fingerprint": descriptor.fingerprint,
                "worker_attempt_id": worker_attempt_id,
                "workflow_task_attempt": task_attempt,
            });
            // The preparation PHP records on both events, cleanup included.
            if let Some(cleanup) = cleanup {
                payload["local_preparation"]["cancellation_cleanup"] = cleanup.clone();
            }
        }
        Self::append(tx, &run_id, "ActivityScheduled", payload, Some(task_id), None).await?;
        tx.summary_changed(&run_id);
        Ok(execution_id)
    }

    /// `LocalActivityExecutor::startPortableAttempt`: the next attempt runs
    /// under the hosting claim's lease, and `ActivityStarted` keeps the
    /// preparation that admitted it.
    #[allow(clippy::too_many_arguments)]
    async fn start_prepared_attempt(&self, tx: &mut Transaction<'_, DB>, run_id: &str, task: &DB::Row, execution: &DB::Row,
        worker_attempt_id: &str, fingerprint: &str, task_attempt: i64, at: DateTime<Utc>) -> Result<Value>
    {
        let execution_id = DB::string(execution, "id")?;
        let task_id = DB::string(task, "id")?;
        let attempt_id = id();
        let number = DB::number(execution, "attempt_count")? + 1;
        let policy = DB::optional_document_row(execution, "retry_policy")?.unwrap_or(Value::Null);
        // `PortableLocalActivityCleanup::bound`: cleanup never outlives its
        // original deadline, so each deadline and the lease stop there.
        let cleanup = cleanup_deadline(&DB::optional_document_row(execution, "activity_options")?.unwrap_or(Value::Null), at);
        let close = bound_by_cleanup(super::activity_deadlines::deadline(&policy, "start_to_close_timeout", at)?, cleanup);
        let heartbeat = bound_by_cleanup(super::activity_deadlines::deadline(&policy, "heartbeat_timeout", at)?, cleanup);
        let lease = DB::optional_instant(task, "lease_expires_at")?.map(|lease| cleanup.map_or(lease, |cleanup| lease.min(cleanup)));
        tx.charge_rows(1)?;
        Self::query("UPDATE activity_executions SET status='running',attempt_count=$1,current_attempt_id=$2,started_at=$3,last_heartbeat_at=$4,close_deadline_at=$5,heartbeat_deadline_at=$6,updated_at=$7 WHERE id=$8")
            .bind(number).bind(&attempt_id).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(DB::optional_time(close)).bind(DB::optional_time(heartbeat)).bind(DB::bind_time(at)).bind(&execution_id)
            .execute(&mut **tx).await?;
        Self::query("INSERT INTO activity_attempts(id,workflow_run_id,activity_execution_id,workflow_task_id,worker_attempt_id,attempt_number,status,lease_owner,started_at,last_heartbeat_at,lease_expires_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,'running',$7,$8,$9,$10,$11,$12)")
            .bind(&attempt_id).bind(run_id).bind(&execution_id).bind(&task_id).bind(worker_attempt_id).bind(number)
            .bind(DB::optional_string(task, "lease_owner")?.as_deref()).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .bind(DB::optional_time(lease)).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .execute(&mut **tx).await?;
        let execution = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
        let attempt = Rows::attempt::<DB>(&Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(&attempt_id).fetch_one(&mut **tx).await?)?;
        let mut payload = local_event(json!({
            "activity_execution_id": execution_id,
            "activity_attempt_id": attempt_id,
            "activity_class": DB::string(&execution, "activity_class")?,
            "activity_type": DB::string(&execution, "activity_type")?,
            "sequence": DB::number(&execution, "sequence")?,
            "attempt_number": number,
            "workflow_task_id": task_id,
            "lease_expires_at": optional_iso(lease),
            "activity": Self::local_snapshot(&execution)?,
            "activity_attempt": attempt_snapshot(&attempt),
        }));
        payload["worker_attempt_id"] = json!(worker_attempt_id);
        payload["local_preparation"] = json!({
            "version": 1,
            "descriptor_fingerprint": fingerprint,
            "worker_attempt_id": worker_attempt_id,
            "workflow_task_attempt": task_attempt,
            "schedule_to_close_deadline_at": optional_iso(DB::optional_instant(&execution, "schedule_to_close_deadline_at")?),
        });
        let options = DB::optional_document_row(&execution, "activity_options")?.unwrap_or(Value::Null);
        if options["cancellation_cleanup"].is_object() {
            payload["local_preparation"]["cancellation_cleanup"] = options["cancellation_cleanup"].clone();
        }
        Self::append(tx, run_id, "ActivityStarted", payload, Some(&task_id), None).await?;
        tx.summary_changed(run_id);
        Ok(attempt)
    }

    /// `originalStart`: the `ActivityStarted` that admitted this attempt
    /// under this owner and claim attempt, or None.
    async fn original_start(tx: &mut Transaction<'_, DB>, run_id: &str, execution: &Value, attempt: &Value, owner: &str,
        task_attempt: i64) -> Result<Option<(i64, Value)>>
    {
        if execution["activity_options"]["execution_mode"] != "local" || execution["workflow_run_id"] != json!(run_id)
            || attempt["workflow_run_id"] != json!(run_id) || attempt["activity_execution_id"] != execution["id"]
            || attempt["lease_owner"] != json!(owner) || task_attempt < 1
        {
            return Ok(None);
        }
        let attempt_id = attempt["id"].as_str().unwrap_or_default();
        let mut started = None;
        for row in Self::query("SELECT sequence,payload,workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityStarted' ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_attempt_id"] == json!(attempt_id) {
                started = Some((DB::number(&row, "sequence")?, DB::optional_string(&row, "workflow_task_id")?, payload));
                break;
            }
        }
        let Some((sequence, workflow_task_id, payload)) = started else {
            return Ok(None);
        };
        let preparation = &payload["local_preparation"];
        let matches = json!(workflow_task_id) == attempt["workflow_task_id"]
            && payload["activity_execution_id"] == execution["id"]
            && payload["activity_type"] == execution["activity_type"]
            && payload["sequence"] == execution["sequence"]
            && payload["local_activity"] == true
            && preparation["version"] == 1
            && preparation["descriptor_fingerprint"].is_string()
            && preparation["worker_attempt_id"] == attempt["worker_attempt_id"]
            && preparation["workflow_task_attempt"].as_i64() == Some(task_attempt)
            && payload["task"]["id"] == attempt["workflow_task_id"]
            && payload["task"]["attempt_count"].as_i64() == Some(task_attempt)
            && payload["task"]["lease_owner"] == json!(owner)
            && payload["activity_attempt"]["id"] == attempt["id"]
            && payload["activity_attempt"]["attempt_number"] == attempt["attempt_number"]
            && preparation["schedule_to_close_deadline_at"] == execution["schedule_to_close_deadline_at"];
        Ok(matches.then_some((sequence, payload)))
    }

    /// `duplicate`: the same worker attempt asking again is answered from
    /// its running attempt, or refused.
    #[allow(clippy::too_many_arguments)]
    async fn duplicate_refusal(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row, run: &DB::Row, execution: &Value, attempt: &Value,
        worker_attempt_id: &str, descriptor: &Descriptor, task_attempt: i64, at: DateTime<Utc>) -> Result<Option<&'static str>>
    {
        let run_id = DB::string(run, "id")?;
        let task_id = DB::string(task, "id")?;
        let owner = DB::optional_string(task, "lease_owner")?.unwrap_or_default();
        if execution["activity_options"]["execution_mode"] != "local" || execution["status"] != "running"
            || attempt["workflow_task_id"] != json!(task_id) || attempt["lease_owner"] != json!(owner)
            || attempt["worker_attempt_id"] != json!(worker_attempt_id) || attempt["status"] != "running"
        {
            return Ok(Some("local_activity_preparation_mismatch"));
        }
        let Some((_, started)) = Self::original_start(tx, &run_id, execution, attempt, &owner, task_attempt).await? else {
            return Ok(Some("local_activity_preparation_mismatch"));
        };
        if started["local_preparation"]["descriptor_fingerprint"] != json!(descriptor.fingerprint) {
            return Ok(Some("local_activity_preparation_mismatch"));
        }
        let instant = |value: &Value| value.as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok()).map(|at| at.with_timezone(&Utc));
        if instant(&attempt["lease_expires_at"]).is_none_or(|expires| at >= expires) {
            return Ok(Some("local_activity_preparation_lease_expired"));
        }
        if ["close_deadline_at", "schedule_to_close_deadline_at", "heartbeat_deadline_at"].iter()
            .filter_map(|field| instant(&execution[*field])).any(|deadline| at >= deadline)
        {
            return Ok(Some("local_activity_deadline_expired"));
        }
        Ok(None)
    }

    /// `prepareRetry`: a pending execution whose previous attempt the
    /// backend closed and scheduled again admits the worker's next attempt
    /// once its backoff has passed.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_retry(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row, run: &DB::Row, execution_row: &DB::Row, execution: &Value,
        previous: &Value, worker_attempt_id: &str, descriptor: &Descriptor, at: DateTime<Utc>) -> Result<std::result::Result<Value, Value>>
    {
        let mismatch = || Ok(Err(refused_preparation("local_activity_retry_preparation_mismatch")));
        let run_id = DB::string(run, "id")?;
        let task_id = DB::string(task, "id")?;
        let previous_owner = previous["lease_owner"].as_str().unwrap_or_default().to_owned();
        let Some(original_attempt) = Self::started_task_attempt(tx, &run_id, previous).await? else {
            return mismatch();
        };
        if execution["activity_options"]["execution_mode"] != "local"
            || !matches!(previous["status"].as_str(), Some("failed" | "expired"))
            || previous["closed_at"].is_null()
            || execution["attempt_count"] != previous["attempt_number"]
        {
            return mismatch();
        }
        let Some((started_sequence, started)) = Self::original_start(tx, &run_id, execution, previous, &previous_owner, original_attempt).await? else {
            return mismatch();
        };
        if started["local_preparation"]["descriptor_fingerprint"] != json!(descriptor.fingerprint) {
            return mismatch();
        }
        let mut retry = None;
        for row in Self::query("SELECT sequence,payload,workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityRetryScheduled' ORDER BY sequence")
            .bind(&run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_attempt_id"] == previous["id"] {
                retry = Some((DB::number(&row, "sequence")?, DB::optional_string(&row, "workflow_task_id")?, payload));
                break;
            }
        }
        let Some((retry_sequence, retry_task, retry)) = retry else {
            return mismatch();
        };
        let max = execution["retry_policy"]["max_attempts"].as_i64().unwrap_or(1);
        // Another wake-up of the run (a fired timer, an undelivered
        // cancellation) may hold the run's one claim, and claims are taken
        // oldest first, so the retry's own task would never be claimed. The
        // run's current claim takes over a retry task nobody holds.
        let adopted = match retry["retry_task_id"].as_str().filter(|retry_task| *retry_task != task_id) {
            None => None,
            Some(_) if Self::retry_chain_reaches(tx, &run_id, &task_id, execution, retry_sequence, &retry).await? => None,
            Some(retry_task) => {
                let open = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(retry_task).fetch_optional(&mut **tx).await?
                    .map(|row| -> Result<bool> {
                        Ok(DB::string(&row, "workflow_run_id")? == run_id && DB::string(&row, "task_type")? == "workflow"
                            && match DB::string(&row, "status")?.as_str() {
                                "ready" => true,
                                "leased" => DB::optional_instant(&row, "lease_expires_at")?.is_none_or(|expires| expires <= at),
                                _ => false,
                            })
                    }).transpose()?;
                if open != Some(true) {
                    return mismatch();
                }
                Some(retry_task.to_owned())
            }
        };
        if retry_sequence <= started_sequence || retry["activity_execution_id"] != execution["id"]
            || !retry["retry_task_id"].is_string()
            || retry["retry_of_task_id"] != json!(retry_task)
            || retry["retry_after_attempt_id"] != previous["id"]
            || retry["retry_after_attempt"] != previous["attempt_number"]
            || retry["retry_policy"] != execution["retry_policy"]
            || !retry["retry_available_at"].is_string()
            || execution["attempt_count"].as_i64().unwrap_or_default() >= max
        {
            return mismatch();
        }
        if Self::scalar("SELECT COUNT(*) FROM activity_attempts WHERE activity_execution_id=$1 AND worker_attempt_id=$2")
            .bind(execution["id"].as_str().unwrap_or_default()).bind(worker_attempt_id).fetch_one(&mut **tx).await? > 0
        {
            return Ok(Err(refused_preparation("local_activity_retry_worker_attempt_reused")));
        }
        let instant = |value: &Value| value.as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok()).map(|at| at.with_timezone(&Utc));
        // The total timeout owns the whole retry chain: `expirePortableRetry`
        // records it, and the refusal names that event.
        if instant(&execution["schedule_to_close_deadline_at"]).is_some_and(|deadline| at >= deadline) {
            let previous_id = previous["id"].as_str().unwrap_or_default();
            let (event_id, event_type) = Self::settle_local(tx, run, &task_id, execution_row, previous_id, Some("schedule_to_close"), None, at).await?;
            let mut refusal = refused_preparation("local_activity_deadline_expired");
            refusal["event_id"] = json!(event_id);
            refusal["event_type"] = json!(event_type);
            return Ok(Err(refusal));
        }
        if instant(&retry["retry_available_at"]).is_none_or(|available| at < available) {
            return Ok(Err(refused_preparation("local_activity_retry_not_due")));
        }
        if let Some(retry_task) = adopted {
            Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                .bind(&retry_task).execute(&mut **tx).await?;
        }
        let task_attempt = DB::number(task, "attempt_count")?;
        let attempt = self.start_prepared_attempt(tx, &run_id, task, execution_row, worker_attempt_id, &descriptor.fingerprint, task_attempt, at).await?;
        Ok(Ok(attempt))
    }

    /// `retryTaskMatches`: a sibling's cold recovery releases the claim
    /// that hosted a group, so an earlier member's retry task is completed
    /// before anyone prepares it. Its authority passes only along the
    /// immutable chain of recoveries within the same admitted group, each
    /// scheduled on the task the previous one created, to this claim.
    async fn retry_chain_reaches(tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, execution: &Value,
        retry_sequence: i64, retry: &Value) -> Result<bool>
    {
        let Some(mut cursor) = retry["retry_task_id"].as_str().filter(|cursor| !cursor.is_empty()).map(str::to_owned) else {
            return Ok(false);
        };
        let Some(admission) = Self::group_admission(tx, run_id, execution["id"].as_str().unwrap_or_default()).await? else {
            return Ok(false);
        };
        if retry["local_recovery"]["version"] != 1 {
            return Ok(false);
        }
        let mut after = retry_sequence;
        let mut visited = std::collections::BTreeSet::new();
        for _ in 0..100 {
            if !visited.insert(cursor.clone()) {
                return Ok(false);
            }
            let previous = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&cursor).fetch_optional(&mut **tx).await?;
            let links = Self::query("SELECT sequence,payload,workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityRetryScheduled' AND workflow_task_id=$2 AND sequence>$3 ORDER BY sequence")
                .bind(run_id).bind(&cursor).bind(after).fetch_all(&mut **tx).await?;
            let Some(previous) = previous else {
                return Ok(false);
            };
            if DB::string(&previous, "workflow_run_id")? != run_id || DB::string(&previous, "task_type")? != "workflow"
                || DB::string(&previous, "status")? != "completed" || links.len() != 1
            {
                return Ok(false);
            }
            let link = &links[0];
            let payload = DB::document_row(link, "payload")?;
            let sibling_id = payload["activity_execution_id"].as_str().unwrap_or_default().to_owned();
            if Self::group_admission(tx, run_id, &sibling_id).await?.as_ref() != Some(&admission) {
                return Ok(false);
            }
            let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1")
                .bind(payload["activity_attempt_id"].as_str().unwrap_or_default()).fetch_optional(&mut **tx).await? else {
                return Ok(false);
            };
            let attempt = Rows::attempt::<DB>(&attempt)?;
            let Some(epoch) = Self::started_task_attempt(tx, run_id, &attempt).await? else {
                return Ok(false);
            };
            let sibling = Self::execution_json(tx, &json!(sibling_id)).await?;
            let owner = attempt["lease_owner"].as_str().unwrap_or_default().to_owned();
            let Some((_, started)) = Self::original_start(tx, run_id, &sibling, &attempt, &owner, epoch).await? else {
                return Ok(false);
            };
            let link_task = json!(DB::optional_string(link, "workflow_task_id")?);
            let recovery = &payload["local_recovery"];
            let next = payload["retry_task_id"].as_str().filter(|next| !next.is_empty()).map(str::to_owned);
            // `retryAuthorityMatches` for a contract 1 recovery.
            let authority = attempt["status"] == "expired" && !attempt["closed_at"].is_null()
                && recovery["version"] == 1
                && recovery["descriptor_fingerprint"] == started["local_preparation"]["descriptor_fingerprint"]
                && recovery["original_workflow_task_id"] == attempt["workflow_task_id"]
                && recovery["original_workflow_task_attempt"].as_i64() == Some(epoch)
                && recovery["original_lease_owner"] == attempt["lease_owner"]
                && recovery["callback_stop_state"] == "unknown"
                && recovery["workflow_task_id"] == link_task && payload["task"]["id"] == link_task
                && recovery["workflow_task_attempt"].is_i64()
                && payload["task"]["attempt_count"] == recovery["workflow_task_attempt"]
                && recovery["lease_owner"].is_string() && payload["task"]["lease_owner"] == recovery["lease_owner"];
            if !authority
                || payload["retry_of_task_id"] != json!(cursor)
                || payload["retry_after_attempt_id"] != attempt["id"]
                || payload["retry_after_attempt"] != attempt["attempt_number"]
            {
                return Ok(false);
            }
            let Some(next) = next.filter(|next| !visited.contains(next)) else {
                return Ok(false);
            };
            if next == task_id {
                return Ok(true);
            }
            cursor = next;
            after = DB::number(link, "sequence")?;
        }
        Ok(false)
    }

    /// `groupAdmission`: the admission identity on an admitted member's
    /// `ActivityScheduled`, or None.
    async fn group_admission(tx: &mut Transaction<'_, DB>, run_id: &str, execution_id: &str) -> Result<Option<Value>> {
        let Some(row) = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(execution_id).fetch_optional(&mut **tx).await? else {
            return Ok(None);
        };
        if DB::string(&row, "workflow_run_id")? != run_id
            || DB::optional_document_row(&row, "parallel_group_path")?.as_ref().and_then(Value::as_array).is_none_or(Vec::is_empty)
        {
            return Ok(None);
        }
        for event in Self::query("SELECT payload,workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityScheduled' ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&event, "payload")?;
            if payload["activity_execution_id"] != json!(execution_id) {
                continue;
            }
            let admission = &payload["local_group_admission"];
            let text = |field: &str| admission[field].as_str().is_some_and(|value| !value.is_empty());
            return Ok(match DB::optional_string(&event, "workflow_task_id")? {
                Some(task) if admission["version"] == 1 && text("checkpoint_id") && text("batch_fingerprint")
                    && admission["workflow_task_attempt"].as_i64().is_some_and(|attempt| attempt >= 1) =>
                {
                    Some(json!({"task_id": task, "checkpoint_id": admission["checkpoint_id"],
                        "batch_fingerprint": admission["batch_fingerprint"], "workflow_task_attempt": admission["workflow_task_attempt"]}))
                }
                _ => None,
            });
        }
        Ok(None)
    }

    /// The claim attempt recorded when an attempt was prepared.
    /// Core's `recoverForContract` (contract 1): a new claim settles the
    /// attempt its lost original claim left running, as interrupted or timed
    /// out, and `local_recovery` on that event is the receipt. Recovery fences
    /// publication; it does not prove the callback stopped.
    async fn recover_in(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row, owner: &str, task_attempt: i64, sequence: i64,
        raw: &Value, external: &PreparedCommands) -> Result<Value>
    {
        let refusal = |reason: &str| Ok(refused_recovery(reason));
        let Some(descriptor) = descriptor(raw, external) else {
            return refusal("invalid_local_activity_recovery");
        };
        if task_attempt < 1 || sequence < 1 || owner.is_empty() {
            return refusal("invalid_local_activity_recovery");
        }
        let task_id = DB::string(task, "id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let Some(execution_row) = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND sequence=$2")
            .bind(&run_id).bind(sequence).fetch_optional(&mut **tx).await?
        else {
            return refusal("local_activity_preparation_not_found");
        };
        let execution = Rows::execution::<DB>(&execution_row)?;
        let Some(attempt_id) = execution["current_attempt_id"].as_str().map(str::to_owned) else {
            return refusal("local_activity_preparation_not_found");
        };
        let attempt_row = Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(&attempt_id).fetch_optional(&mut **tx).await?;
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_optional(&mut **tx).await?;
        let (Some(attempt_row), Some(run)) = (attempt_row, run) else {
            return refusal("local_activity_preparation_not_found");
        };
        let attempt = Rows::attempt::<DB>(&attempt_row)?;
        if attempt["activity_execution_id"] != execution["id"] {
            return refusal("local_activity_preparation_not_found");
        }
        if let Some((event_id, event_type, payload, event_task, recorded_at)) =
            Self::recovery_event(tx, &run_id, &task_id, task_attempt, owner, sequence).await?
        {
            let recovery = &payload["local_recovery"];
            if recovery["version"] != 1 || recovery["descriptor_fingerprint"] != json!(descriptor.fingerprint)
                || payload["activity_execution_id"] != execution["id"] || event_task != json!(task_id)
                || payload["task"]["id"] != json!(task_id) || payload["task"]["lease_owner"] != json!(owner)
                || payload["task"]["attempt_count"].as_i64() != Some(task_attempt)
                || recovery["callback_stop_state"] != "unknown"
            {
                return refusal("local_activity_recovery_mismatch");
            }
            return Ok(recovery_receipt(&event_id, &event_type, &event_task, &recorded_at, &payload, true));
        }
        let at = now();
        if DB::string(task, "task_type")? != "workflow" || DB::string(task, "status")? != "leased"
            || DB::optional_string(task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(task, "attempt_count")? != task_attempt
        {
            return refusal("workflow_claim_mismatch");
        }
        if DB::optional_instant(task, "lease_expires_at")?.is_none_or(|expires| at >= expires) {
            return refusal("workflow_claim_expired");
        }
        let original_owner = attempt["lease_owner"].as_str().unwrap_or_default().to_owned();
        let Some(original_attempt) = Self::started_task_attempt(tx, &run_id, &attempt).await? else {
            return refusal("local_activity_preparation_mismatch");
        };
        let started = Self::original_start(tx, &run_id, &execution, &attempt, &original_owner, original_attempt).await?;
        let Some((started_sequence, started)) = started
            .filter(|(_, started)| started["local_preparation"]["descriptor_fingerprint"] == json!(descriptor.fingerprint)
                && execution["attempt_count"] == attempt["attempt_number"])
        else {
            return refusal("local_activity_preparation_mismatch");
        };
        let run_cleanup = if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() {
            Self::run_cleanup(tx, &run, &execution_row, &started, started_sequence).await?
        } else {
            None
        };
        if let Some(snapshot) = &run_cleanup
            && Self::cleanup_ends(&run, snapshot)?.is_some_and(|deadline| at >= deadline)
        {
            return refusal("cancellation_deadline_expired");
        }
        // Accepted cancellation fences the attempt at once, without waiting
        // for its lease to lapse; the new claim stays intact.
        if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() && run_cleanup.is_none() {
            let event = match Self::cancelled_attempt_fence(tx, &run, task, &execution_row, &attempt_id, owner, task_attempt).await? {
                Ok(event) => event,
                Err(reason) => return refusal(reason),
            };
            let mut fenced = refused_recovery("cancellation_requested");
            fenced["fenced"] = json!(true);
            fenced["cancellation_history_event_id"] = json!(event);
            return Ok(fenced);
        }
        if super::run_observation_store::terminal(&DB::string(&run, "status")?) {
            return refusal("run_closed");
        }
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter().flatten().any(|deadline| at >= deadline)
        {
            return refusal("run_deadline_expired");
        }
        if execution["status"] != "running" || attempt["status"] != "running" {
            return refusal("local_activity_previous_attempt_unresolved");
        }
        let Some(original_expiry) = DB::optional_instant(&attempt_row, "lease_expires_at")?.filter(|expires| at >= *expires) else {
            return refusal("local_activity_previous_attempt_live");
        };
        let original_task_id = attempt["workflow_task_id"].as_str().unwrap_or_default().to_owned();
        let Some(original_task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&original_task_id).fetch_optional(&mut **tx).await?
            .filter(|row| DB::string(row, "workflow_run_id").is_ok_and(|run| run == run_id)
                && DB::string(row, "task_type").is_ok_and(|kind| kind == "workflow"))
        else {
            return refusal("original_workflow_claim_not_found");
        };
        let original_status = DB::string(&original_task, "status")?;
        if original_task_id == task_id {
            if task_attempt <= original_attempt {
                return refusal("local_activity_original_claim_not_reclaimed");
            }
        } else if original_status == "leased"
            && DB::optional_instant(&original_task, "lease_expires_at")?.is_some_and(|expires| at < expires)
        {
            return refusal("local_activity_original_claim_live");
        }
        let recovery = json!({
            "version": 1,
            "descriptor_fingerprint": descriptor.fingerprint,
            "workflow_task_id": task_id,
            "workflow_task_attempt": task_attempt,
            "lease_owner": owner,
            "original_workflow_task_id": original_task_id,
            "original_workflow_task_attempt": original_attempt,
            "original_lease_owner": original_owner,
            "original_lease_expires_at": iso(original_expiry),
            "callback_stop_state": "unknown",
        });
        if original_task_id != task_id && matches!(original_status.as_str(), "ready" | "leased") {
            Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                .bind(&original_task_id).execute(&mut **tx).await?;
        }
        // `recoverPortableAttempt`.
        Self::query("UPDATE activity_attempts SET status='expired',lease_expires_at=NULL,closed_at=COALESCE(closed_at,$1) WHERE id=$2")
            .bind(DB::bind_time(at)).bind(&attempt_id).execute(&mut **tx).await?;
        let kind = local_timeout_kind::<DB>(&execution_row, at)?;
        Self::settle_local(tx, &run, &task_id, &execution_row, &attempt_id, kind, Some(("local_recovery", recovery)), at).await?;
        let Some((event_id, event_type, payload, event_task, recorded_at)) =
            Self::recovery_event(tx, &run_id, &task_id, task_attempt, owner, sequence).await?
        else {
            return Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "local_activity_recovery_unrecorded"));
        };
        Ok(recovery_receipt(&event_id, &event_type, &event_task, &recorded_at, &payload, false))
    }

    /// `recordTimeoutOutcome` for a due deadline, else
    /// `recordInterruptedAttempt`, with the recovery's or the reported
    /// outcome's metadata; a retry releases the claim
    /// (`finishPortableRecovery`). A recovered attempt is already closed as
    /// expired; a reported one closes as failed.
    #[allow(clippy::too_many_arguments)]
    async fn settle_local(tx: &mut Transaction<'_, DB>, run: &DB::Row, task_id: &str, execution_row: &DB::Row,
        attempt_id: &str, kind: Option<&'static str>, metadata: Option<(&str, Value)>, at: DateTime<Utc>) -> Result<(String, String)>
    {
        let run_id = DB::string(run, "id")?;
        if metadata.as_ref().is_none_or(|(key, _)| *key != "local_recovery") {
            Self::query("UPDATE activity_attempts SET status='failed',lease_expires_at=NULL,closed_at=COALESCE(closed_at,$1) WHERE id=$2")
                .bind(DB::bind_time(at)).bind(attempt_id).execute(&mut **tx).await?;
        }
        let execution = Rows::execution::<DB>(execution_row)?;
        let execution_id = DB::string(execution_row, "id")?;
        let policy = execution["retry_policy"].clone();
        let max = policy["max_attempts"].as_i64().unwrap_or(1);
        let attempt = Rows::attempt::<DB>(&Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_one(&mut **tx).await?)?;
        let count = attempt["attempt_number"].as_i64().unwrap_or(1).max(1);
        let message = match kind {
            Some(kind) => local_timeout_message::<DB>(execution_row, kind)?,
            None => INTERRUPTED.to_owned(),
        };
        let exception = crate::codec::ValueCodec::new()
            .and_then(|codec| codec.encode(&crate::codec::Value::String(message.clone())))
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "local_activity_codec_unavailable"))?;
        let failure_type = kind.is_none().then_some(INTERRUPTED_TYPE);
        let failure = json!({"type": failure_type, "class": null, "message": message, "code": 0});
        let base = |row: &DB::Row| -> Result<Value> {
            let mut payload = local_event(json!({
                "activity_execution_id": execution_id,
                "activity_attempt_id": attempt_id,
                "activity_class": execution["activity_class"],
                "activity_type": execution["activity_type"],
                "sequence": execution["sequence"],
                "workflow_task_id": task_id,
                "activity": Self::local_snapshot(row)?,
                "activity_attempt": attempt_snapshot(&attempt),
            }));
            payload["worker_attempt_id"] = attempt["worker_attempt_id"].clone();
            if let Some((key, value)) = &metadata {
                payload[*key] = value.clone();
            }
            Ok(payload)
        };
        let retried = count < max && kind != Some("schedule_to_close");
        let (event_type, payload) = if retried {
            let backoff = policy["backoff_seconds"].as_array()
                .and_then(|values| values.get((count - 1) as usize).or_else(|| values.last()))
                .and_then(Value::as_i64).unwrap_or(0);
            let available = chrono::Duration::try_seconds(backoff).and_then(|delay| at.checked_add_signed(delay))
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "invalid_stored_activity_retry_policy"))?;
            let reason = if kind.is_some() { "timeout" } else { "cold_replay" };
            Self::query("UPDATE activity_executions SET status='pending',exception=$1,last_heartbeat_at=NULL,close_deadline_at=NULL,heartbeat_deadline_at=NULL WHERE id=$2")
                .bind(&exception).bind(&execution_id).execute(&mut **tx).await?;
            let retry_payload = json!({
                "workflow_wait_kind": "local_activity",
                "open_wait_id": format!("local-activity:{execution_id}"),
                "resume_source_kind": "local_activity",
                "resume_source_id": execution_id,
                "activity_execution_id": execution_id,
                "activity_type": execution["activity_type"],
                "workflow_sequence": execution["sequence"],
                "execution_mode": "local",
                "retry_after_attempt_id": attempt_id,
                "retry_after_attempt": count,
                "retry_backoff_seconds": backoff,
                "retry_reason": reason,
                "timeout_kind": kind,
            });
            let queue = DB::optional_string(run, "queue")?.unwrap_or_default();
            let retry_task = Self::create_task(tx, &run_id, &queue, "workflow", retry_payload).await?;
            Self::query("UPDATE workflow_tasks SET available_at=$1,ready_origin_at=$2,compatibility=$3 WHERE id=$4")
                .bind(DB::bind_time(available)).bind(DB::bind_time(available)).bind(DB::optional_string(run, "compatibility")?.as_deref())
                .bind(&retry_task).execute(&mut **tx).await?;
            let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
            let mut payload = base(&row)?;
            for (field, value) in [
                ("retry_task_id", json!(retry_task)), ("retry_of_task_id", json!(task_id)),
                ("retry_available_at", json!(super::cancellation_scopes::iso(available))), ("retry_backoff_seconds", json!(backoff)),
                ("retry_after_attempt_id", json!(attempt_id)), ("retry_after_attempt", json!(count)), ("retry_reason", json!(reason)),
                ("max_attempts", json!(max)), ("retry_policy", policy.clone()), ("timeout_kind", json!(kind)),
                ("exception_type", json!(failure_type)), ("exception_class", Value::Null), ("message", json!(message)),
                ("code", json!(0)), ("exception", failure.clone()),
            ] {
                payload[field] = value;
            }
            Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                .bind(task_id).execute(&mut **tx).await?;
            Self::release_held_activities(tx, run).await?;
            ("ActivityRetryScheduled", payload)
        } else {
            let failure_id = id();
            let (category, propagation) = match kind {
                Some(_) => ("timeout", "timeout"),
                None => ("activity", "activity"),
            };
            tx.charge_rows(1)?;
            Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,non_retryable,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'activity_execution',$3,$4,$5,FALSE,FALSE,'',$6,'',0,'',$7,$8)")
                .bind(&failure_id).bind(&run_id).bind(&execution_id).bind(propagation).bind(category)
                .bind(super::report_columns::text(&message).as_ref())
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
            let stored_exception = if kind.is_some() { None } else { Some(exception.as_str()) };
            Self::query("UPDATE activity_executions SET status='failed',exception=COALESCE($1,exception),closed_at=$2,close_deadline_at=NULL,heartbeat_deadline_at=NULL WHERE id=$3")
                .bind(stored_exception).bind(DB::bind_time(at)).bind(&execution_id).execute(&mut **tx).await?;
            let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
            let mut payload = base(&row)?;
            payload["attempt_number"] = json!(count);
            payload["failure_id"] = json!(failure_id);
            payload["failure_category"] = json!(category);
            payload["message"] = json!(message);
            if let Some(kind) = kind {
                payload["exception_type"] = json!(super::failure_commands::ACTIVITY_TIMED_OUT);
                payload["timeout_kind"] = json!(kind);
                for field in ["schedule_deadline_at", "close_deadline_at", "schedule_to_close_deadline_at", "heartbeat_deadline_at"] {
                    payload[field] = json!(DB::optional_instant(&row, field)?.map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, false)));
                }
                ("ActivityTimedOut", payload)
            } else {
                payload["non_retryable"] = json!(false);
                payload["exception_type"] = json!(failure_type);
                payload["code"] = json!(0);
                payload["exception"] = failure.clone();
                ("ActivityFailed", payload)
            }
        };
        Self::append(tx, &run_id, event_type, payload, Some(task_id), None).await?;
        tx.summary_changed(&run_id);
        let event = Self::query("SELECT id,event_type FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1")
            .bind(&run_id).fetch_one(&mut **tx).await?;
        Ok((DB::string(&event, "id")?, DB::string(&event, "event_type")?))
    }

    /// `findRecoveryEvent`: the event that recorded this claim's recovery of
    /// the sequence.
    async fn recovery_event(tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, task_attempt: i64, owner: &str, sequence: i64)
        -> Result<Option<(String, String, Value, Value, Value)>>
    {
        for row in Self::query("SELECT id,event_type,payload,workflow_task_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityRetryScheduled','ActivityFailed','ActivityTimedOut') ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            let recovery = &payload["local_recovery"];
            if payload["sequence"].as_i64() == Some(sequence) && recovery["workflow_task_id"] == json!(task_id)
                && recovery["workflow_task_attempt"].as_i64() == Some(task_attempt) && recovery["lease_owner"] == json!(owner)
            {
                return Ok(Some((DB::string(&row, "id")?, DB::string(&row, "event_type")?, payload,
                    json!(DB::optional_string(&row, "workflow_task_id")?), optional_iso(DB::optional_instant(&row, "recorded_at")?))));
            }
        }
        Ok(None)
    }

    async fn started_task_attempt(tx: &mut Transaction<'_, DB>, run_id: &str, attempt: &Value) -> Result<Option<i64>> {
        for row in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityStarted' ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_attempt_id"] == attempt["id"] {
                return Ok(payload["local_preparation"]["workflow_task_attempt"].as_i64());
            }
        }
        Ok(None)
    }
}

const OPERATION_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("renew_lease", &[Rule::Nullable, Rule::Boolean]),
    ("report", &[Rule::Nullable, Rule::Object]),
    ("request_id", &[Rule::Nullable, Rule::String, Rule::Max(255)]),
    ("progress", &[Rule::Nullable, Rule::Object]),
];

const ACKNOWLEDGE_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("renew_lease", &[Rule::Nullable, Rule::Boolean]),
    ("report", &[Rule::Nullable, Rule::Object]),
    ("request_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("progress", &[Rule::Nullable, Rule::Object]),
];

const OUTCOME_RULES: &validation::Rules = &[
    ("lease_owner", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("workflow_task_attempt", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("renew_lease", &[Rule::Nullable, Rule::Boolean]),
    ("report", &[Rule::Required, Rule::Object]),
    ("request_id", &[Rule::Nullable, Rule::String, Rule::Max(255)]),
    ("progress", &[Rule::Nullable, Rule::Object]),
];

/// `HeartbeatProgress::normalizeForWrite`: the progress fields a heartbeat
/// may record, or None when one is invalid.
fn progress(raw: &Value) -> Option<Value> {
    let Some(fields) = raw.as_object() else {
        return raw.is_null().then(|| json!({})).or_else(|| raw.as_array().filter(|items| items.is_empty()).map(|_| json!({})));
    };
    let mut progress = json!({});
    for (field, value) in fields {
        if value.is_null() {
            continue;
        }
        let valid = match field.as_str() {
            "message" | "unit" => value.is_string(),
            "current" | "total" => value.as_f64().is_some_and(f64::is_finite),
            "details" => (value.is_object() || value.is_array()) && value["codec"] != "avro-json"
                && super::validation::payload_levels(field, value).is_ok(),
            _ => false,
        };
        if !valid {
            return None;
        }
        progress[field] = value.clone();
    }
    Some(progress)
}

/// Core's supervisor answer (`PortableLocalActivityControl::response`).
fn control_response(reason: Option<&str>, context: Option<(&DB_ROWS, i64)>, renewed: bool) -> Value {
    let field = |pick: fn(&DB_ROWS) -> &Value| context.map_or(Value::Null, |(rows, _)| pick(rows).clone());
    json!({
        "active": reason.is_none(),
        "renewed": renewed,
        "stop_required": reason.is_some(),
        "reason": reason,
        "activity_execution_id": field(|rows| &rows.execution["id"]),
        "activity_attempt_id": field(|rows| &rows.attempt["id"]),
        "workflow_task_id": field(|rows| &rows.attempt["workflow_task_id"]),
        "workflow_task_attempt": context.map(|(_, attempt)| attempt),
        "lease_owner": field(|rows| &rows.attempt["lease_owner"]),
        "lease_expires_at": field(|rows| &rows.attempt["lease_expires_at"]),
        "workflow_lease_expires_at": field(|rows| &rows.task_lease),
        "start_to_close_deadline_at": field(|rows| &rows.execution["close_deadline_at"]),
        "schedule_to_close_deadline_at": field(|rows| &rows.execution["schedule_to_close_deadline_at"]),
        "heartbeat_deadline_at": field(|rows| &rows.execution["heartbeat_deadline_at"]),
        "cancellation_cleanup": field(|rows| &rows.execution["activity_options"]["cancellation_cleanup"]),
        "heartbeat_recorded": false,
        "heartbeat_history_event_id": null,
        "run_status": field(|rows| &rows.run_status),
        "task_status": field(|rows| &rows.task_status),
        "server_time": iso(now()),
    })
}

/// The rows a supervisor answer names, read back as JSON.
#[allow(non_camel_case_types)]
struct DB_ROWS {
    execution: Value,
    attempt: Value,
    task_lease: Value,
    run_status: Value,
    task_status: Value,
}

/// Core's refused outcome (`recordPortableOutcomeForContract`).
fn refused_outcome(reason: &str, attempt_id: &str) -> Value {
    json!({"recorded": false, "duplicate": false, "reason": reason, "activity_attempt_id": attempt_id,
        "claim_released": false, "created_task_ids": []})
}

/// `LocalActivityExecutor::portableReceipt`.
fn outcome_receipt(event_id: &str, event_type: &str, run_id: &str, task_id: &Value, recorded_at: &Value, payload: &Value, duplicate: bool) -> Value {
    let retry_task = payload["retry_task_id"].as_str();
    let mut receipt = json!({
        "recorded": true,
        "duplicate": duplicate,
        "reason": null,
        "event_id": event_id,
        "event_type": event_type,
        "workflow_run_id": run_id,
        "workflow_task_id": task_id,
        "workflow_task_attempt": payload["local_outcome"]["workflow_task_attempt"],
        "activity_execution_id": payload["activity_execution_id"],
        "activity_attempt_id": payload["activity_attempt_id"],
        "worker_attempt_id": payload["worker_attempt_id"],
        "recorded_at": recorded_at,
        "claim_released": event_type == "ActivityRetryScheduled",
        "created_task_ids": retry_task.map_or(json!([]), |task| json!([task])),
    });
    if let Some(disposition) = payload.get("retry_disposition") {
        receipt["retry_disposition"] = disposition.clone();
    }
    receipt
}

store_methods! {
    /// POST …/local-activities/{attempt}/control, heartbeat and outcome
    /// (`PreparedLocalActivityController::attemptOperation`, contract 1).
    pub(crate) async fn apply_local_activity_operation(&self, task_id: &str, attempt_id: &str, operation: Operation, body: Value,
        external: PreparedCommands) -> Result<(StatusCode, Value)>
    {
        let body = validation::request_fields(body.clone());
        let rules = match operation {
            Operation::Outcome => OUTCOME_RULES,
            Operation::Acknowledge => ACKNOWLEDGE_RULES,
            _ => OPERATION_RULES,
        };
        if let Some(invalid) = validation(&body, rules) {
            return Ok(invalid);
        }
        if operation == Operation::Outcome && body["report"].get("next_retry_delay_seconds").is_some() {
            return Ok(refused(&body, &["installed_runtime_prepared_local_retry"], Capability::Retry));
        }
        let owner = body["lease_owner"].as_str().unwrap_or_default().to_owned();
        let task_attempt = body["workflow_task_attempt"].as_i64().unwrap_or_default();
        // A failure's exception is the run codec's string of its message,
        // as a recorded local failure stores it.
        let report = (operation == Operation::Outcome).then(|| report(&body["report"], &external)).flatten();
        let exception = match &report {
            Some(report) if report["outcome"] == "failed" => Some(
                crate::codec::ValueCodec::new()
                    .and_then(|codec| codec.encode(&crate::codec::Value::String(report["message"].as_str().unwrap_or_default().to_owned())))
                    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "local_activity_codec_unavailable"))?,
            ),
            _ => None,
        };
        let mut tx = self.begin().await?;
        let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?;
        let attempt = Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_task_id=$2")
            .bind(attempt_id).bind(task_id).fetch_optional(&mut *tx).await?;
        let (Some(task), Some(attempt)) = (task, attempt) else {
            tx.rollback().await?;
            return Ok(not_found("activity_attempt_not_found"));
        };
        let attempt = Rows::attempt::<DB>(&attempt)?;
        if attempt["workflow_run_id"] != json!(DB::string(&task, "workflow_run_id")?) {
            tx.rollback().await?;
            return Ok(not_found("activity_attempt_not_found"));
        }
        if Self::original_claim(&task, &attempt, &owner, task_attempt)?.is_none() {
            tx.rollback().await?;
            return Ok(refused(&body, &["original_prepared_local_claim"], Capability::Prepared));
        }
        Self::verify_lease_credential(&mut tx, self.namespace.as_ref(), &owner, &body).await?;
        let lost = self.lease_owner_refusal(&mut tx, &self.namespace, &owner).await?;
        let current = lost.is_none();
        let answer = match operation {
            // A dead, drained or replaced registration may still report the
            // stop its surviving supervisor joined.
            Operation::Acknowledge => {
                Self::acknowledge_local_cancellation(&mut tx, attempt_id, &owner, body["request_id"].as_str().unwrap_or_default(), task_attempt).await?
            }
            Operation::Outcome => {
                let received = Self::outcome_receipt_exists(&mut tx, &attempt).await?;
                if !current && !received {
                    json!({"recorded": false, "reason": lost})
                } else {
                    let answer = self.record_outcome(&mut tx, attempt_id, &owner, task_attempt, report.as_ref(), exception.as_deref()).await?;
                    if answer["event_type"] == "ActivityCompleted" && answer["duplicate"] == false {
                        self.claim_payload(&mut tx, &external, &body["report"]["result"]).await?;
                    }
                    answer
                }
            }
            Operation::Heartbeat | Operation::Control => {
                let heartbeat = (operation == Operation::Heartbeat && current).then(|| progress(&body["progress"]));
                let renew = operation == Operation::Control && current && body["renew_lease"] == true;
                let mut answer = self.observe(&mut tx, attempt_id, &owner, task_attempt, renew, heartbeat).await?;
                if !current && answer["active"] == true {
                    for (field, value) in [("active", json!(false)), ("renewed", json!(false)), ("heartbeat_recorded", json!(false)),
                        ("stop_required", json!(true)), ("reason", json!(lost))]
                    {
                        answer[field] = value;
                    }
                }
                answer
            }
        };
        let wrote = answer["recorded"] == true && answer["duplicate"] == false
            || answer["renewed"] == true || answer["heartbeat_recorded"] == true || answer["fenced"] == true
            || answer["acknowledged"] == true && answer["duplicate"] == false;
        if wrote {
            tx.commit().await?;
            self.wake.notify_waiters();
        } else {
            tx.rollback().await?;
        }
        Ok(reply(answer))
    }

    async fn outcome_receipt_exists(tx: &mut Transaction<'_, DB>, attempt: &Value) -> Result<bool> {
        Ok(Self::outcome_event(tx, attempt["workflow_run_id"].as_str().unwrap_or_default(), attempt["id"].as_str().unwrap_or_default())
            .await?.is_some())
    }

    /// The first terminal or retry event that recorded this attempt's
    /// reported outcome.
    async fn outcome_event(tx: &mut Transaction<'_, DB>, run_id: &str, attempt_id: &str) -> Result<Option<(String, String, i64, Value, Value, Value)>> {
        for row in Self::query("SELECT id,event_type,sequence,payload,workflow_task_id,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ActivityCompleted','ActivityFailed','ActivityTimedOut','ActivityRetryScheduled') ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["activity_attempt_id"] == json!(attempt_id) && payload.get("local_outcome").is_some() {
                return Ok(Some((DB::string(&row, "id")?, DB::string(&row, "event_type")?, DB::number(&row, "sequence")?, payload,
                    json!(DB::optional_string(&row, "workflow_task_id")?), optional_iso(DB::optional_instant(&row, "recorded_at")?))));
            }
        }
        Ok(None)
    }

    /// The attempt, its execution, run and hosting task, or Core's refusal.
    async fn attempt_context(tx: &mut Transaction<'_, DB>, attempt_id: &str) -> Result<std::result::Result<(DB::Row, DB::Row, DB::Row, DB::Row), &'static str>> {
        let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_optional(&mut **tx).await? else {
            return Ok(Err("activity_attempt_not_found"));
        };
        let Some(execution) = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(DB::string(&attempt, "activity_execution_id")?).fetch_optional(&mut **tx).await?
        else {
            return Ok(Err("activity_attempt_not_found"));
        };
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(DB::string(&execution, "workflow_run_id")?).fetch_optional(&mut **tx).await?;
        let task = match DB::optional_string(&attempt, "workflow_task_id")? {
            Some(task_id) => Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_optional(&mut **tx).await?,
            None => None,
        };
        match (run, task) {
            (Some(run), Some(task)) if DB::string(&task, "workflow_run_id")? == DB::string(&run, "id")? => Ok(Ok((attempt, execution, run, task))),
            _ => Ok(Err("workflow_claim_not_found")),
        }
    }

    /// `PortableLocalActivityControl::lockedObservation` (contract 1): whether
    /// the attempt may continue, renewing the hosting lease or recording an
    /// application heartbeat when asked.
    async fn observe(&self, tx: &mut Transaction<'_, DB>, attempt_id: &str, owner: &str, task_attempt: i64, renew: bool,
        heartbeat: Option<Option<Value>>) -> Result<Value>
    {
        if let Some(None) = heartbeat {
            return Ok(control_response(Some("invalid_local_activity_heartbeat"), None, false));
        }
        let (attempt_row, execution_row, run, task) = match Self::attempt_context(tx, attempt_id).await? {
            Ok(rows) => rows,
            Err(reason) => return Ok(control_response(Some(reason), None, false)),
        };
        let run_id = DB::string(&run, "id")?;
        let mut rows = DB_ROWS {
            execution: Rows::execution::<DB>(&execution_row)?,
            attempt: Rows::attempt::<DB>(&attempt_row)?,
            task_lease: optional_iso(DB::optional_instant(&task, "lease_expires_at")?),
            run_status: json!(DB::string(&run, "status")?),
            task_status: json!(DB::string(&task, "status")?),
        };
        let Some((started_sequence, started)) = Self::original_start(tx, &run_id, &rows.execution, &rows.attempt, owner, task_attempt).await? else {
            return Ok(control_response(Some("local_activity_preparation_mismatch"), None, false));
        };
        let reply = |reason: &str, rows: &DB_ROWS| control_response(Some(reason), Some((rows, task_attempt)), false);
        if rows.execution["current_attempt_id"] != json!(attempt_id) || rows.execution["attempt_count"] != rows.attempt["attempt_number"] {
            return Ok(reply("stale_activity_attempt", &rows));
        }
        let at = now();
        let arrived = super::worker_silence::arrived();
        // An accepted scope fence stands, whatever request or claim came
        // later. Reading it renews nothing.
        if rows.execution["status"] == "cancelled" && rows.attempt["status"] == "cancelled" {
            let fence = Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCancelled' ORDER BY sequence")
                .bind(&run_id).fetch_all(&mut **tx).await?.into_iter()
                .map(|row| -> Result<(String, Value)> { Ok((DB::string(&row, "id")?, DB::document_row(&row, "payload")?)) })
                .collect::<Result<Vec<_>>>()?.into_iter()
                .find(|(_, payload)| payload["activity_attempt_id"] == json!(attempt_id));
            if let Some((event_id, payload)) = fence.filter(|(_, payload)| payload.get("cancellation_scope").is_some()) {
                let metadata = payload["cancellation_scope"].clone();
                let expired = metadata["authority_deadline_at"].as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                    .is_none_or(|deadline| arrived >= deadline.with_timezone(&Utc));
                let mut fenced = reply(if expired { "cancellation_scope_deadline_expired" } else { "cancellation_scope_requested" }, &rows);
                fenced["cancellation_scope"] = metadata;
                fenced["fenced"] = json!(true);
                fenced["cancellation_history_event_id"] = json!(event_id);
                return Ok(fenced);
            }
        }
        // Cleanup admitted under the run's request runs until its deadline;
        // anything else fences at once.
        let cancelling = DB::optional_string(&run, "cancellation_request_command_id")?.is_some();
        let run_cleanup = if cancelling {
            Self::run_cleanup(tx, &run, &execution_row, &started, started_sequence).await?
        } else {
            None
        };
        // A member of a requested scope is fenced by its scope's request.
        let options = &rows.execution["activity_options"];
        let scope_id = options["cancellation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT).to_owned();
        if scope_id != super::cancellation_scopes::ROOT && options.get("cancellation_cleanup").is_none() {
            let task_id = DB::string(&task, "id")?;
            let held = DB::string(&task, "task_type")? == "workflow" && DB::string(&task, "status")? == "leased"
                && DB::optional_string(&task, "lease_owner")?.as_deref() == Some(owner) && DB::number(&task, "attempt_count")? == task_attempt;
            let live = DB::optional_instant(&task, "lease_expires_at")?.is_some_and(|expires| arrived < expires)
                && DB::optional_instant(&attempt_row, "lease_expires_at")?.is_some_and(|expires| arrived < expires);
            let sequence = DB::number(&execution_row, "sequence")?;
            let execution_id = DB::string(&execution_row, "id")?;
            if Self::scope_recorded_before(tx, &run_id, &scope_id, sequence).await? {
                let requested = Self::scope_requested(tx, &run_id, &scope_id).await?;
                if requested {
                    if !held {
                        return Ok(reply("workflow_claim_mismatch", &rows));
                    }
                    if !live {
                        return Ok(reply("workflow_claim_expired", &rows));
                    }
                    return match Self::stop_scoped_local(tx, &task_id, &run_id, owner, task_attempt, &execution_id, &scope_id).await? {
                        Some(Ok(())) => Box::pin(self.observe(tx, attempt_id, owner, task_attempt, renew, heartbeat)).await,
                        Some(Err(reason)) => Ok(reply(reason, &rows)),
                        None => Ok(reply("cancellation_scope_request_history_invalid", &rows)),
                    };
                }
            }
        }
        if cancelling && (run_cleanup.is_none()
            || DB::optional_instant(&run, "cancellation_deadline_at")?.is_none_or(|deadline| arrived >= deadline))
        {
            let requested = Self::query("SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='CooperativeCancellationRequested' ORDER BY sequence LIMIT 1")
                .bind(&run_id).bind(DB::optional_string(&run, "cancellation_request_command_id")?.as_deref())
                .fetch_optional(&mut **tx).await?;
            let Some(requested) = requested else {
                return Ok(reply("cancellation_context_not_recorded", &rows));
            };
            if run_cleanup.is_none() && started_sequence >= DB::number(&requested, "sequence")? {
                return Ok(reply("local_activity_preparation_mismatch", &rows));
            }
            let (context, event) = match Self::cancellation_fence(tx, &run, &execution_row, attempt_id).await? {
                Ok(fence) => fence,
                Err(reason) => return Ok(reply(reason, &rows)),
            };
            if context["request_id"] != json!(DB::optional_string(&run, "cancellation_request_command_id")?) {
                return Ok(reply("cancellation_context_not_recorded", &rows));
            }
            let deadline = context["cleanup_deadline_at"].as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok());
            let expired = deadline.is_some_and(|deadline| arrived >= deadline.with_timezone(&Utc));
            let mut fenced = reply(if expired { "cancellation_deadline_expired" } else { "cancellation_requested" }, &rows);
            fenced["cancellation_request"] = context;
            fenced["fenced"] = json!(event.is_some());
            fenced["cancellation_history_event_id"] = json!(event);
            return Ok(fenced);
        }
        if super::run_observation_store::terminal(&DB::string(&run, "status")?) {
            return Ok(reply("run_closed", &rows));
        }
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter().flatten().any(|deadline| arrived >= deadline)
        {
            return Ok(reply("run_deadline_expired", &rows));
        }
        if rows.attempt["status"] != "running" || rows.execution["status"] != "running" {
            return Ok(reply("stale_activity_attempt", &rows));
        }
        if DB::string(&task, "task_type")? != "workflow" || DB::string(&task, "status")? != "leased"
            || DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(&task, "attempt_count")? != task_attempt
        {
            return Ok(reply("workflow_claim_mismatch", &rows));
        }
        if DB::optional_instant(&task, "lease_expires_at")?.is_none_or(|expires| arrived >= expires) {
            return Ok(reply("workflow_claim_expired", &rows));
        }
        if DB::optional_instant(&attempt_row, "lease_expires_at")?.is_none_or(|expires| arrived >= expires) {
            return Ok(reply("local_activity_lease_expired", &rows));
        }
        if [DB::optional_instant(&execution_row, "close_deadline_at")?, DB::optional_instant(&execution_row, "schedule_to_close_deadline_at")?,
            DB::optional_instant(&execution_row, "heartbeat_deadline_at")?].into_iter().flatten().any(|deadline| arrived >= deadline)
        {
            return Ok(reply("local_activity_deadline_expired", &rows));
        }
        let task_id = DB::string(&task, "id")?;
        if renew {
            // `renewWorkflowTask`: both leases move together; no application
            // heartbeat or execution deadline does.
            let mut expiry = at + chrono::Duration::seconds(self.workflow_task_lease_seconds);
            if let Some(snapshot) = &run_cleanup
                && let Some(deadline) = Self::cleanup_ends(&run, snapshot)?
            {
                expiry = super::cleanup_lease::expiry(at, deadline, self.workflow_task_lease_seconds);
            }
            Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(expiry)).bind(&task_id).execute(&mut **tx).await?;
            Self::query("UPDATE activity_attempts SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(expiry)).bind(attempt_id).execute(&mut **tx).await?;
            tx.summary_changed(&run_id);
            rows.attempt["lease_expires_at"] = json!(iso(expiry));
            rows.task_lease = json!(iso(expiry));
        }
        let mut heartbeat_event = Value::Null;
        if let Some(Some(progress)) = heartbeat {
            let policy = rows.execution["retry_policy"].clone();
            let deadline = bound_by_cleanup(super::activity_deadlines::deadline(&policy, "heartbeat_timeout", at)?,
                cleanup_deadline(&rows.execution["activity_options"], at));
            Self::query("UPDATE activity_executions SET last_heartbeat_at=$1,heartbeat_deadline_at=$2 WHERE id=$3")
                .bind(DB::bind_time(at)).bind(DB::optional_time(deadline)).bind(rows.execution["id"].as_str().unwrap_or_default())
                .execute(&mut **tx).await?;
            Self::query("UPDATE activity_attempts SET last_heartbeat_at=$1 WHERE id=$2")
                .bind(DB::bind_time(at)).bind(attempt_id).execute(&mut **tx).await?;
            let execution = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(rows.execution["id"].as_str().unwrap_or_default()).fetch_one(&mut **tx).await?;
            rows.execution = Rows::execution::<DB>(&execution)?;
            let mut snapshot = attempt_snapshot(&rows.attempt);
            snapshot["last_heartbeat_at"] = json!(iso(at));
            let mut payload = local_event(json!({
                "activity_execution_id": rows.execution["id"],
                "activity_attempt_id": attempt_id,
                "activity_class": rows.execution["activity_class"],
                "activity_type": rows.execution["activity_type"],
                "sequence": rows.execution["sequence"],
                "attempt_number": rows.attempt["attempt_number"],
                "heartbeat_at": iso(at),
                "activity": Self::local_snapshot(&execution)?,
                "activity_attempt": snapshot,
            }));
            if progress.as_object().is_some_and(|fields| !fields.is_empty()) {
                payload["progress"] = progress;
            }
            Self::append(tx, &run_id, "ActivityHeartbeatRecorded", payload, Some(&task_id), None).await?;
            heartbeat_event = Self::scalar_text(tx, &run_id).await?;
            Self::query("UPDATE workflow_runs SET last_progress_at=$1 WHERE id=$2").bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
            tx.summary_changed(&run_id);
        }
        let mut answer = control_response(None, Some((&rows, task_attempt)), renew);
        answer["heartbeat_recorded"] = json!(!heartbeat_event.is_null());
        answer["heartbeat_history_event_id"] = heartbeat_event;
        Ok(answer)
    }

    /// The id of the run's latest history event.
    async fn scalar_text(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Value> {
        let row = Self::query("SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1")
            .bind(run_id).fetch_one(&mut **tx).await?;
        Ok(json!(DB::string(&row, "id")?))
    }

    /// `recordPortableOutcomeForContract` (contract 1).
    #[allow(clippy::too_many_arguments)]
    async fn record_outcome(&self, tx: &mut Transaction<'_, DB>, attempt_id: &str, owner: &str, task_attempt: i64,
        report: Option<&Value>, exception: Option<&str>) -> Result<Value>
    {
        let refusal = |reason: &str| Ok(refused_outcome(reason, attempt_id));
        let Some(report) = report else {
            return refusal("invalid_local_activity_outcome");
        };
        let fingerprint = sha256(report);
        let (attempt_row, execution_row, run, task) = match Self::attempt_context(tx, attempt_id).await? {
            Ok(rows) => rows,
            Err(reason) => return refusal(reason),
        };
        let run_id = DB::string(&run, "id")?;
        let task_id = DB::string(&task, "id")?;
        let execution = Rows::execution::<DB>(&execution_row)?;
        let attempt = Rows::attempt::<DB>(&attempt_row)?;
        let Some((started_sequence, started)) = Self::original_start(tx, &run_id, &execution, &attempt, owner, task_attempt).await? else {
            return refusal("local_activity_preparation_mismatch");
        };
        if let Some((event_id, event_type, sequence, payload, event_task, recorded_at)) = Self::outcome_event(tx, &run_id, attempt_id).await? {
            let outcome = &payload["local_outcome"];
            if sequence <= started_sequence || event_task != json!(task_id)
                || payload["activity_execution_id"] != execution["id"]
                || outcome["version"] != 1
                || outcome["report_fingerprint"] != json!(fingerprint)
                || outcome["workflow_task_attempt"].as_i64() != Some(task_attempt)
                || payload["task"]["lease_owner"] != json!(owner)
                || payload["task"]["attempt_count"].as_i64() != Some(task_attempt)
            {
                return refusal("local_activity_outcome_mismatch");
            }
            return Ok(outcome_receipt(&event_id, &event_type, &run_id, &event_task, &recorded_at, &payload, true));
        }
        if execution["current_attempt_id"] != json!(attempt_id) || execution["attempt_count"] != attempt["attempt_number"] {
            return refusal("stale_activity_attempt");
        }
        let at = super::worker_silence::arrived();
        // The original owner may fence its own running attempt after a
        // takeover; that grants no result authority. Run cleanup reports
        // until its deadline.
        let run_cleanup = if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() {
            Self::run_cleanup(tx, &run, &execution_row, &started, started_sequence).await?
        } else {
            None
        };
        if DB::optional_string(&run, "cancellation_request_command_id")?.is_some()
            && (run_cleanup.is_none() || DB::optional_instant(&run, "cancellation_deadline_at")?.is_none_or(|deadline| at >= deadline))
        {
            let event = match Self::cancelled_attempt_fence(tx, &run, &task, &execution_row, attempt_id, owner, task_attempt).await? {
                Ok(event) => event,
                Err(reason) => return refusal(reason),
            };
            let mut fenced = refused_outcome(if run_cleanup.is_some() { "cancellation_deadline_expired" } else { "cancellation_requested" }, attempt_id);
            fenced["fenced"] = json!(true);
            fenced["cancellation_history_event_id"] = json!(event);
            return Ok(fenced);
        }
        if attempt["status"] != "running" || execution["status"] != "running" {
            return refusal("stale_activity_attempt");
        }
        if DB::string(&task, "task_type")? != "workflow" || DB::string(&task, "status")? != "leased"
            || DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(&task, "attempt_count")? != task_attempt
        {
            return refusal("workflow_claim_mismatch");
        }
        if DB::optional_instant(&task, "lease_expires_at")?.is_none_or(|expires| at >= expires)
            || DB::optional_instant(&attempt_row, "lease_expires_at")?.is_none_or(|expires| at >= expires)
        {
            return refusal("workflow_claim_expired");
        }
        if super::run_observation_store::terminal(&DB::string(&run, "status")?) {
            return refusal("run_closed");
        }
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter().flatten().any(|deadline| at >= deadline)
        {
            return refusal("run_deadline_expired");
        }
        let local_outcome = json!({"version": 1, "report_fingerprint": fingerprint, "workflow_task_attempt": task_attempt,
            "submitted_outcome": report["outcome"]});
        // A due deadline outranks the report: the backend records its own
        // timeout outcome.
        if let Some(kind) = local_timeout_kind::<DB>(&execution_row, at)? {
            Self::settle_local(tx, &run, &task_id, &execution_row, attempt_id, Some(kind), Some(("local_outcome", local_outcome)), at).await?;
            return self.recorded_outcome(tx, &run_id, attempt_id).await;
        }
        if report["outcome"] == "timed_out" {
            return refusal("local_activity_timeout_not_due");
        }
        let execution_id = execution["id"].as_str().unwrap_or_default().to_owned();
        let base = |row: &DB::Row, attempt: &Value| -> Result<Value> {
            let mut payload = local_event(json!({
                "activity_execution_id": execution_id,
                "activity_attempt_id": attempt_id,
                "activity_class": execution["activity_class"],
                "activity_type": execution["activity_type"],
                "sequence": execution["sequence"],
                "attempt_number": attempt["attempt_number"],
                "workflow_task_id": task_id,
                "activity": Self::local_snapshot(row)?,
                "activity_attempt": attempt_snapshot(attempt),
            }));
            payload["worker_attempt_id"] = attempt["worker_attempt_id"].clone();
            payload["local_outcome"] = local_outcome.clone();
            Ok(payload)
        };
        let close_attempt = |status: &'static str| {
            Self::query("UPDATE activity_attempts SET status=$1,lease_expires_at=NULL,closed_at=$2 WHERE id=$3")
                .bind(status).bind(DB::bind_time(at)).bind(attempt_id)
        };
        let (event_type, payload) = if report["outcome"] == "completed" {
            let result = report["result"].as_str().unwrap_or_default();
            Self::query("UPDATE activity_executions SET status='completed',result=$1,payload_codec='avro',exception=NULL,closed_at=$2,close_deadline_at=NULL,heartbeat_deadline_at=NULL WHERE id=$3")
                .bind(result).bind(DB::bind_time(at)).bind(&execution_id).execute(&mut **tx).await?;
            close_attempt("completed").execute(&mut **tx).await?;
            let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
            let closed = Rows::attempt::<DB>(&Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_one(&mut **tx).await?)?;
            let mut payload = base(&row, &closed)?;
            payload["result"] = super::wire(result);
            payload["payload_codec"] = json!("avro");
            ("ActivityCompleted", payload)
        } else {
            let policy = execution["retry_policy"].clone();
            let max = policy["max_attempts"].as_i64().unwrap_or(1);
            let count = attempt["attempt_number"].as_i64().unwrap_or(1).max(1);
            let exception_type = report["exception_type"].clone();
            let non_retryable = report["non_retryable"] == true
                || policy["non_retryable_error_types"].as_array().is_some_and(|types| types.contains(&exception_type));
            let message = report["message"].clone();
            let failure = json!({"type": exception_type, "class": null, "message": message, "code": 0});
            close_attempt("failed").execute(&mut **tx).await?;
            if !non_retryable && count < max {
                let backoff = policy["backoff_seconds"].as_array()
                    .and_then(|values| values.get((count - 1) as usize).or_else(|| values.last()))
                    .and_then(Value::as_i64).unwrap_or(0);
                let available = chrono::Duration::try_seconds(backoff).and_then(|delay| at.checked_add_signed(delay))
                    .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_activity_retry_policy"))?;
                Self::query("UPDATE activity_executions SET status='pending',exception=$1,last_heartbeat_at=NULL,close_deadline_at=NULL,heartbeat_deadline_at=NULL WHERE id=$2")
                    .bind(exception).bind(&execution_id).execute(&mut **tx).await?;
                let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
                let retry_payload = json!({
                    "workflow_wait_kind": "local_activity",
                    "open_wait_id": format!("local-activity:{execution_id}"),
                    "resume_source_kind": "local_activity",
                    "resume_source_id": execution_id,
                    "activity_execution_id": execution_id,
                    "activity_type": execution["activity_type"],
                    "workflow_sequence": execution["sequence"],
                    "execution_mode": "local",
                    "retry_after_attempt_id": attempt_id,
                    "retry_after_attempt": count,
                    "retry_backoff_seconds": backoff,
                    "retry_reason": "failure",
                    "timeout_kind": null,
                });
                let queue = DB::optional_string(&run, "queue")?.unwrap_or_default();
                let retry_task = Self::create_task(tx, &run_id, &queue, "workflow", retry_payload).await?;
                Self::query("UPDATE workflow_tasks SET available_at=$1,ready_origin_at=$2,compatibility=$3 WHERE id=$4")
                    .bind(DB::bind_time(available)).bind(DB::bind_time(available)).bind(DB::optional_string(&run, "compatibility")?.as_deref())
                    .bind(&retry_task).execute(&mut **tx).await?;
                let closed = Rows::attempt::<DB>(&Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_one(&mut **tx).await?)?;
                let mut payload = base(&row, &closed)?;
                for (field, value) in [
                    ("retry_task_id", json!(retry_task)), ("retry_of_task_id", json!(task_id)),
                    ("retry_available_at", json!(super::cancellation_scopes::iso(available))), ("retry_backoff_seconds", json!(backoff)),
                    ("retry_after_attempt_id", json!(attempt_id)), ("retry_after_attempt", json!(count)), ("retry_reason", json!("failure")),
                    ("max_attempts", json!(max)), ("retry_policy", policy.clone()), ("timeout_kind", Value::Null),
                    ("exception_type", exception_type.clone()), ("exception_class", Value::Null), ("message", message.clone()),
                    ("code", json!(0)), ("exception", failure.clone()),
                ] {
                    payload[field] = value;
                }
                // The retry releases the hosting claim.
                Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
                    .bind(&task_id).execute(&mut **tx).await?;
                Self::release_held_activities(tx, &run).await?;
                ("ActivityRetryScheduled", payload)
            } else {
                let failure_id = id();
                tx.charge_rows(1)?;
                Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,non_retryable,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'activity_execution',$3,'activity','activity',CASE WHEN $4='true' THEN TRUE ELSE FALSE END,FALSE,'',$5,'',0,'',$6,$7)")
                    .bind(&failure_id).bind(&run_id).bind(&execution_id).bind(if non_retryable { "true" } else { "false" })
                    .bind(super::report_columns::text(message.as_str().unwrap_or_default()).as_ref())
                    .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
                Self::query("UPDATE activity_executions SET status='failed',exception=$1,closed_at=$2,close_deadline_at=NULL,heartbeat_deadline_at=NULL WHERE id=$3")
                    .bind(exception).bind(DB::bind_time(at)).bind(&execution_id).execute(&mut **tx).await?;
                let row = Self::query("SELECT * FROM activity_executions WHERE id=$1").bind(&execution_id).fetch_one(&mut **tx).await?;
                let closed = Rows::attempt::<DB>(&Self::query("SELECT * FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_one(&mut **tx).await?)?;
                let mut payload = base(&row, &closed)?;
                for (field, value) in [
                    ("failure_id", json!(failure_id)), ("failure_category", json!("activity")), ("non_retryable", json!(non_retryable)),
                    ("exception_type", exception_type.clone()), ("exception_class", Value::Null), ("message", message.clone()),
                    ("code", json!(0)), ("exception", failure.clone()),
                ] {
                    payload[field] = value;
                }
                ("ActivityFailed", payload)
            }
        };
        Self::append(tx, &run_id, event_type, payload, Some(&task_id), None).await?;
        tx.summary_changed(&run_id);
        self.recorded_outcome(tx, &run_id, attempt_id).await
    }

    /// `PortableLocalActivityCleanup::snapshot` for the run's request: the
    /// worker names the request and its recorded delivery; the runtime
    /// supplies the root identity and the immutable cleanup deadline. None
    /// when the proof does not match them. A scope's cleanup arrives with
    /// scopes (Server #1808).
    async fn cleanup_snapshot(tx: &mut Transaction<'_, DB>, run: &DB::Row, proof: &Value, sequence: i64) -> Result<Option<Value>> {
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        let Some(proof) = proof.as_object() else {
            return Ok(None);
        };
        if proof.keys().any(|key| !matches!(key.as_str(), "request_id" | "delivery_history_event_id"))
            || proof.get("request_id") != Some(&json!(request_id))
        {
            return Ok(None);
        }
        let Some(delivery_id) = proof.get("delivery_history_event_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        let run_id = DB::string(run, "id")?;
        let request = Self::query("SELECT sequence,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationRequested' AND workflow_command_id=$2 ORDER BY sequence LIMIT 1")
            .bind(&run_id).bind(&request_id).fetch_optional(&mut **tx).await?;
        let delivery = Self::query("SELECT id,sequence,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' AND workflow_command_id=$2 AND id=$3")
            .bind(&run_id).bind(&request_id).bind(delivery_id).fetch_optional(&mut **tx).await?;
        let (Some(request), Some(delivery)) = (request, delivery) else {
            return Ok(None);
        };
        let delivered = DB::document_row(&delivery, "payload")?;
        let delivered_at = DB::optional_instant(run, "cancellation_delivered_at")?;
        let Some(start) = delivered["sequence"].as_i64() else {
            return Ok(None);
        };
        if DB::number(&delivery, "sequence")? <= DB::number(&request, "sequence")?
            || delivered["workflow_command_id"] != json!(request_id)
            || delivered["workflow_run_id"] != json!(run_id)
            || DB::optional_number(run, "cancellation_delivery_sequence")? != Some(start)
            || delivered_at.is_none_or(|at| DB::optional_instant(&delivery, "recorded_at").ok().flatten().is_none_or(|recorded| recorded < at))
        {
            return Ok(None);
        }
        if sequence <= start {
            return Ok(None);
        }
        let requested = DB::document_row(&request, "payload")?["cancellation"].clone();
        let delivered = &delivered["cancellation"];
        let deadline = instant(&requested["cleanup_deadline_at"]);
        if !requested.is_object() || !delivered.is_object()
            || requested["request_id"] != json!(request_id)
            || requested["root_request_id"] != delivered["root_request_id"]
            || requested["request_id"] != delivered["request_id"]
            || instant(&requested["requested_at"]).is_none() || instant(&requested["requested_at"]) != instant(&delivered["requested_at"])
            || deadline.is_none() || deadline != instant(&delivered["cleanup_deadline_at"])
            || deadline != DB::optional_instant(run, "cancellation_deadline_at")?
        {
            return Ok(None);
        }
        Ok(Some(json!({
            "request_id": request_id,
            "root_request_id": requested["root_request_id"],
            "delivery_history_event_id": delivery_id,
            "cleanup_deadline_at": deadline.map(iso),
        })))
    }

    /// Whether a validated cleanup snapshot still counts under the run's
    /// request: the run's own cleanup, or that of a cancelled scope.
    async fn cleanup_belongs(tx: &mut Transaction<'_, DB>, run: &DB::Row, snapshot: &Value) -> Result<bool> {
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(false);
        };
        let context = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationRequested' AND workflow_command_id=$2 ORDER BY sequence LIMIT 1")
            .bind(DB::string(run, "id")?).bind(&request_id).fetch_optional(&mut **tx).await?
            .map(|row| DB::document_row(&row, "payload")).transpose()?
            .map(|payload| payload["cancellation"].clone())
            .unwrap_or(Value::Null);
        let deadline = instant(&context["cleanup_deadline_at"]);
        if context["request_id"] != json!(request_id) || deadline.is_none() || deadline != DB::optional_instant(run, "cancellation_deadline_at")? {
            return Ok(false);
        }
        // A scope's cleanup belongs to its scope, whoever cancels the run
        // meanwhile. The snapshot stands for the scope's recorded delivery.
        Ok(snapshot.get("scope_id").is_some()
            || snapshot["request_id"] == context["request_id"] && snapshot["root_request_id"] == context["root_request_id"])
    }

    /// The cleanup deadline of a cancelled run for a local activity that a
    /// shield holds the cancellation back from (Server #2195). The recorded
    /// scopes say so, so no worker has to prove it.
    async fn shielded_work(tx: &mut Transaction<'_, DB>, run: &DB::Row, scope: &str) -> Result<Option<Value>> {
        if scope == super::cancellation_scopes::ROOT || !Self::scope_shielded(tx, &DB::string(run, "id")?, scope).await? {
            return Ok(None);
        }
        let deadline = DB::optional_instant(run, "cancellation_deadline_at")?;
        Ok(deadline.map(|deadline| json!({"cleanup_deadline_at": iso(deadline)})))
    }

    /// `PortableLocalActivityCleanup::isExecution` and `belongsToRunRequest`:
    /// the execution's cleanup snapshot when it was admitted as cleanup of
    /// the run's current request, after its delivery, or what a shield lets
    /// it have of the cleanup time.
    async fn run_cleanup(tx: &mut Transaction<'_, DB>, run: &DB::Row, execution_row: &DB::Row, started: &Value, started_sequence: i64)
        -> Result<Option<Value>>
    {
        let options = DB::optional_document_row(execution_row, "activity_options")?.unwrap_or(Value::Null);
        let stored = &options["cancellation_cleanup"];
        if !stored.is_object() {
            let scope = options["cancellation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT);
            return Self::shielded_work(tx, run, scope).await;
        }
        let sequence = DB::number(execution_row, "sequence")?;
        let snapshot = if let Some(scope) = stored["scope_id"].as_str() {
            // Scoped cleanup re-proves its scope's recorded delivery.
            let proof = json!({"scope_id": scope, "request_id": stored["request_id"], "delivery_history_event_id": stored["delivery_history_event_id"]});
            let operation_scope = stored["operation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT);
            Self::scoped_cleanup_snapshot(tx, &DB::string(run, "id")?, &proof, sequence, operation_scope).await?
        } else {
            let proof = json!({"request_id": stored["request_id"], "delivery_history_event_id": stored["delivery_history_event_id"]});
            Self::cleanup_snapshot(tx, run, &proof, sequence).await?
        };
        let Some(snapshot) = snapshot else {
            return Ok(None);
        };
        let delivery = Self::query("SELECT sequence FROM workflow_history_events WHERE id=$1")
            .bind(snapshot["delivery_history_event_id"].as_str().unwrap_or_default()).fetch_one(&mut **tx).await?;
        if started_sequence <= DB::number(&delivery, "sequence")?
            || *stored != snapshot || started["local_preparation"]["cancellation_cleanup"] != snapshot
            || !Self::cleanup_belongs(tx, run, &snapshot).await?
        {
            return Ok(None);
        }
        Ok(Some(snapshot))
    }

    /// The fence of an accepted run cancellation
    /// (`PortableLocalActivityControl`, `recordPortableOutcomeForContract`,
    /// `recoverForContract`): `ActivityCancelled` for this attempt under the
    /// request, recorded once while the attempt still runs. The hosting claim
    /// stays. Returns the request's recorded context and the event, or the
    /// refusal when the attempt already ended unfenced.
    async fn cancellation_fence(tx: &mut Transaction<'_, DB>, run: &DB::Row, execution_row: &DB::Row, attempt_id: &str)
        -> Result<std::result::Result<(Value, Option<String>), &'static str>>
    {
        let run_id = DB::string(run, "id")?;
        let request_id = DB::optional_string(run, "cancellation_request_command_id")?.unwrap_or_default();
        let context = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='CooperativeCancellationRequested' ORDER BY sequence LIMIT 1")
            .bind(&run_id).bind(&request_id).fetch_optional(&mut **tx).await?
            .map(|row| DB::document_row(&row, "payload")).transpose()?
            .map(|payload| payload["cancellation"].clone())
            .unwrap_or(Value::Null);
        if let Some(event) = Self::cancelled_event(tx, &run_id, &request_id, attempt_id).await? {
            return Ok(Ok((context, Some(event))));
        }
        let attempt_status = Self::query("SELECT status FROM activity_attempts WHERE id=$1").bind(attempt_id).fetch_one(&mut **tx).await?;
        if DB::string(execution_row, "status")? != "running" || DB::string(&attempt_status, "status")? != "running" {
            return Ok(Err("stale_activity_attempt"));
        }
        Self::deliver_activity_cancellation(tx, &run_id, &request_id, DB::number(execution_row, "sequence")?, now()).await?;
        Ok(Ok((context, Self::cancelled_event(tx, &run_id, &request_id, attempt_id).await?)))
    }

    /// The fence for an outcome or a recovery that meets the run's request
    /// (Server #2084). A member of a requested scope is fenced by its scope's
    /// request, as its control route does: the scope's delivery doesn't accept
    /// a fence under the run's. Returns the fence's event.
    #[allow(clippy::too_many_arguments)]
    async fn cancelled_attempt_fence(tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, execution_row: &DB::Row,
        attempt_id: &str, owner: &str, task_attempt: i64) -> Result<std::result::Result<Option<String>, &'static str>>
    {
        let run_id = DB::string(run, "id")?;
        let options = DB::optional_document_row(execution_row, "activity_options")?.unwrap_or(Value::Null);
        let scope_id = options["cancellation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT);
        if scope_id == super::cancellation_scopes::ROOT || options.get("cancellation_cleanup").is_some()
            || !Self::scope_requested(tx, &run_id, scope_id).await?
        {
            return Ok(Self::cancellation_fence(tx, run, execution_row, attempt_id).await?.map(|(_, event)| event));
        }
        let held = DB::string(task, "status")? == "leased" && DB::optional_string(task, "lease_owner")?.as_deref() == Some(owner)
            && DB::number(task, "attempt_count")? == task_attempt;
        if !held {
            return Ok(Err("workflow_claim_mismatch"));
        }
        if DB::optional_instant(task, "lease_expires_at")?.is_none_or(|expires| now() >= expires) {
            return Ok(Err("workflow_claim_expired"));
        }
        let (task_id, execution_id) = (DB::string(task, "id")?, DB::string(execution_row, "id")?);
        match Self::stop_scoped_local(tx, &task_id, &run_id, owner, task_attempt, &execution_id, scope_id).await? {
            Some(Ok(())) => {}
            Some(Err(reason)) => return Ok(Err(reason)),
            None => return Ok(Err("cancellation_scope_request_history_invalid")),
        }
        for row in Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCancelled' ORDER BY sequence")
            .bind(&run_id).fetch_all(&mut **tx).await?
        {
            if DB::document_row(&row, "payload")?["activity_attempt_id"] == json!(attempt_id) {
                return Ok(Ok(Some(DB::string(&row, "id")?)));
            }
        }
        Ok(Ok(None))
    }

    /// This attempt's `ActivityCancelled` under the request.
    async fn cancelled_event(tx: &mut Transaction<'_, DB>, run_id: &str, request_id: &str, attempt_id: &str) -> Result<Option<String>> {
        for row in Self::query("SELECT id,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityCancelled' AND workflow_command_id=$2 ORDER BY sequence")
            .bind(run_id).bind(request_id).fetch_all(&mut **tx).await?
        {
            if DB::document_row(&row, "payload")?["activity_attempt_id"] == json!(attempt_id) {
                return Ok(Some(DB::string(&row, "id")?));
            }
        }
        Ok(None)
    }

    /// The receipt of the outcome just recorded.
    async fn recorded_outcome(&self, tx: &mut Transaction<'_, DB>, run_id: &str, attempt_id: &str) -> Result<Value> {
        let Some((event_id, event_type, _, payload, event_task, recorded_at)) = Self::outcome_event(tx, run_id, attempt_id).await? else {
            return Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, "local_activity_outcome_unrecorded"));
        };
        Ok(outcome_receipt(&event_id, &event_type, run_id, &event_task, &recorded_at, &payload, false))
    }
}
