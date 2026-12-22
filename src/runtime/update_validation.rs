//! Published PHP 2.11.1's synchronous update validation
//! (`WorkflowUpdateValidationTaskBroker` and
//! `ValidatedExternalWorkflowUpdateAdmission`).
//!
//! An update whose durable contract declares a validator is not admitted until
//! a validator-capable worker approves it. The caller waits up to
//! `DW_UPDATE_VALIDATION_TIMEOUT` seconds. A worker claims the validation task
//! for `DW_UPDATE_VALIDATION_LEASE_TIMEOUT` seconds and approves or rejects it.
//! Every outcome stays on the task row, so a retry with the same `request_id`
//! and arguments gets the same answer.
use super::transaction::{ClaimTarget, Transaction};
use super::workflow_poll_requests::WorkflowPollRequest;
use super::workflow_turns::{self, UNSUPPORTED_PATCH};
use super::{Result, backend::Backend, refuse, store::{Store, id, now}, text, wire};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::OnceLock;
use std::time::Duration;

pub(super) const CAPABILITY: &str = "update_validation_tasks";
pub(super) const PROTECTED_SIGNAL_CAPABILITY: &str = "protected_signal_validation_v1";
pub(super) fn supports_protected_updates(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|names| names.iter().any(|name| name == "protected_update_tasks_v1"))
}

const CONTRACT_FIELD: &str = "update_validators";
const TERMINAL: [&str; 4] = ["approved", "rejected", "failed", "timed_out"];
pub(super) const VALIDATOR_REJECTED: &str = "update_validator_rejected";
/// The reason a run's close settles its open validation tasks with (#1817):
/// the reason a fresh update on a closed run is rejected with.
const RUN_CLOSED: &str = "run_not_active";
const RUN_CLOSED_MESSAGE: &str = "The workflow run closed before the validator decided.";
const TIMEOUT_MESSAGE: &str = "Synchronous update validation did not complete before the acceptance deadline.";
const NOT_ADVERTISED: &str = "Worker registration does not advertise synchronous update validation.";

/// `server.update_validation`: how long a caller waits for a validator, and
/// how long a worker's claim lasts.
pub(super) fn timeouts() -> (i64, i64) {
    static TIMEOUTS: OnceLock<(i64, i64)> = OnceLock::new();
    *TIMEOUTS.get_or_init(|| crate::config_audit::update_validation_timeouts(|key| std::env::var(key).ok()))
}

/// `WorkerProtocol::serverCapabilities()['synchronous_update_validation']`.
pub(super) fn capability() -> Value {
    let (timeout, lease) = timeouts();
    json!({"supported":true,"minimum_protocol_version":"1.13","acceptance_boundary":"validator_approved",
        "worker_capability":CAPABILITY,"workflow_contract_field":CONTRACT_FIELD,
        "validator_execution":"replay_without_handler_or_state_commit","request_id_required":true,
        "duplicate_completion":"typed_rejection","stale_completion":"typed_rejection",
        "missing_contract":"typed_rejection","unsupported_worker":"typed_rejection",
        "task_poll":{"strategy":"multiplexed","endpoint":"/worker/workflow-tasks/poll","request_field":"task_kinds",
            "task_kinds":["workflow","update_validation"],"default_task_kinds":["workflow"],
            "response_discriminator":"task.task_kind","poll_request_id_binding":"normalized_task_kind_set",
            "poll_request_id_conflict_reason":"poll_request_task_kinds_conflict"},
        "completion":{"approve_endpoint":"/worker/update-validation-tasks/{taskId}/approve",
            "reject_endpoint":"/worker/update-validation-tasks/{taskId}/reject",
            "fence_fields":["lease_owner","update_validation_attempt"],
            "typed_failure_reasons":["update_validation_task_not_found","duplicate_update_validation_completion",
                "update_validation_task_not_leased","update_validation_lease_owner_mismatch",
                "stale_update_validation_completion","update_validation_lease_expired","update_validator_worker_lost"]},
        "timeout_seconds":timeout,"lease_timeout_seconds":lease,
        "sdk_surfaces":{"sdk-python":"validator_capable","sdk-php":"validator_capable","sdk-rust":"validator_capable"}})
}

/// The 409 a poll gets from a registration without the capability.
pub(super) fn not_advertised() -> super::RuntimeError {
    super::RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"task":null,"poll_status":"unsupported",
            "reason":"update_validation_capability_not_advertised","error":NOT_ADVERTISED}),
    }
}

/// `stringValue`: a trimmed, non-empty string.
fn string_value(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|text| !text.is_empty())
}

/// `stringList`: trimmed, unique, non-empty strings.
fn string_list(value: &Value) -> Vec<String> {
    let mut list: Vec<String> = value
        .as_array()
        .map(|items| items.iter().filter_map(string_value).map(str::to_owned).collect())
        .unwrap_or_default();
    list.sort();
    list.dedup();
    list
}

/// `validationErrors`: field names mapped to their non-empty string messages.
pub(super) fn validation_errors(value: &Value) -> Map<String, Value> {
    let fields: Vec<(String, &Value)> = match value {
        Value::Object(map) => map.iter().map(|(field, messages)| (field.clone(), messages)).collect(),
        Value::Array(list) => list.iter().enumerate().map(|(field, messages)| (field.to_string(), messages)).collect(),
        _ => vec![],
    };
    let mut errors = Map::new();
    for (field, messages) in fields {
        let Some(messages) = messages.as_array() else { continue };
        let kept: Vec<Value> = messages
            .iter()
            .filter(|message| message.as_str().is_some_and(|text| !text.is_empty()))
            .cloned()
            .collect();
        if !kept.is_empty() {
            errors.insert(field, Value::Array(kept));
        }
    }
    errors
}

fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `ValidatedExternalWorkflowUpdateAdmission::validationFailure`.
pub(super) fn admission_failure(
    workflow_id: &str,
    run_id: &str,
    name: &str,
    reason: &str,
    message: &str,
    retryable: bool,
    validation_errors: Option<Value>,
) -> Value {
    let mut body = json!({"workflow_id":workflow_id,"run_id":run_id,"update_name":name,
        "outcome":"update_validation_failed","reason":reason,"rejection_reason":reason,"message":message});
    if let Some(errors) = validation_errors.filter(|errors| errors.as_object().is_some_and(|map| !map.is_empty())) {
        body["validation_errors"] = errors;
    }
    body["retryable"] = json!(retryable);
    body
}

/// `WorkflowUpdateValidationTaskBroker::failure`.
#[allow(clippy::too_many_arguments)]
fn broker_failure(
    workflow_id: &str,
    run_id: &str,
    name: &str,
    reason: &str,
    message: &str,
    errors: Map<String, Value>,
    update_id: &str,
    retryable: bool,
) -> Value {
    let rejected = reason == VALIDATOR_REJECTED;
    let mut body = json!({"approved":false,"workflow_id":workflow_id,"run_id":run_id,"update_name":name,"update_id":update_id});
    if rejected {
        body["update_status"] = json!("rejected");
    }
    body["outcome"] = json!(if rejected { "rejected_invalid_arguments" } else { "update_validation_failed" });
    body["reason"] = json!(reason);
    body["rejection_reason"] = json!(reason);
    body["message"] = json!(message);
    if !errors.is_empty() {
        body["validation_errors"] = Value::Object(errors);
    }
    body["retryable"] = json!(retryable);
    body
}

/// `staleValidationFailure`: the run moved on between validation and commit.
pub(super) fn stale_failure(workflow_id: &str, run_id: &str, name: &str, update_id: &str, message: &str) -> (StatusCode, Value) {
    let mut body = json!({"workflow_id":workflow_id});
    if !run_id.is_empty() {
        body["run_id"] = json!(run_id);
    }
    body["update_name"] = json!(name);
    body["update_id"] = json!(update_id);
    body["outcome"] = json!("update_validation_failed");
    body["reason"] = json!("stale_update_validation_completion");
    body["rejection_reason"] = json!("stale_update_validation_completion");
    body["message"] = json!(message);
    body["retryable"] = json!(true);
    (StatusCode::CONFLICT, body)
}

/// `RunCommandContract::forRun` from durable history: the start event holds
/// every declared contract field, and each declared query and update has a
/// handler contract.
pub(super) fn durable_contract(started: &Value) -> bool {
    const FIELDS: [&str; 9] = ["declared_queries", "declared_query_contracts", "declared_signals",
        "declared_signal_contracts", "declared_updates", "declared_update_contracts", "declared_entry_method",
        "declared_entry_mode", "declared_entry_declaring_class"];
    if !FIELDS.iter().all(|field| started.get(*field).is_some()) {
        return false;
    }
    let lists = ["declared_queries", "declared_query_contracts", "declared_signals", "declared_signal_contracts",
        "declared_updates", "declared_update_contracts"];
    if !lists.iter().all(|field| started[*field].is_array()) {
        return false;
    }
    if started["declared_entry_method"] != "handle"
        || started["declared_entry_mode"] != "canonical"
        || string_value(&started["declared_entry_declaring_class"]).is_none()
    {
        return false;
    }
    let covered = |names: &str, contracts: &str| {
        let handled: Vec<&str> = started[contracts]
            .as_array()
            .map(|items| items.iter().filter_map(|item| string_value(&item["name"])).collect())
            .unwrap_or_default();
        string_list(&started[names]).iter().all(|name| handled.contains(&name.as_str()))
    };
    covered("declared_queries", "declared_query_contracts") && covered("declared_updates", "declared_update_contracts")
}

/// What one update's validation decided.
pub(super) enum Validation {
    /// Admit the update under the task's id.
    Approved { task_id: String, input_hash: String },
    /// The validator refused it; the rejection is recorded durably.
    Rejected { failure: Value, validation_errors: Value },
    /// Anything else: answer with this status and body, recording nothing.
    Failed(StatusCode, Value),
    /// The run closed before the validator decided (#1817). An update is
    /// admitted again, as a fresh one, and gets the answer for a closed run;
    /// a protected signal gets the stale-validation answer.
    RunClosed,
}

/// The command a caller asked to validate.
pub(super) struct ValidationRequest<'a> {
    pub(super) workflow_id: &'a str,
    pub(super) run_id: &'a str,
    pub(super) workflow_type: &'a str,
    pub(super) task_queue: &'a str,
    pub(super) compatibility: Option<&'a str>,
    pub(super) fingerprint: Option<&'a str>,
    pub(super) name: &'a str,
    pub(super) request_id: &'a str,
    pub(super) arguments: &'a str,
    pub(super) protected: bool,
    pub(super) context: Option<&'a Value>,
    pub(super) signal_contract: Option<&'a Value>,
}

impl ValidationRequest<'_> {
    fn matches(&self, worker: &Registration) -> bool {
        match self.signal_contract {
            Some(contract) => worker.serves_signal(self.workflow_type, self.compatibility, self.fingerprint, contract),
            None => worker.serves(self.workflow_type, self.name, self.compatibility, self.fingerprint, self.protected),
        }
    }
}

/// `inputHash`: the codec and serialized arguments.
pub(super) fn input_hash(arguments: &str) -> String {
    sha256(&format!("avro\0{arguments}"))
}

/// One registration as validation routing reads it.
struct Registration {
    worker_id: String,
    fresh: bool,
    capable: bool,
    protected: bool,
    protected_signals: bool,
    workflow_types: Vec<String>,
    contracts: Value,
    build_id: Option<String>,
    fingerprints: Value,
}

impl Registration {
    /// `workerMatchesRun` and the type, contract, build and fingerprint
    /// parts of `workerMatchesTask`.
    fn serves(&self, workflow_type: &str, name: &str, compatibility: Option<&str>, fingerprint: Option<&str>, protected: bool) -> bool {
        let command_field = if protected { "updates" } else { CONTRACT_FIELD };
        (!protected || self.protected)
            && self.workflow_types.iter().any(|kind| kind == workflow_type)
            && self.contracts[workflow_type].is_object()
            && string_list(&self.contracts[workflow_type][command_field]).iter().any(|declared| declared == name)
            && compatibility.is_none_or(|required| self.build_id.as_deref() == Some(required))
            && fingerprint.is_none_or(|recorded| self.fingerprints[workflow_type].as_str() == Some(recorded))
    }

    fn serves_signal(&self, workflow_type: &str, compatibility: Option<&str>, fingerprint: Option<&str>, contract: &Value) -> bool {
        self.protected_signals
            && self.workflow_types.iter().any(|kind| kind == workflow_type)
            && self.build_id.as_deref() == compatibility
            && fingerprint.is_none_or(|recorded| self.fingerprints[workflow_type].as_str() == Some(recorded))
            && self.contracts[workflow_type]["signal_contracts"].as_array()
                .is_some_and(|entries| entries.contains(contract))
    }
}

/// What the workers that serve `workflow_type` state about a validator for
/// update `name`: declared, absent, or the refusal when they don't say.
fn validator_declared(workers: &[Registration], workflow_type: &str, name: &str)
    -> std::result::Result<bool, (&'static str, &'static str, bool)>
{
    let contracts: Vec<_> = workers.iter()
        .filter(|worker| worker.workflow_types.iter().any(|kind| kind == workflow_type))
        .map(|worker| &worker.contracts[workflow_type])
        .collect();
    let lists = |contract: &Value, field: &str| string_list(&contract[field]).iter().any(|entry| entry == name);
    if contracts.iter().any(|contract| lists(contract, CONTRACT_FIELD)) {
        return Ok(true);
    }
    // A worker without a contract, or whose contract has the update but no
    // list of validators, may hold a validator the Server can't see.
    if contracts.iter().any(|contract| !contract["updates"].is_array()
        || lists(contract, "updates") && !contract[CONTRACT_FIELD].is_array())
    {
        return Err(("update_validator_contract_missing",
            "A worker that serves this imported run does not state whether the update has a validator, so the Server can't apply it safely. Use an SDK release that declares update validators on every worker for this workflow type.", true));
    }
    if !contracts.iter().any(|contract| lists(contract, "updates")) {
        return Err(("update_validator_worker_incompatible",
            "No active worker for this imported run declares the update. Register its handler, then retry.", true));
    }
    Ok(false)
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
    fn registration(&self, row: &DB::Row) -> Result<Registration> {
        let fresh_after = now() - chrono::Duration::seconds(self.worker_stale_after_seconds.max(1));
        // `WorkerPollFence::isFresh`: active, with a recent heartbeat.
        let fresh = DB::optional_string(row, "status")?.as_deref() == Some("active")
            && DB::optional_instant(row, "last_heartbeat_at")?.is_some_and(|heartbeat| heartbeat >= fresh_after);
        let capabilities = DB::optional_document_row(row, "capabilities")?.unwrap_or(Value::Null);
        Ok(Registration {
            worker_id: DB::string(row, "worker_id")?,
            fresh,
            capable: capabilities.as_array().is_some_and(|names| names.iter().any(|name| name == CAPABILITY)),
            protected: supports_protected_updates(&capabilities),
            protected_signals: capabilities.as_array().is_some_and(|names| names.iter().any(|name| name == PROTECTED_SIGNAL_CAPABILITY)),
            workflow_types: string_list(&DB::optional_document_row(row, "supported_workflow_types")?.unwrap_or(Value::Null)),
            contracts: DB::optional_document_row(row, "workflow_command_contracts")?.unwrap_or(Value::Null),
            build_id: DB::optional_string(row, "build_id")?.filter(|build| !build.is_empty()),
            fingerprints: DB::optional_document_row(row, "workflow_definition_fingerprints")?.unwrap_or(Value::Null),
        })
    }

    /// Whether this registration may claim validation tasks at all.
    pub(super) async fn worker_validates(&self, worker_id: &str) -> Result<bool> {
        let row = Self::query("SELECT * FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2")
            .bind(worker_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(row) => self.registration(&row)?.capable,
            None => false,
        })
    }

    /// Whether update `name` has a validator, as the live workers that serve
    /// `run` declare it. One worker that declares a validator is enough. No
    /// validator is an answer only when every worker that serves the run
    /// states its validators, so an update never skips one silently. Without
    /// an answer: the reason, the message and whether a retry may help
    /// (Server #2037).
    pub(super) async fn worker_declares_validator(
        &self, connection: &mut DB::Connection, run: &DB::Row, name: &str,
    ) -> Result<std::result::Result<bool, (&'static str, &'static str, bool)>> {
        let queue = DB::optional_string(run, "queue")?.filter(|queue| !queue.trim().is_empty());
        let workflow_type = DB::string(run, "workflow_type")?;
        let compatibility = DB::optional_string(run, "compatibility")?.filter(|build| !build.is_empty());
        let rows = Self::query("SELECT * FROM workflow_worker_registrations WHERE namespace=$1 AND task_queue=$2 AND status='active'")
            .bind(self.namespace.as_ref())
            .bind(queue.as_deref().unwrap_or("default"))
            .fetch_all(&mut *connection)
            .await?;
        let mut workers = Vec::with_capacity(rows.len());
        for row in &rows {
            let worker = self.registration(row)?;
            if worker.fresh {
                workers.push(worker);
            }
        }
        if workers.is_empty() {
            return Ok(Err(("update_validator_worker_unavailable",
                "No active worker is registered for this imported run, so the Server can't tell whether the update has a validator. Retry after a worker registers.", true)));
        }
        workers.retain(|worker| compatibility.is_none() || worker.build_id == compatibility);
        Ok(validator_declared(&workers, &workflow_type, name))
    }

    /// `route`: the first missing link between the queue's workers and this
    /// run's validator, with its message and whether a retry may help.
    async fn validation_route(&self, request: &ValidationRequest<'_>) -> Result<Option<(&'static str, &'static str, bool)>> {
        let rows = Self::query("SELECT * FROM workflow_worker_registrations WHERE namespace=$1 AND task_queue=$2 AND status='active'")
            .bind(self.namespace.as_ref())
            .bind(request.task_queue)
            .fetch_all(&self.pool)
            .await?;
        let mut workers = Vec::with_capacity(rows.len());
        for row in &rows {
            let worker = self.registration(row)?;
            if worker.fresh {
                workers.push(worker);
            }
        }
        if workers.is_empty() {
            return Ok(Some(("update_validator_worker_unavailable",
                "No active worker is available to perform synchronous update validation.", true)));
        }
        workers.retain(|worker| worker.capable);
        if workers.is_empty() {
            return Ok(Some(("update_validation_capability_unsupported",
                "Active workers do not advertise synchronous pre-accept update validation.", false)));
        }
        if !workers.iter().any(|worker| request.matches(worker)) {
            return Ok(Some(("update_validator_worker_incompatible",
                "Active workers do not advertise a validator-capable implementation matching this workflow run.", true)));
        }
        if request.signal_contract.is_some() {
            return Ok(None);
        }
        // A validator replays the run and needs its recorded policies.
        let mut connection = self.pool.acquire().await?;
        let mut missing_condition_clock = false;
        let mut missing_replay_support = false;
        for row in &rows {
            let worker = self.registration(row)?;
            if worker.fresh && worker.capable
                && request.matches(&worker)
                && Self::group_policies_supported(&mut *connection, row, request.run_id).await?
            {
                if Self::condition_resolution_clock_supported(&mut *connection, row, request.run_id).await? {
                    if self.validation_replay_mode(&mut *connection, row, request.run_id, true).await?.is_some() {
                        return Ok(None);
                    }
                    missing_replay_support = true;
                }
                missing_condition_clock = true;
            }
        }
        if missing_replay_support {
            return Ok(Some(("update_validator_workflow_replay_unsupported",
                "Active validator workers do not support the workflow turns and staged patches recorded by this run.", true)));
        }
        if missing_condition_clock {
            return Ok(Some(("update_validator_condition_wait_resolution_clock_unsupported",
                "Active validator workers do not support the condition wait resolution clock recorded by this run.", true)));
        }
        Ok(Some(("update_validator_parallel_group_policy_unsupported",
            "Active validator workers do not register every parallel group policy this workflow run's history records.", true)))
    }

    pub(super) async fn validate_protected_signal(
        &self, workflow_id: &str, name: &str, arguments: &str,
        target: &super::signal_payloads::ProtectedSignalValidation,
    ) -> Result<()> {
        // The signal intake owns its retained command key. This round trip
        // validates one immutable candidate and has no application effects.
        let request_id = id();
        let request = ValidationRequest {
            workflow_id,
            run_id: &target.run_id,
            workflow_type: &target.workflow_type,
            task_queue: &target.task_queue,
            compatibility: target.compatibility.as_deref(),
            fingerprint: target.fingerprint.as_deref(),
            name,
            request_id: &request_id,
            arguments,
            protected: true,
            context: None,
            signal_contract: Some(&target.contract),
        };
        if self.validation_route(&request).await?.is_some() {
            return Err(refuse(StatusCode::CONFLICT, "protected_signal_validation_unavailable"));
        }
        match self.validate_command(&request).await? {
            Validation::Approved { input_hash: hash, .. } if hash == input_hash(arguments) => Ok(()),
            Validation::Approved { .. } => Err(super::signal_payloads::stale_validation()),
            Validation::Rejected { .. } => Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_signal_arguments")),
            Validation::Failed(status, _) => Err(refuse(status, "protected_signal_validation_failed")),
            // The validated run closed first (#1817): the caller revalidates
            // against the instance's current run, as when the run moves on
            // during validation.
            Validation::RunClosed => Err(super::signal_payloads::stale_validation()),
        }
    }

    /// `findOrCreateTask`: one task per run, update name and request id.
    async fn validation_task(&self, request: &ValidationRequest<'_>, input_hash: &str) -> Result<DB::Row> {
        // An empty update name is reserved for Native's signal-validation
        // rows. Update names must be non-empty, so earlier brokers cannot
        // offer these rows to update validators.
        let stored_name = if request.signal_contract.is_some() { "" } else { request.name };
        let key = sha256(&[self.namespace.as_ref(), request.run_id, stored_name, request.request_id].join("\0"));
        let mut tx = self.begin().await?;
        if request.signal_contract.is_some() {
            let expired = now() - chrono::Duration::seconds(timeouts().0.max(timeouts().1).max(60));
            Self::query("DELETE FROM workflow_update_validation_tasks WHERE namespace=$1 AND task_queue=$2 AND update_name='' AND created_at<$3")
                .bind(self.namespace.as_ref()).bind(request.task_queue).bind(DB::bind_time(expired))
                .execute(&mut *tx).await?;
        }
        let existing = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE idempotency_key=$1")
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(existing) = existing {
            tx.commit().await?;
            return Ok(existing);
        }
        let task_id = id();
        let at = now();
        Self::query("INSERT INTO workflow_update_validation_tasks(id,idempotency_key,namespace,workflow_instance_id,workflow_run_id,workflow_type,task_queue,compatibility,workflow_definition_fingerprint,update_name,request_id,input_hash,payload_codec,arguments,command_context,status,attempt_count,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'avro',$13,$14,'pending',0,$15,$16)")
            .bind(&task_id).bind(&key).bind(self.namespace.as_ref()).bind(request.workflow_id).bind(request.run_id)
            .bind(request.workflow_type).bind(request.task_queue).bind(request.compatibility).bind(request.fingerprint)
            .bind(stored_name).bind(request.request_id).bind(input_hash).bind(request.arguments)
            .bind(request.signal_contract.or(request.context).map(DB::document)).bind(DB::bind_time(at)).bind(DB::bind_time(at))
            .execute(&mut *tx)
            .await?;
        let row = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(&task_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `WorkflowUpdateValidationTaskBroker::validate`.
    pub(super) async fn validate_command(&self, request: &ValidationRequest<'_>) -> Result<Validation> {
        let hash = input_hash(request.arguments);
        let task = self.validation_task(request, &hash).await?;
        let task_id = DB::string(&task, "id")?;
        if DB::string(&task, "input_hash")? != hash {
            return Ok(Validation::Failed(StatusCode::CONFLICT, broker_failure(
                request.workflow_id, request.run_id, request.name, "update_validation_idempotency_conflict",
                "The update request ID was already used with different arguments.", Map::new(), &task_id, false)));
        }
        if !TERMINAL.contains(&DB::string(&task, "status")?.as_str()) {
            if request.signal_contract.is_none() && let Some((reason, message, retryable)) = self.validation_route(request).await? {
                return Ok(Validation::Failed(StatusCode::CONFLICT, broker_failure(
                    request.workflow_id, request.run_id, request.name, reason, message, Map::new(), &task_id, retryable)));
            }
            // Pollers on this node wake now; other nodes find the task on
            // their next read.
            self.wake.notify_waiters();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(timeouts().0 as u64);
            loop {
                let wake = self.wake.notified();
                let status = Self::query("SELECT status FROM workflow_update_validation_tasks WHERE id=$1")
                    .bind(&task_id)
                    .fetch_one(&self.pool)
                    .await?;
                if TERMINAL.contains(&DB::string(&status, "status")?.as_str()) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    self.time_out_validation(&task_id).await?;
                    break;
                }
                tokio::select! {
                    _ = wake => {},
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {},
                    _ = tokio::time::sleep_until(deadline) => {},
                }
            }
        }
        let task = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(&task_id)
            .fetch_one(&self.pool)
            .await?;
        self.validation_result(&task, request)
    }

    /// `result`: an approval, or the stored failure with its HTTP status.
    fn validation_result(&self, task: &DB::Row, request: &ValidationRequest<'_>) -> Result<Validation> {
        let task_id = DB::string(task, "id")?;
        let status = DB::string(task, "status")?;
        if status == "approved" {
            return Ok(Validation::Approved { task_id, input_hash: DB::string(task, "input_hash")? });
        }
        let reason = DB::optional_string(task, "rejection_reason")?.unwrap_or_else(|| "update_validation_failed".into());
        if status == "failed" && reason == RUN_CLOSED {
            return Ok(Validation::RunClosed);
        }
        let message = DB::optional_string(task, "rejection_message")?.unwrap_or_else(|| "Synchronous update validation failed.".into());
        let errors = validation_errors(&DB::optional_document_row(task, "validation_errors")?.unwrap_or(Value::Null));
        let mut failure = broker_failure(request.workflow_id, request.run_id, request.name, &reason, &message, errors.clone(), &task_id, false);
        if let Some(kind) = DB::optional_string(task, "failure_type")? {
            failure["failure_type"] = json!(kind);
        }
        failure["update_validation_attempt"] = json!(DB::number(task, "attempt_count")?);
        if status == "rejected" && (reason == VALIDATOR_REJECTED || request.protected && reason == "invalid_update_arguments"
            || request.signal_contract.is_some() && reason == "invalid_signal_arguments") {
            return Ok(Validation::Rejected { failure, validation_errors: Value::Object(errors) });
        }
        let http = match status.as_str() {
            "rejected" => StatusCode::UNPROCESSABLE_ENTITY,
            "timed_out" => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::CONFLICT,
        };
        Ok(Validation::Failed(http, failure))
    }

    /// Settle a closing run's open validation tasks in the transaction that
    /// closes it (#1817). No worker is offered a validation of a closed run;
    /// a waiting caller wakes to the closed-run answer; a worker that still
    /// holds a lease gets `duplicate_update_validation_completion`, as for
    /// any settled task.
    pub(super) async fn settle_closed_run_validations(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        let at = now();
        Self::query("UPDATE workflow_update_validation_tasks SET status='failed',rejection_reason=$1,rejection_message=$2,failed_at=$3,lease_expires_at=NULL,updated_at=$4 WHERE workflow_run_id=$5 AND status IN ('pending','leased')")
            .bind(RUN_CLOSED).bind(RUN_CLOSED_MESSAGE).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(run_id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// `markTimedOut`: the reason names what was still missing.
    async fn time_out_validation(&self, task_id: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let task = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(task_id)
            .fetch_one(&mut *tx)
            .await?;
        let status = DB::string(&task, "status")?;
        if TERMINAL.contains(&status.as_str()) {
            tx.commit().await?;
            return Ok(());
        }
        let owner = DB::optional_string(&task, "lease_owner")?;
        let mut lost = false;
        if status == "leased" {
            let worker = match owner.as_deref() {
                Some(owner) => Self::query("SELECT * FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
                    .bind(DB::string(&task, "namespace")?)
                    .bind(owner)
                    .fetch_optional(&mut *tx)
                    .await?,
                None => None,
            };
            lost = match worker {
                Some(worker) => !self.registration(&worker)?.fresh,
                None => true,
            };
        }
        let (reason, message) = if lost {
            ("update_validator_worker_lost", "The validator worker was lost before returning a validation result.")
        } else if status == "pending" {
            ("update_validation_task_not_claimed", TIMEOUT_MESSAGE)
        } else {
            ("update_validation_execution_timeout", TIMEOUT_MESSAGE)
        };
        let at = now();
        Self::query("UPDATE workflow_update_validation_tasks SET status='timed_out',rejection_reason=$1,rejection_message=$2,timed_out_at=$3,lease_expires_at=NULL,updated_at=$4 WHERE id=$5")
            .bind(reason).bind(message).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(task_id)
            .execute(&mut *tx)
            .await?;
        if self.workflow_turn_mode.negotiates() {
            Self::delete_validation_replay_state(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `approvedTask`: the approval still stands for this run and input.
    pub(super) async fn approved_validation(
        tx: &mut super::transaction::Transaction<'_, DB>,
        task_id: &str,
        run_id: &str,
        input_hash: &str,
    ) -> Result<bool> {
        Ok(Self::query("SELECT id FROM workflow_update_validation_tasks WHERE id=$1 AND workflow_run_id=$2 AND input_hash=$3 AND status='approved' AND update_name<>''")
            .bind(task_id).bind(run_id).bind(input_hash)
            .fetch_optional(&mut **tx)
            .await?
            .is_some())
    }

    /// `claim`: the oldest claimable task this worker can validate, leased
    /// to it for the lease timeout.
    async fn claim_update_validation(
        &self, worker_id: &str, task_queue: &str, protocol: &str,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
    ) -> Result<Option<ValidationClaim>> {
        let mut tx = self.begin().await?;
        if let Some(fence) = fence
            && !self.worker_poll_fence_holds_in(&mut tx, fence, worker_id).await?
        {
            tx.commit().await?;
            return Ok(None);
        }
        let claimed = self.claim_update_validation_in(&mut tx, worker_id, task_queue, protocol).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    async fn validation_claim_candidates(
        &self, tx: &mut Transaction<'_, DB>, queue: &str, at: chrono::DateTime<chrono::Utc>, supports_signal: bool,
        task_id: Option<&str>,
    ) -> Result<Vec<DB::Row>> {
        let signals = i64::from(supports_signal);
        let cutoff = DB::bind_time(at - chrono::Duration::seconds(timeouts().0));
        Ok(match task_id {
            Some(id) => Self::query("SELECT * FROM workflow_update_validation_tasks WHERE namespace=$1 AND task_queue=$2 AND (status='pending' OR (status='leased' AND lease_expires_at<=$3)) AND (update_name<>'' OR ($4=1 AND created_at>$5)) AND id=$6")
                .bind(self.namespace.as_ref()).bind(queue).bind(DB::bind_time(at))
                .bind(signals).bind(cutoff).bind(id).fetch_all(&mut **tx).await?,
            None => Self::query("SELECT * FROM workflow_update_validation_tasks WHERE namespace=$1 AND task_queue=$2 AND (status='pending' OR (status='leased' AND lease_expires_at<=$3)) AND (update_name<>'' OR ($4=1 AND created_at>$5)) ORDER BY created_at,id LIMIT 25")
                .bind(self.namespace.as_ref()).bind(queue).bind(DB::bind_time(at))
                .bind(signals).bind(cutoff).fetch_all(&mut **tx).await?,
        })
    }

    fn validator_matches_task(worker: &Registration, task: &DB::Row) -> Result<bool> {
        let compatibility = DB::optional_string(task, "compatibility")?;
        let fingerprint = DB::optional_string(task, "workflow_definition_fingerprint")?;
        let workflow_type = DB::string(task, "workflow_type")?;
        let name = DB::string(task, "update_name")?;
        if name.is_empty() {
            let contract = DB::document_row(task, "command_context")?;
            return Ok(worker.serves_signal(&workflow_type, compatibility.as_deref(), fingerprint.as_deref(), &contract));
        }
        Ok(worker.serves(&workflow_type, &name,
            compatibility.as_deref(), fingerprint.as_deref(),
            super::updates::protected_update_arguments(&DB::string(task, "arguments")?)))
    }

    /// A validator for a tracked run needs the turn projection and every staged
    /// decision in the history it will replay. Protected signal validation
    /// checks its argument contract without replaying a workflow.
    async fn validation_replay_mode(
        &self, connection: &mut DB::Connection, registration: &DB::Row, run_id: &str, flag_protocol: bool,
    ) -> Result<Option<bool>> {
        let child_input = Self::has_child_turn_input_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?;
        let group_input = Self::requires_group_inputs_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?;
        let outcome_input = self.workflow_turn_mode.records()
            && Self::has_outcome_turn_input_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?;
        // Server #1477: validation replays history, so a retained cause
        // chain needs a registered reader.
        if !super::failure_causes::declares_reader(&DB::optional_document_row(registration, "capabilities")?)
            && Self::requires_cause_reader_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?
        {
            return Ok(None);
        }
        if !self.workflow_turn_mode.negotiates() {
            return Ok((!child_input && !group_input && !outcome_input).then_some(false));
        }
        if Self::query(DB::WORKFLOW_TURN_TRACKING_SQL)
            .bind(run_id).bind(run_id).fetch_optional(&mut *connection).await?.is_none()
        {
            let has_flags = self.workflow_turn_mode.reads_sdk_behavior_flags()
                && Self::has_sdk_behavior_activation_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?;
            return Ok((!has_flags).then_some(false));
        }
        let manifest = DB::optional_document_row(registration, "capability_manifest")?.unwrap_or(Value::Null);
        if self.workflow_turn_mode.reads_sdk_behavior_flags()
            && !(flag_protocol && super::sdk_behavior_flags::reader_supported(&manifest))
            && Self::has_sdk_behavior_activation_through(&mut *connection, run_id, DB::HISTORY_SEQUENCE_MAX).await?
        {
            return Ok(None);
        }
        Ok((workflow_turns::supported(&manifest)
            && (!child_input || workflow_turns::child_inputs_supported(&manifest))
            && (!group_input || workflow_turns::group_inputs_supported(&manifest))
            && (!outcome_input || workflow_turns::outcome_inputs_supported(&manifest))
            && Self::staged_patches_replayable(connection, run_id, &manifest).await?).then_some(true))
    }

    pub(super) async fn validation_replay_state(connection: &mut DB::Connection, task_id: &str) -> Result<Option<Value>> {
        let row = Self::query("SELECT replay_state FROM dw_update_validation_replay WHERE validation_task_id=$1")
            .bind(task_id).fetch_optional(connection).await?;
        row.as_ref().map(|row| DB::document_row(row, "replay_state")).transpose()
    }

    async fn delete_validation_replay_state(connection: &mut DB::Connection, task_id: &str) -> Result<()> {
        Self::query("DELETE FROM dw_update_validation_replay WHERE validation_task_id=$1")
            .bind(task_id).execute(connection).await?;
        Ok(())
    }

    async fn store_validation_replay_state(
        connection: &mut DB::Connection, task_id: &str, state: &Value, existing: bool,
    ) -> Result<()> {
        let sql = if existing {
            "UPDATE dw_update_validation_replay SET replay_state=$1 WHERE validation_task_id=$2"
        } else {
            "INSERT INTO dw_update_validation_replay(replay_state,validation_task_id) VALUES ($1,$2)"
        };
        Self::query(sql).bind(DB::document(state)).bind(task_id).execute(connection).await?;
        Ok(())
    }

    async fn validation_candidate_replay(
        &self, connection: &mut DB::Connection, worker: &Registration, row: &DB::Row, task: &DB::Row, protocol: &str,
    ) -> Result<Option<ValidationReplay>> {
        if !Self::validator_matches_task(worker, task)? {
            return Ok(None);
        }
        if DB::string(task, "update_name")?.is_empty() {
            return Ok(Some(ValidationReplay::Legacy));
        }
        let run_id = DB::string(task, "workflow_run_id")?;
        if !Self::group_policies_supported(&mut *connection, row, &run_id).await?
            || !Self::condition_resolution_clock_supported(&mut *connection, row, &run_id).await?
        {
            return Ok(None);
        }
        let flag_protocol = protocol == workflow_turns::PROTOCOL_VERSION;
        let flag_fixture = self.workflow_turn_mode.reads_sdk_behavior_flags();
        match self.validation_replay_mode(&mut *connection, row, &run_id, flag_protocol).await? {
            None => Ok(None),
            // An untracked validation has no turn snapshot. Its completion
            // continues to use the legacy lease owner and attempt.
            Some(false) => Ok(Some(ValidationReplay::Legacy)),
            Some(true) => {
                let Some(token) = DB::optional_string(row, "incarnation_token")? else { return Ok(None); };
                let digest = super::worker_sessions::incarnation_digest(&token);
                let task_id = DB::string(task, "id")?;
                let state = Self::validation_replay_state(connection, &task_id).await?;
                if state.as_ref().is_some_and(|state| state["refusals"][&worker.worker_id]["incarnation"] == digest) {
                    return Ok(None);
                }
                let manifest = DB::optional_document_row(row, "capability_manifest")?.unwrap_or(Value::Null);
                let flag_reader = flag_fixture && flag_protocol && super::sdk_behavior_flags::reader_supported(&manifest);
                Ok(Some(ValidationReplay::Snapshot { digest, state, flag_reader }))
            }
        }
    }

    async fn freeze_validation_replay(
        &self, connection: &mut DB::Connection, task_id: &str, run_id: &str, replay: ValidationReplay,
    ) -> Result<bool> {
        let ValidationReplay::Snapshot { digest, state, flag_reader } = replay else {
            return Ok(true);
        };
        let run = Self::query("SELECT status,last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut *connection).await?;
        let cutoff = DB::number(&run, "last_history_sequence")?;
        let requires_flag_reader = self.workflow_turn_mode.reads_sdk_behavior_flags()
            && Self::has_sdk_behavior_activation_through(&mut *connection, run_id, cutoff).await?;
        if requires_flag_reader && !flag_reader {
            return Ok(false);
        }
        let existing = state.is_some();
        let mut state = state.unwrap_or_else(|| json!({}));
        let mut snapshot = json!({"incarnation":digest,"last_history_sequence":cutoff,"run_status":DB::string(&run, "status")?});
        let projection = Self::workflow_turn_projection_through(&mut *connection, run_id, cutoff).await?;
        if requires_flag_reader && projection.turns.is_empty() {
            return Ok(false);
        }
        snapshot["workflow_task_turns"] = json!(projection.turns);
        snapshot["workflow_task_turn_inputs"] = json!(projection.inputs);
        if requires_flag_reader {
            snapshot["sdk_behavior_flags_reader_required"] = json!(true);
        }
        state["snapshot"] = snapshot;
        Self::store_validation_replay_state(connection, task_id, &state, existing).await?;
        Ok(true)
    }

    fn validation_offer_digest(task: &DB::Row) -> Result<[u8; 32]> {
        super::task_offer_seal::authority_digest("validation_eligibility", &(
            DB::string(task, "id")?, DB::string(task, "workflow_run_id")?, DB::string(task, "status")?,
            DB::number(task, "attempt_count")?, DB::optional_string(task, "lease_owner")?,
            DB::optional_instant(task, "lease_expires_at")?, DB::optional_string(task, "compatibility")?,
            DB::optional_string(task, "workflow_definition_fingerprint")?, DB::string(task, "workflow_type")?,
            DB::string(task, "update_name")?, DB::string(task, "input_hash")?,
        ))
    }

    pub(super) async fn peek_validation_offer(
        &self, worker_id: &str, queue: &str, fence: &super::worker_poll_fence::WorkerPollFence,
    ) -> Result<Option<ClaimTarget>> {
        let mut read = self.begin_repeatable_read().await?;
        let row = self.fenced_claim_registration(&mut read, fence, worker_id).await?
            .ok_or_else(super::worker_poll_fence::stale_claim)?;
        if DB::string(&row, "task_queue")? != queue {
            return Err(refuse(StatusCode::CONFLICT, "task_queue_mismatch"));
        }
        let worker = self.registration(&row)?;
        if worker.fresh && worker.capable {
            for task in self.validation_claim_candidates(&mut read, queue, now(), worker.protected_signals, None).await? {
                if self.validation_candidate_replay(&mut read, &worker, &row, &task, super::WORKER_PROTOCOL_VERSION).await?.is_none()
                {
                    continue;
                }
                let observed = DB::number(&task, "attempt_count")?;
                if observed.checked_add(1).is_some() {
                    let task_id = DB::string(&task, "id")?;
                    let eligibility_digest = Some(Self::validation_offer_digest(&task)?);
                    read.commit().await?;
                    return Ok(Some(ClaimTarget { task_id, kind: "update_validation", observed_attempt: Some(observed), eligibility_digest }));
                }
            }
        }
        read.commit().await?;
        Ok(None)
    }

    /// `claim` inside the caller's transaction, which commits it.
    async fn claim_update_validation_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        worker_id: &str,
        task_queue: &str,
        protocol: &str,
    ) -> Result<Option<ValidationClaim>> {
        if tx.claim_only.as_ref().is_some_and(|target| target.kind != "update_validation") {
            return Ok(None);
        }
        let registration = if self.workflow_turn_mode.negotiates() {
            Self::query(super::worker_poll_fence::FENCE_REGISTRATION)
                .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&mut **tx).await?
        } else {
            Self::query("SELECT * FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2")
                .bind(worker_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
        };
        let Some(row) = registration else {
            return Ok(None);
        };
        let worker = self.registration(&row)?;
        if !worker.fresh || !worker.capable {
            return Ok(None);
        }
        let at = now();
        let target = tx.claim_only.clone();
        let tasks = self.validation_claim_candidates(tx, task_queue, at, worker.protected_signals,
            target.as_ref().map(|scope| scope.task_id.as_str())).await?;
        // Server #1598 (W3): a strict worker is offered only a validation
        // whose history and arguments it can read as Avro JSON.
        let Ok(strict) = self.strict_workflow_claim(DB::optional_document_row(&row, "capabilities")?.as_ref()) else {
            return Ok(None);
        };
        for task in tasks {
            let Some(replay) = self.validation_candidate_replay(tx, &worker, &row, &task, protocol).await? else {
                continue;
            };
            if strict.is_some() {
                let run_id = DB::string(&task, "workflow_run_id")?;
                let run = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                    .bind(&run_id).fetch_one(&mut **tx).await?;
                let through = DB::number(&run, "last_history_sequence")?;
                let decline = match self.strict_history_reason(&mut **tx, &run_id, through).await? {
                    Some(decline) => Some(decline),
                    None => self.strict_arguments_reason(super::avro_json_strict_workflow::stored_arguments(&DB::string(&task, "arguments")?)).await,
                };
                if let Some(decline) = decline {
                    if let Some(config) = &self.strict_workflow {
                        config.declines().record(decline);
                    }
                    continue;
                }
            }
            let attempt = DB::number(&task, "attempt_count")?;
            if let Some(observed) = target.as_ref().and_then(|target| target.observed_attempt)
                && observed != attempt
            {
                return Ok(None);
            }
            if let Some(expected) = target.as_ref().and_then(|value| value.eligibility_digest)
                && Self::validation_offer_digest(&task)? != expected
            {
                return Ok(None);
            }
            let task_id = DB::string(&task, "id")?;
            let run_id = DB::string(&task, "workflow_run_id")?;
            if !self.freeze_validation_replay(tx, &task_id, &run_id, replay).await? {
                continue;
            }
            let attempt = attempt.saturating_add(1);
            let lease_expires = at + chrono::Duration::seconds(timeouts().1);
            let expires = if DB::string(&task, "update_name")?.is_empty() {
                DB::optional_instant(&task, "created_at")?
                    .map_or(at, |created| created + chrono::Duration::seconds(timeouts().0))
                    .min(lease_expires)
            } else {
                lease_expires
            };
            Self::query("UPDATE workflow_update_validation_tasks SET status='leased',attempt_count=$1,lease_owner=$2,lease_expires_at=$3,updated_at=$4 WHERE id=$5")
                .bind(attempt).bind(&worker.worker_id)
                .bind(DB::bind_time(expires))
                .bind(DB::bind_time(at)).bind(&task_id)
                .execute(&mut **tx)
                .await?;
            return Ok(Some(ValidationClaim { task_id, attempt, expires }));
        }
        Ok(None)
    }

    pub(super) async fn claim_validation_offer_in(
        &self, tx: &mut Transaction<'_, DB>, worker_id: &str, task_queue: &str,
    ) -> Result<Option<Value>> {
        let Some(claim) = self.claim_update_validation_in(tx, worker_id, task_queue, super::WORKER_PROTOCOL_VERSION).await? else {
            return Ok(None);
        };
        self.update_validation_payload_in(tx, &claim.task_id, claim.attempt, self.workflow_turn_mode.negotiates()).await.map(Some)
    }

    #[cfg(test)]
    pub(super) async fn qualify_exact_update_validation_claim(&self) {
        use super::task_delivery_receipts::{Acceptance, OfferClaim, OfferScope, OpenedOffer};

        let keys = super::task_offer_key_usage::fixture_ring(&[("fixture-key", 7)]);
        let window = self.reserve_task_offer_issuance(&keys).await.unwrap();
        let config = super::QueryTaskConfig::default();
        let queue = "scoped-validator";
        let workflow = "scoped-validation-workflow";
        let arguments = crate::codec::ValueCodec::new().unwrap()
            .encode(&crate::codec::Value::Array(vec![])).unwrap();
        let registration = self.register(json!({"worker_id":queue,"task_queue":queue,"runtime":"php",
            "supported_workflow_types":[workflow],"supported_activity_types":[],
            "capabilities":[CAPABILITY, "task_delivery_offers"],
            "workflow_command_contracts":{(workflow):{"update_validators":["validate"]}}}),
            &config, Some("1.20")).await.unwrap();
        let started = self.start(json!({"workflow_id":workflow,"workflow_type":workflow,"task_queue":queue,
            "input":{"codec":"avro","blob":arguments}}), Default::default(), None, None).await.unwrap();
        let run = started["run_id"].as_str().unwrap();
        let at = now();
        let (first, selected) = (id(), id());
        for (task, created) in [(&first, at - chrono::Duration::seconds(1)), (&selected, at)] {
            Self::query("INSERT INTO workflow_update_validation_tasks(id,idempotency_key,namespace,workflow_instance_id,workflow_run_id,workflow_type,task_queue,update_name,request_id,input_hash,payload_codec,arguments,status,attempt_count,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'validate',$8,$9,'avro',$10,'pending',0,$11,$12)")
                .bind(task).bind(task).bind(self.namespace.as_ref()).bind(workflow).bind(run).bind(workflow).bind(queue)
                .bind(task).bind("a".repeat(64)).bind(&arguments).bind(DB::bind_time(created)).bind(DB::bind_time(created))
                .execute(&self.pool).await.unwrap();
        }
        let super::worker_poll_fence::PollAdmission::Fenced(fence) = self.admit_worker_poll(queue, queue).await.unwrap()
        else { panic!("the validator must have an active registration"); };
        let offer = self.peek_validation_offer(queue, queue, &fence).await.unwrap().unwrap();
        assert_eq!((offer.task_id.as_str(), offer.kind, offer.observed_attempt), (first.as_str(), "update_validation", Some(0)));
        let scope = OfferScope { worker_id: queue, queue, endpoint: "workflow", request_id: "mixed",
            kinds: &["workflow", "update_validation"] };
        let body = json!({"worker_id":queue,"task_queue":queue,"poll_request_id":"mixed"});
        let claim = OfferClaim { scope: &scope, fence: &fence, body: &body, protocol: "1.20",
            history_page: None, query_config: &config };
        let mut offered = OpenedOffer {
            target: ClaimTarget { task_id: selected.clone(), kind: "update_validation", observed_attempt: Some(1), eligibility_digest: None },
            registration_digest: super::worker_sessions::incarnation_digest(registration["registration_token"].as_str().unwrap()),
            key_id: "fixture-key".to_owned(), packet_digest: [1; 32], expires_at_ms: at.timestamp_millis() + 10_000,
        };
        assert!(matches!(self.accept_task_offer(&offered, &claim).await.unwrap(), Acceptance::Unclaimable));
        offered.target.observed_attempt = Some(0);
        offered.packet_digest = [2; 32];
        let Acceptance::Claimed(task) = self.accept_task_offer(&offered, &claim).await.unwrap()
        else { panic!("exactly the selected validation task must be leased"); };
        let Acceptance::Replayed(replay) = self.accept_task_offer(&offered, &claim).await.unwrap()
        else { panic!("the same validation receipt must replay"); };
        assert_eq!(replay, task);
        assert_eq!(task["update_validation_task_id"], selected.as_str());
        assert_eq!(task["update_validation_attempt"], 1);
        assert_eq!(task["task_kind"], "update_validation");
        assert!(task["history_events"].is_array());

        let mut competing = offered.clone();
        competing.target = self.peek_execution_offer(queue, queue, "workflow", "1.20", &fence)
            .await.unwrap().unwrap();
        competing.packet_digest = [3; 32];
        assert!(matches!(self.accept_task_offer(&competing, &claim).await.unwrap(), Acceptance::ConflictingOffer));
        let untouched_workflow = Self::query("SELECT status,attempt_count FROM workflow_tasks WHERE id=$1")
            .bind(&competing.target.task_id).fetch_one(&self.pool).await.unwrap();
        assert_eq!(DB::string(&untouched_workflow, "status").unwrap(), "ready");
        assert_eq!(DB::number(&untouched_workflow, "attempt_count").unwrap(), 0);
        Self::query("UPDATE workflow_update_validation_tasks SET status='timed_out' WHERE id=$1")
            .bind(&selected).execute(&self.pool).await.unwrap();
        assert!(matches!(self.accept_task_offer(&offered, &claim).await.unwrap(), Acceptance::LeaseEnded));
        let untouched = Self::query("SELECT status,attempt_count,lease_owner FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(&first).fetch_one(&self.pool).await.unwrap();
        assert_eq!(DB::string(&untouched, "status").unwrap(), "pending");
        assert_eq!(DB::number(&untouched, "attempt_count").unwrap(), 0);
        assert!(DB::optional_string(&untouched, "lease_owner").unwrap().is_none());

        let scope = OfferScope { worker_id: queue, queue, endpoint: "update_validation", request_id: "validation-signed",
            kinds: &["update_validation"] };
        let body = json!({"worker_id":queue,"task_queue":queue,"poll_request_id":"validation-signed",
            "registration_token":registration["registration_token"],"timeout_seconds":0});
        let claim = OfferClaim { scope: &scope, body: &body, ..claim };
        let stale = self.issue_task_offer(&claim, &keys, &window).await.unwrap().unwrap();
        assert_eq!(stale.target.task_id, first);
        Self::query("UPDATE workflow_update_validation_tasks SET input_hash=$1 WHERE id=$2")
            .bind("b".repeat(64)).bind(&first).execute(&self.pool).await.unwrap();
        assert!(matches!(self.accept_sealed_task_offer(&claim, &keys, &stale.token).await.unwrap(),
            Acceptance::Unclaimable));
        let fresh = self.issue_task_offer(&claim, &keys, &window).await.unwrap().unwrap();
        let Acceptance::Claimed(task) = self.accept_sealed_task_offer(&claim, &keys, &fresh.token).await.unwrap()
        else { panic!("the signed offer must lease the current validation task"); };
        assert_eq!(task["update_validation_task_id"], first);
        assert_eq!(task["update_validation_attempt"], 1);
    }

    /// `taskPayload` without the separate export used by the legacy route.
    pub(super) async fn update_validation_payload(&self, task_id: &str, attempt: i64) -> Result<Value> {
        let projected = self.workflow_turn_mode.negotiates();
        if projected {
            let mut tx = self.begin_repeatable_read().await?;
            let task = self.update_validation_payload_in(&mut tx, task_id, attempt, projected).await?;
            tx.commit().await?;
            return Ok(task);
        }
        self.update_validation_payload_in(&mut *self.pool.acquire().await?, task_id, attempt, projected).await
    }

    async fn update_validation_payload_in(
        &self, connection: &mut DB::Connection, task_id: &str, attempt: i64, projected: bool,
    ) -> Result<Value> {
        let task = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(task_id)
            .fetch_one(&mut *connection)
            .await?;
        if projected && (DB::number(&task, "attempt_count")? != attempt || DB::string(&task, "status")? != "leased") {
            return Err(refuse(StatusCode::CONFLICT, "stale_update_validation_completion"));
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        if DB::string(&task, "update_name")?.is_empty() {
            let contract = DB::document_row(&task, "command_context")?;
            return Ok(json!({"task_kind":"update_validation","update_validation_task_id":task_id,
                "update_validation_attempt":DB::number(&task, "attempt_count")?,
                "workflow_id":DB::string(&task, "workflow_instance_id")?,"run_id":run_id,
                "namespace":DB::string(&task, "namespace")?,"workflow_type":DB::string(&task, "workflow_type")?,
                "task_queue":DB::string(&task, "task_queue")?,"payload_codec":"avro",
                "signal_name":contract["name"],"protected_signal":{"contract":contract},
                "signal_arguments":wire(&DB::string(&task, "arguments")?),
                "lease_owner":DB::optional_string(&task, "lease_owner")?,
                "lease_expires_at":super::task_queues::json_time(DB::optional_instant(&task, "lease_expires_at")?)}));
        }
        let state = if projected { Self::validation_replay_state(&mut *connection, task_id).await? } else { None };
        let snapshot = state.as_ref().map(|state| &state["snapshot"]).filter(|snapshot| snapshot.is_object());
        let history_cut = snapshot.and_then(|snapshot| snapshot["last_history_sequence"].as_i64());
        // .github#215: the key is always present; null means no proved start.
        let mut payload = json!({"replay_clock":null});
        if let Some(run) = Self::query("SELECT id,workflow_instance_id,started_at,workflow_class,arguments,status,last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(&run_id)
            .fetch_optional(&mut *connection)
            .await?
        {
            // `workflowReplayPayload`: the whole history, unpaged, through the
            // sequence the payload names. Each event names the task's
            // namespace, as on a workflow task (Server #1920).
            let through = match history_cut {
                Some(cut) => cut,
                None => DB::optional_number(&run, "last_history_sequence")?.unwrap_or(0),
            };
            let namespace = DB::string(&task, "namespace")?;
            let mut history = Vec::new();
            let mut after = 0;
            loop {
                let (page, next) =
                    Self::task_history_page_through(connection, &run_id, after, 1000, through, Some(&namespace)).await?;
                after = page.last().and_then(|event| event["sequence"].as_i64()).unwrap_or(after);
                history.extend(page);
                if next.is_none() {
                    break;
                }
            }
            // A consumed signal's late `workflow_sequence`, once this history
            // holds its application, as a query's (Server #1922).
            Self::with_applied_signal_sequences(connection, &run_id, &mut history).await?;
            if let Some(owner) = DB::optional_string(&task, "lease_owner")? {
                Self::without_workflow_condition_hashes(connection, &run_id, super::workflow_import_conditions::Reader::Worker(&owner), &mut history).await?;
            }
            payload = json!({"workflow_class":DB::optional_string(&run, "workflow_class")?,
                "workflow_arguments":DB::optional_string(&run, "arguments")?.as_deref().map(wire),
                "run_status":DB::string(&run, "status")?,
                "last_history_sequence":through,
                "history_events":history});
            if let Some(snapshot) = snapshot {
                for field in ["run_status", "workflow_task_turns", "workflow_task_turn_inputs"] {
                    if let Some(value) = snapshot.get(field) {
                        payload[field] = value.clone();
                    }
                }
            }
            // .github#215: the run's entry instant, as its workflow tasks carry it.
            payload["replay_clock"] = Self::replay_clock(&mut *connection, &run).await?.unwrap_or(Value::Null);
        }
        let arguments = DB::string(&task, "arguments")?;
        if super::updates::protected_update_arguments(&arguments) {
            let started = Self::started_payload(connection, &run_id).await?;
            let bound = if super::update_contracts::captured(&started) { None }
                else { Self::bound_contract(connection, &run_id).await? };
            let contract = super::update_contracts::effective(&started, bound.as_ref());
            let name = DB::string(&task, "update_name")?;
            let parameters = contract["declared_update_contracts"].as_array()
                .and_then(|contracts| contracts.iter().find(|entry| entry["name"] == name));
            // An imported run's contract names no validators. The workers do,
            // and one that disagrees with the answer refuses the task.
            let require_validator = match contract["declared_update_validators"].as_array() {
                Some(_) => string_list(&contract["declared_update_validators"]).iter().any(|validator| validator == &name),
                None => match Self::query("SELECT queue,workflow_type,compatibility,import_source FROM workflow_runs WHERE id=$1")
                    .bind(&run_id).fetch_optional(&mut *connection).await?
                {
                    Some(run) if super::workflow_import::imported::<DB>(&run)? => {
                        self.worker_declares_validator(&mut *connection, &run, &name).await?.unwrap_or(true)
                    }
                    _ => false,
                },
            };
            payload["protected_update"] = json!({"contract":parameters,"require_validator":require_validator});
            payload["namespace"] = json!(DB::string(&task, "namespace")?);
        }
        let fields = json!({"task_kind":"update_validation","update_validation_task_id":task_id,"update_id":task_id,
            "update_validation_attempt":DB::number(&task, "attempt_count")?,
            "workflow_id":DB::string(&task, "workflow_instance_id")?,"run_id":run_id,
            "workflow_type":DB::string(&task, "workflow_type")?,"compatibility":DB::optional_string(&task, "compatibility")?,
            "update_name":DB::string(&task, "update_name")?,"update_arguments":wire(&arguments),
            "payload_codec":DB::string(&task, "payload_codec")?,"task_queue":DB::string(&task, "task_queue")?,
            "lease_owner":DB::optional_string(&task, "lease_owner")?,
            "lease_expires_at":super::task_queues::json_time(DB::optional_instant(&task, "lease_expires_at")?)});
        payload.as_object_mut().expect("payload").extend(fields.as_object().expect("fields").clone());
        Ok(payload)
    }

    /// `guardCompletion`, then `approve` or `reject`.
    pub(super) async fn complete_update_validation(&self, task_id: &str, body: &Value, failure: Option<&Value>) -> Result<(StatusCode, Value)> {
        let owner = text(body, "lease_owner")?;
        let attempt = super::laravel_validation::integer(&body["update_validation_attempt"])
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"))?;
        let patch_release = failure.is_some_and(|failure| failure["reason"] == UNSUPPORTED_PATCH);
        let negotiated = self.workflow_turn_mode.negotiates();
        if patch_release && !negotiated {
            return Err(refuse(StatusCode::CONFLICT, "staged_workflow_patches_not_negotiated"));
        }
        let report = patch_release.then(|| workflow_turns::unsupported_patch_report(body)).transpose()?;
        let mut tx = self.begin().await?;
        let task = Self::query("SELECT * FROM workflow_update_validation_tasks WHERE id=$1")
            .bind(task_id)
            .fetch_optional(&mut *tx)
            .await?
            .filter(|task| DB::string(task, "namespace").ok().as_deref() == Some(self.namespace.as_ref()));
        let refusal = |reason: &str, message: &str, status: StatusCode, current: Option<i64>| {
            let mut body = json!({"update_validation_task_id":task_id,"update_id":task_id});
            if let Some(current) = current {
                body["update_validation_attempt"] = json!(current);
            }
            body["outcome"] = json!("rejected");
            body["reason"] = json!(reason);
            body["error"] = json!(message);
            body["status"] = json!(status.as_u16());
            Ok((status, body))
        };
        let Some(task) = task else {
            tx.commit().await?;
            return refusal("update_validation_task_not_found", "Update validation task not found.", StatusCode::NOT_FOUND, None);
        };
        let status = DB::string(&task, "status")?;
        let current = DB::number(&task, "attempt_count")?;
        let lease_owner = DB::optional_string(&task, "lease_owner")?;
        let signal = DB::string(&task, "update_name")?.is_empty();
        let replay = if negotiated { Self::validation_replay_state(&mut tx, task_id).await? } else { None };
        let snapshot = replay.as_ref().map(|state| &state["snapshot"]).filter(|snapshot| snapshot.is_object());
        let released = || json!({"update_validation_task_id":task_id,"update_id":task_id,
            "update_validation_attempt":attempt,"outcome":"released","recorded":true,"reason":UNSUPPORTED_PATCH,"status":200});
        let lost = || refuse(StatusCode::CONFLICT, "worker_registration_lost_authority");
        let registration = if report.is_some() || snapshot.is_some() {
            let row = Self::query(super::worker_poll_fence::FENCE_REGISTRATION)
                .bind(self.namespace.as_ref()).bind(owner).fetch_optional(&mut *tx).await?.ok_or_else(lost)?;
            let token = DB::optional_string(&row, "incarnation_token")?.ok_or_else(lost)?;
            if !self.registration(&row)?.fresh || !body["registration_token"].as_str()
                .is_some_and(|supplied| super::constant_time::eq_str(&token, supplied))
            {
                return Err(lost());
            }
            Some(super::worker_sessions::incarnation_digest(&token))
        } else { None };
        let release = report.map(|(change_id, version, _)| {
            json!({"incarnation":registration,"attempt":attempt,"change_id":change_id,"recorded_version":version})
        });
        if status == "pending" && current == attempt && release.as_ref().is_some_and(|receipt| {
            replay.as_ref().is_some_and(|state| &state["refusals"][owner] == receipt)
        }) {
            return Ok((StatusCode::OK, released()));
        }
        let guard = if TERMINAL.contains(&status.as_str()) {
            Some(if current != attempt || lease_owner.as_deref() != Some(owner) {
                ("stale_update_validation_completion", "Update validation completion belongs to a stale delivery attempt.")
            } else {
                ("duplicate_update_validation_completion", "The update validation task already has a terminal result.")
            })
        } else if status != "leased" {
            Some(("update_validation_task_not_leased", "Update validation task is not leased."))
        } else if lease_owner.as_deref() != Some(owner) {
            Some(("update_validation_lease_owner_mismatch", "Update validation lease is owned by another worker."))
        } else if current != attempt {
            Some(("stale_update_validation_completion", "Update validation completion belongs to a stale delivery attempt."))
        } else if DB::optional_instant(&task, "lease_expires_at")?.is_none_or(|expires| expires <= now())
            || signal && DB::optional_instant(&task, "created_at")?.is_none_or(|created| {
                created + chrono::Duration::seconds(timeouts().0) <= now()
            }) {
            Some(("update_validation_lease_expired", "Update validation task lease has expired."))
        } else {
            let worker = Self::query("SELECT * FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
                .bind(self.namespace.as_ref())
                .bind(owner)
                .fetch_optional(&mut *tx)
                .await?;
            let protected = super::updates::protected_update_arguments(&DB::string(&task, "arguments")?);
            let fresh = match worker {
                Some(worker) => {
                    let worker = self.registration(&worker)?;
                    worker.fresh && (!(protected || signal) || worker.capable && Self::validator_matches_task(&worker, &task)?)
                }
                None => false,
            };
            (!fresh).then_some(("update_validator_worker_lost", "The validator worker is no longer active."))
        };
        if let Some((reason, message)) = guard {
            tx.commit().await?;
            return refusal(reason, message, StatusCode::CONFLICT, Some(current));
        }
        Self::verify_lease_credential(&mut tx, self.namespace.as_ref(), owner, body).await?;
        if let Some(snapshot) = snapshot
            && snapshot["incarnation"].as_str() != registration.as_deref()
        {
            return Err(lost());
        }
        let at = now();
        if let Some((change_id, version, _)) = report {
            let invalid = || refuse(StatusCode::CONFLICT, "staged_workflow_patch_release_marker_mismatch");
            let cutoff = snapshot.and_then(|snapshot| snapshot["last_history_sequence"].as_i64()).ok_or_else(invalid)?;
            let run_id = DB::string(&task, "workflow_run_id")?;
            if !Self::has_staged_patch_marker(&mut tx, &run_id, cutoff, change_id, version).await? {
                return Err(invalid());
            }
            let mut state = replay.expect("the replay projection was present");
            state["snapshot"] = Value::Null;
            if state["refusals"].is_null() {
                state["refusals"] = json!({});
            }
            state["refusals"][owner] = release.expect("a patch report provides a release receipt");
            Self::store_validation_replay_state(&mut tx, task_id, &state, true).await?;
            Self::query("UPDATE workflow_update_validation_tasks SET status='pending',lease_owner=NULL,lease_expires_at=NULL,updated_at=$1 WHERE id=$2")
                .bind(DB::bind_time(at)).bind(task_id).execute(&mut *tx).await?;
            tx.commit().await?;
            self.wake.notify_waiters();
            return Ok((StatusCode::OK, released()));
        }
        let mut answer = json!({"update_validation_task_id":task_id,"update_id":task_id,"update_validation_attempt":attempt});
        match failure {
            None => {
                Self::query("UPDATE workflow_update_validation_tasks SET status='approved',approved_at=$1,lease_expires_at=NULL,updated_at=$2 WHERE id=$3")
                    .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(task_id)
                    .execute(&mut *tx)
                    .await?;
                answer["outcome"] = json!("approved");
            }
            Some(failure) => {
                let protected = super::updates::protected_update_arguments(&DB::string(&task, "arguments")?);
                let supplied = string_value(&failure["reason"]).unwrap_or(VALIDATOR_REJECTED);
                let (reason, message, failure_type, errors) = if signal {
                    let (reason, message) = match supplied {
                        "invalid_signal_arguments" => ("invalid_signal_arguments", "Protected signal argument validation failed."),
                        _ => ("protected_signal_validation_failed", "Protected signal validation failed."),
                    };
                    (reason, message.to_owned(), None, Value::Object(Map::new()))
                } else if protected {
                    let (reason, message) = match supplied {
                        VALIDATOR_REJECTED => (VALIDATOR_REJECTED, "The protected update validator rejected the request."),
                        "invalid_update_arguments" => ("invalid_update_arguments", "Protected update argument validation failed."),
                        _ => ("update_validation_worker_failed", "Protected update validation failed."),
                    };
                    (reason, message.to_owned(), None, Value::Object(Map::new()))
                } else {
                    let message = string_value(&failure["message"]).map(str::to_owned).unwrap_or_else(|| {
                        if supplied == VALIDATOR_REJECTED { "The update validator rejected the request." } else { "Update validation failed." }.to_owned()
                    });
                    (supplied, message, string_value(&failure["type"]), Value::Object(validation_errors(&failure["validation_errors"])))
                };
                let rejected = reason == VALIDATOR_REJECTED || protected && reason == "invalid_update_arguments"
                    || signal && reason == "invalid_signal_arguments";
                let sql = if rejected {
                    "UPDATE workflow_update_validation_tasks SET status='rejected',rejection_reason=$1,rejection_message=$2,failure_type=$3,validation_errors=$4,rejected_at=$5,failed_at=NULL,lease_expires_at=NULL,updated_at=$6 WHERE id=$7"
                } else {
                    "UPDATE workflow_update_validation_tasks SET status='failed',rejection_reason=$1,rejection_message=$2,failure_type=$3,validation_errors=$4,rejected_at=NULL,failed_at=$5,lease_expires_at=NULL,updated_at=$6 WHERE id=$7"
                };
                Self::query(sql)
                    .bind(reason).bind(message).bind(failure_type)
                    .bind(DB::document(&errors)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(task_id)
                    .execute(&mut *tx)
                    .await?;
                answer["outcome"] = json!(if rejected { "rejected" } else { "failed" });
                answer["reason"] = json!(reason);
            }
        }
        if replay.is_some() {
            Self::delete_validation_replay_state(&mut tx, task_id).await?;
        }
        answer["status"] = json!(200);
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok((StatusCode::OK, answer))
    }
}

/// The rules `pollUpdateValidationTasks` applies.
pub(super) fn poll_rules(body: &Value) -> Result<()> {
    use super::laravel_validation::{Rule, failure_messages, rule_errors};
    let rules: &[(&str, &[Rule])] = &[
        ("worker_id", &[Rule::Required, Rule::String]),
        ("task_queue", &[Rule::Required, Rule::String]),
        ("timeout_seconds", &[Rule::Nullable, Rule::Integer, Rule::Min(0), Rule::Max(60)]),
    ];
    failure_messages(rule_errors(body, rules, |_, _| None)).map_or(Ok(()), Err)
}

/// The rules `approveUpdateValidationTask` and `rejectUpdateValidationTask`
/// apply, nested failure fields named as Laravel names them.
pub(super) fn completion_rules(body: &Value, reject: bool) -> Result<()> {
    use super::laravel_validation::{Rule, failure_messages, rule_errors};
    let mut flat = Map::new();
    let mut rules: Vec<(String, Vec<Rule>)> = vec![
        ("lease_owner".into(), vec![Rule::Required, Rule::String]),
        ("update_validation_attempt".into(), vec![Rule::Required, Rule::Integer, Rule::Min(1)]),
    ];
    for field in ["lease_owner", "update_validation_attempt"] {
        if let Some(value) = body.get(field) {
            flat.insert(field.into(), value.clone());
        }
    }
    if reject {
        if let Some(failure) = body.get("failure") {
            flat.insert("failure".into(), failure.clone());
        }
        rules.push(("failure".into(), vec![Rule::Required, Rule::Array]));
        let failure = body.get("failure").filter(|failure| failure.is_object());
        let nested = |field: &str| failure.and_then(|failure| failure.get(field));
        for (field, field_rules) in [
            ("message", vec![Rule::Required, Rule::String]),
            ("reason", vec![Rule::Nullable, Rule::String]),
            ("type", vec![Rule::Nullable, Rule::String]),
            ("stack_trace", vec![Rule::Nullable, Rule::String]),
            ("validation_errors", vec![Rule::Nullable, Rule::Array]),
        ] {
            let name = format!("failure.{field}");
            if let Some(value) = nested(field) {
                flat.insert(name.clone(), value.clone());
            }
            rules.push((name, field_rules));
        }
        if let Some(errors) = nested("validation_errors").and_then(Value::as_object) {
            for (field, messages) in errors {
                let name = format!("failure.validation_errors.{field}");
                flat.insert(name.clone(), messages.clone());
                rules.push((name.clone(), vec![Rule::Array]));
                for (index, message) in messages.as_array().into_iter().flatten().enumerate() {
                    let item = format!("{name}.{index}");
                    flat.insert(item.clone(), message.clone());
                    rules.push((item, vec![Rule::String]));
                }
            }
        }
    }
    let borrowed: Vec<(&str, &[Rule])> = rules.iter().map(|(field, rules)| (field.as_str(), rules.as_slice())).collect();
    failure_messages(rule_errors(&Value::Object(flat), &borrowed, |_, _| None)).map_or(Ok(()), Err)
}

/// `task_kinds`: `nullable|array|min:1|max:2`, each a distinct `workflow` or
/// `update_validation`. Absent or null means workflow tasks only.
pub(super) fn task_kinds(body: &Value) -> Result<Vec<&'static str>> {
    use super::laravel_validation::{Rule, failure_messages, rule_errors};
    let Some(kinds) = body.get("task_kinds").filter(|kinds| !kinds.is_null()) else {
        return Ok(vec!["workflow"]);
    };
    let mut errors = rule_errors(body, &[("task_kinds", &[Rule::Nullable, Rule::Array, Rule::Min(1), Rule::Max(2)])], |_, _| None);
    let items: Vec<(String, Value)> = match kinds {
        Value::Array(items) => items.iter().enumerate().map(|(index, item)| (index.to_string(), item.clone())).collect(),
        Value::Object(items) => items.iter().map(|(key, item)| (key.clone(), item.clone())).collect(),
        _ => vec![],
    };
    for (key, item) in &items {
        let field = format!("task_kinds.{key}");
        let mut messages = Vec::new();
        if !item.is_string() {
            messages.push(format!("The {field} field must be a string."));
        }
        if items.iter().filter(|(_, other)| other == item).count() > 1 {
            messages.push(format!("The {field} field has a duplicate value."));
        }
        if !matches!(item.as_str(), Some("workflow" | "update_validation")) {
            messages.push(format!("The selected {field} is invalid."));
        }
        errors.push((field, messages));
    }
    if let Some(error) = failure_messages(errors) {
        return Err(error);
    }
    let mut requested = Vec::new();
    for kind in ["workflow", "update_validation"] {
        if items.iter().any(|(_, item)| item == kind) {
            requested.push(kind);
        }
    }
    Ok(requested)
}

/// What one multiplexed probe found: a duplicate's answer, a new lease, or
/// a registration replaced since the poll began.
enum Probe {
    Replayed(Value),
    Leased(Leased),
    Stale,
}

/// A validation lease: the task, its attempt and when the lease ends.
pub(super) struct ValidationClaim {
    pub(super) task_id: String,
    pub(super) attempt: i64,
    expires: chrono::DateTime<chrono::Utc>,
}

enum ValidationReplay {
    Legacy,
    Snapshot { digest: String, state: Option<Value>, flag_reader: bool },
}

/// What a multiplexed poll leased.
pub(super) enum Leased {
    /// A workflow poll's answer, leased or not.
    Workflow(Value),
    /// A validation task's id, leased to the polling worker.
    Validation(String, i64),
}

impl super::poll_liveness::PollAnswer for Leased {
    fn status(&mut self) -> Option<&mut Value> {
        match self {
            Self::Workflow(answer) => answer.get_mut("poll_status"),
            Self::Validation(..) => None,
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
    /// `resolveRegisteredWorker` for a validation poll, then its capability
    /// check. Answers the registration's supported workflow types.
    pub(super) async fn validation_poller(&self, worker_id: &str, task_queue: &str) -> Result<Vec<String>> {
        let Some(row) = Self::query("SELECT * FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2")
            .bind(worker_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&self.pool)
            .await?
        else {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::PRECONDITION_FAILED,
                response: json!({"error":"Worker must be registered before polling. Call POST /worker/register first.",
                    "reason":"worker_not_registered","worker_id":worker_id}),
            });
        };
        let registered = DB::string(&row, "task_queue")?;
        if registered != task_queue {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"error":format!("Worker [{worker_id}] is registered for task queue [{registered}], not [{task_queue}]."),
                    "reason":"task_queue_mismatch","worker_id":worker_id,"registered_task_queue":registered,
                    "requested_task_queue":task_queue}),
            });
        }
        self.refuse_draining_worker(worker_id, task_queue).await?;
        Ok(self.registration(&row)?.workflow_types)
    }

    /// A dedicated validation poll: the registration, its capability, then
    /// the wait for a claim.
    pub(super) async fn update_validation_poll(
        &self, worker_id: &str, task_queue: &str, timeout: u64, protocol: &str,
    ) -> Result<Option<ValidationClaim>> {
        self.validation_poller(worker_id, task_queue).await?;
        if !self.worker_validates(worker_id).await? {
            return Err(not_advertised());
        }
        let fence = if self.workflow_turn_mode.reads_sdk_behavior_flags() {
            let mut admission = self.probe_connection().await?;
            let result = self.admit_worker_poll_on(admission.get(), worker_id, task_queue).await?;
            admission.finish().await;
            match result {
                super::worker_poll_fence::PollAdmission::Fenced(fence) => Some(fence),
                _ => return Ok(None),
            }
        } else {
            None
        };
        self.poll_update_validation(worker_id, task_queue, timeout, protocol, fence.as_ref()).await
    }

    /// A workflow poll that asked for validation tasks: the registration,
    /// a workflow worker, the capability, then both kinds.
    pub(super) async fn multiplexed_poll(
        &self,
        body: &Value,
        kinds: &[&'static str],
        protocol_version: &str,
        pages: super::history_pages::HistoryPages,
        timeout: u64,
        default_wait: u64,
    ) -> Result<Leased> {
        let worker_id = text(body, "worker_id")?;
        let types = self.validation_poller(worker_id, text(body, "task_queue")?).await?;
        if types.is_empty() {
            return Ok(Leased::Workflow(json!({"task":null,"poll_status":"no_workflow_capability"})));
        }
        if !self.worker_validates(worker_id).await? {
            return Err(not_advertised());
        }
        self.poll_task_kinds(body, kinds, protocol_version, pages, timeout, default_wait).await
    }

    /// Whether a claimable validation task waits on this queue.
    async fn validation_waiting(&self, task_queue: &str) -> Result<bool> {
        Ok(Self::query("SELECT id FROM workflow_update_validation_tasks WHERE namespace=$1 AND task_queue=$2 AND (status='pending' OR (status='leased' AND lease_expires_at<=$3)) LIMIT 1")
            .bind(self.namespace.as_ref())
            .bind(task_queue)
            .bind(DB::bind_time(now()))
            .fetch_optional(&self.pool)
            .await?
            .is_some())
    }

    /// `poll`: claim a validation task, waiting up to `timeout` seconds.
    async fn poll_update_validation(
        &self, worker_id: &str, task_queue: &str, timeout: u64, protocol: &str,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
    ) -> Result<Option<ValidationClaim>> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
        let mut pace = super::poll_readiness::ReadPace::new();
        let mut first = true;
        let mut wait_slot = None;
        loop {
            let probe = self.poll_capacity.probe().await;
            let wake = self.wake.notified();
            if (std::mem::take(&mut first) || self.validation_waiting(task_queue).await?)
                && let Some(task_id) = self.claim_update_validation(worker_id, task_queue, protocol, fence).await?
            {
                return Ok(Some(task_id));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            // PHP waits for validation tasks in the query-task pool.
            self.poll_capacity.hold(&mut wait_slot, super::poll_capacity::Pool::QueryTask,
                &self.namespace, task_queue, "update_validation_task")?;
            drop(probe);
            pace.wait(wake, deadline).await;
        }
    }

    /// `WorkflowTaskKindSelector`'s cursor: which kind this queue tries
    /// first. A missing cursor starts at `update_validation`; the row stays
    /// locked to the end of the probe, so concurrent probes take turns.
    async fn lock_task_kind_cursor(&self, tx: &mut Transaction<'_, DB>, task_queue: &str) -> Result<String> {
        let at = now();
        Self::query(DB::TASK_KIND_CURSOR_LOCK)
            .bind(self.namespace.as_ref())
            .bind(task_queue)
            .bind(DB::bind_time(at))
            .bind(DB::bind_time(at))
            .execute(&mut **tx)
            .await?;
        let cursor = Self::query("SELECT next_task_kind FROM workflow_task_poll_cursors WHERE namespace=$1 AND task_queue=$2")
            .bind(self.namespace.as_ref())
            .bind(task_queue)
            .fetch_one(&mut **tx)
            .await?;
        DB::string(&cursor, "next_task_kind")
    }

    pub(super) async fn peek_task_kind_cursor(&self, task_queue: &str) -> Result<String> {
        let cursor = Self::query("SELECT next_task_kind FROM workflow_task_poll_cursors WHERE namespace=$1 AND task_queue=$2")
            .bind(self.namespace.as_ref()).bind(task_queue).fetch_optional(&self.pool).await?;
        cursor.as_ref().map_or_else(|| Ok("update_validation".to_owned()), |row| DB::string(row, "next_task_kind"))
    }

    pub(super) async fn turn_accepted_task_kind(&self, tx: &mut Transaction<'_, DB>, queue: &str, kind: &str) -> Result<()> {
        self.lock_task_kind_cursor(tx, queue).await?;
        self.turn_task_kind(tx, queue, kind).await
    }

    /// After a lease, the queue tries the other kind first.
    async fn turn_task_kind(&self, tx: &mut Transaction<'_, DB>, task_queue: &str, leased: &str) -> Result<()> {
        let next = if leased == "workflow" { "update_validation" } else { "workflow" };
        Self::query("UPDATE workflow_task_poll_cursors SET next_task_kind=$1,updated_at=$2 WHERE namespace=$3 AND task_queue=$4")
            .bind(next).bind(DB::bind_time(now())).bind(self.namespace.as_ref()).bind(task_queue)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// A replayed answer as the route delivers it: a validation lease is
    /// rebuilt from its task, any other answer is returned as cached.
    fn replayed(answer: Value, encoding: Option<&'static str>) -> Result<Leased> {
        if answer["task"]["task_kind"] == "update_validation" {
            let attempt = answer["task"]["update_validation_attempt"].as_i64()
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "stale_update_validation_completion"))?;
            return Ok(Leased::Validation(text(&answer["task"], "update_validation_task_id")?.to_owned(), attempt));
        }
        super::store::replayed_poll(answer, encoding).map(Leased::Workflow)
    }

    /// The answer of a poll that reached its deadline without a task: under
    /// a request ID, a duplicate's lease committed meanwhile replays instead.
    async fn empty_task_kinds_answer(
        &self, request: Option<&WorkflowPollRequest>, body: &Value, encoding: Option<&'static str>,
    ) -> Result<Leased> {
        if let Some(request) = request
            && let Some(lease) = self.remember_empty_workflow_poll(request, body, "empty").await?
        {
            return Self::replayed(lease, encoding);
        }
        Ok(Leased::Workflow(json!({"task":null,"poll_status":"empty","server_capabilities":super::store::capabilities_slot()})))
    }

    /// `WorkflowTaskPoller` with validation tasks requested. A request ID
    /// binds to the normalized kind set and replays its deliverable answer
    /// first. Each probe then runs `WorkflowTaskKindSelector` as one
    /// transaction: replay a duplicate's answer, lock the queue's cursor,
    /// claim the kind it names first and then the other, turn the cursor
    /// after a lease, and record the answer under the request ID. When
    /// neither kind has work, the workflow poll's answer stands, unless a
    /// duplicate leased under the request ID after the last probe: that
    /// lease replays.
    pub(super) async fn poll_task_kinds(
        &self,
        body: &Value,
        kinds: &[&'static str],
        protocol_version: &str,
        pages: super::history_pages::HistoryPages,
        timeout: u64,
        default_wait: u64,
    ) -> Result<Leased> {
        let worker_id = text(body, "worker_id")?.to_owned();
        let task_queue = text(body, "task_queue")?.to_owned();
        let encoding = super::history_pages::requested(body)?;
        let page = pages.poll(super::history_pages::requested_size(body)?, encoding);
        // `WorkerPollFence`, as for a workflow poll. Admission reads share
        // one budgeted probe connection (Server #1355).
        let mut admission = self.probe_connection().await?;
        let fence = match self.admit_worker_poll_on(admission.get(), &worker_id, &task_queue).await? {
            super::worker_poll_fence::PollAdmission::Stale => return Ok(Leased::Workflow(super::worker_poll_fence::stale_answer())),
            super::worker_poll_fence::PollAdmission::Fenced(fence) => Some(fence),
            super::worker_poll_fence::PollAdmission::Unregistered => None,
        };
        let request = match super::workflow_poll_requests::request_id(body) {
            Some(id) => Some(self.workflow_poll_request_on(admission.get(), &worker_id, &task_queue, id,
                body.get("poll_request_id").and_then(Value::as_str), default_wait, kinds).await?),
            None => None,
        };
        admission.finish().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
        let mut pace = super::poll_readiness::ReadPace::new();
        let mut first = true;
        let mut wait_slot = None;
        loop {
            let probe = self.poll_capacity.probe().await;
            let wake = self.wake.notified();
            let first_probe = std::mem::take(&mut first);
            let current = match &fence {
                _ if first_probe && request.is_some() => true,
                Some(fence) => {
                    // A later probe that cannot get a read slot by the poll's
                    // deadline answers as at its deadline (Server #1355).
                    let Some(mut reads) = self.probe_reads(first_probe, deadline).await? else {
                        return self.empty_task_kinds_answer(request.as_ref(), body, encoding).await;
                    };
                    let holds = self.worker_poll_fence_holds(reads.get(), fence, &worker_id).await;
                    reads.finish().await;
                    holds?
                }
                None => true,
            };
            let probed = if current {
                self.probe_task_kinds(body, kinds, protocol_version, page, request.as_ref(), fence.as_ref(), first_probe,
                    deadline + super::store::POLL_CLAIM_MARGIN).await?
            } else {
                Some(Probe::Stale)
            };
            match probed {
                Some(Probe::Stale) => {
                    if let Some(request) = &request
                        && let Some(lease) = self.remember_empty_workflow_poll(request, body, super::worker_poll_fence::STALE).await?
                    {
                        return Self::replayed(lease, encoding);
                    }
                    return Ok(Leased::Workflow(super::worker_poll_fence::stale_answer()));
                }
                Some(Probe::Replayed(answer)) => return Self::replayed(answer, encoding),
                Some(Probe::Leased(Leased::Workflow(mut answer))) => {
                    super::history_pages::compress(&mut answer["task"], encoding)?;
                    return Ok(Leased::Workflow(answer));
                }
                Some(Probe::Leased(validation)) => return Ok(validation),
                None => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return self.empty_task_kinds_answer(request.as_ref(), body, encoding).await;
            }
            // A workflow poll that also takes validation tasks waits in the
            // worker pool, as a workflow poll does.
            self.poll_capacity.hold(&mut wait_slot, super::poll_capacity::Pool::Worker,
                &self.namespace, &task_queue, "workflow_task")?;
            drop(probe);
            pace.wait(wake, deadline).await;
        }
    }

    /// One probe of every requested kind, as one transaction.
    #[allow(clippy::too_many_arguments)]
    async fn probe_task_kinds(
        &self,
        body: &Value,
        kinds: &[&'static str],
        protocol_version: &str,
        page: Option<i64>,
        request: Option<&WorkflowPollRequest>,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        first: bool,
        until: tokio::time::Instant,
    ) -> Result<Option<Probe>> {
        // Every probe is a transition; a budgeted background one, so it never
        // holds the connection held polls leave free (Server #1355).
        let (queued, mut connection) = self.queue_budgeted_transition(Some(until)).await?;
        let probed = self.probe_task_kinds_on(connection.get(), queued, body, kinds, protocol_version, page, request, fence, first).await;
        connection.finish().await;
        probed
    }

    #[allow(clippy::too_many_arguments)]
    async fn probe_task_kinds_on(
        &self,
        connection: &mut DB::Connection,
        queued: super::store::TransitionPermit,
        body: &Value,
        kinds: &[&'static str],
        protocol_version: &str,
        page: Option<i64>,
        request: Option<&WorkflowPollRequest>,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        first: bool,
    ) -> Result<Option<Probe>> {
        let mut tx = self.begin_on(connection, queued).await?;
        #[cfg(debug_assertions)]
        if let Some(request) = request {
            super::poll_pauses::stop_at(&request.id, super::poll_pauses::PollPoint::Claiming).await;
        }
        if first && let Some(request) = request
            && let Some(answer) = self.replay_workflow_poll_in(&mut tx, request, text(body, "worker_id")?, text(body, "task_queue")?).await?
        {
            tx.commit().await?;
            return Ok(Some(Probe::Replayed(answer)));
        }
        let saved = tx.poll_savepoint().await?;
        let probed = match self.probe_task_kinds_in(&mut tx, body, kinds, protocol_version, page, request, fence).await {
            Ok(probed) => {
                tx.release_poll_claim().await?;
                Ok(probed)
            }
            Err(error) => {
                tx.rollback_poll_claim(saved).await?;
                Err(error)
            }
        };
        tx.commit().await?;
        probed
    }

    async fn probe_task_kinds_in(
        &self,
        tx: &mut super::transaction::Transaction<'_, DB>,
        body: &Value,
        kinds: &[&'static str],
        protocol_version: &str,
        page: Option<i64>,
        request: Option<&WorkflowPollRequest>,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
    ) -> Result<Option<Probe>> {
        let worker_id = text(body, "worker_id")?;
        let task_queue = text(body, "task_queue")?;
        let mut registration = None;
        if let Some(fence) = fence {
            if kinds.contains(&"workflow") {
                registration = self.fenced_claim_registration(tx,fence,worker_id).await?;
                if registration.is_none() { return Ok(Some(Probe::Stale)); }
            } else if !self.worker_poll_fence_holds_in(tx,fence,worker_id).await? {
                return Ok(Some(Probe::Stale));
            }
        }
        // A concurrent duplicate may have leased since this poll began: the
        // binding row, locked first, makes it wait for that one's answer.
        if let Some(request) = request
            && !request.replayed_in(tx)
        {
            let cached = Self::bind_workflow_poll(tx, request).await?;
            if let Some(answer) = self.deliverable_workflow_lease(tx, request, worker_id, task_queue, cached).await? {
                return Ok(Some(Probe::Replayed(answer)));
            }
        }
        let multiplexed = kinds.len() > 1;
        let first = if multiplexed { self.lock_task_kind_cursor(tx, task_queue).await? } else { kinds[0].to_owned() };
        let mut order = kinds.to_vec();
        order.sort_by_key(|kind| *kind != first);
        for kind in order {
            let leased = if kind == "workflow" {
                self.claim_with_registration(tx, body, "workflow", protocol_version, page, request, registration.take()).await?.map(|task| {
                    Leased::Workflow(json!({"task":task,"poll_status":"leased","server_capabilities":super::store::capabilities_slot()}))
                })
            } else if let Some(claim) = self.claim_update_validation_in(tx, worker_id, task_queue, protocol_version).await? {
                if let Some(request) = request {
                    let delivered = json!({"task_kind":"update_validation","update_validation_task_id":claim.task_id,
                        "update_validation_attempt":claim.attempt,"lease_expires_at":super::cooperative::timestamp(claim.expires)});
                    Self::remember_workflow_poll(tx, request, &json!({"task":delivered,"poll_status":"leased"})).await?;
                }
                Some(Leased::Validation(claim.task_id, claim.attempt))
            } else {
                None
            };
            if let Some(leased) = leased {
                if multiplexed {
                    self.turn_task_kind(tx, task_queue, kind).await?;
                }
                return Ok(Some(Probe::Leased(leased)));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sdk_surface_is_validator_capable() {
        // PHP SDK 3.32.0 (sdk-php#487) and Rust SDK 4.25.0 (sdk-rust#322) expose validators.
        assert_eq!(capability()["sdk_surfaces"], json!({"sdk-python":"validator_capable",
            "sdk-php":"validator_capable","sdk-rust":"validator_capable"}));
    }

    #[test]
    fn validation_errors_keep_non_empty_string_messages() {
        let errors = validation_errors(&json!({"v":["too small", "", 3],"w":"not a list","x":[]}));
        assert_eq!(Value::Object(errors), json!({"v":["too small"]}));
        let listed = validation_errors(&json!([["first"]]));
        assert_eq!(Value::Object(listed), json!({"0":["first"]}));
    }

    #[test]
    fn broker_failures_mark_only_validator_rejections_rejected() {
        let rejected = broker_failure("w", "r", "u", VALIDATOR_REJECTED, "no", Map::new(), "t", false);
        assert_eq!(rejected["update_status"], "rejected");
        assert_eq!(rejected["outcome"], "rejected_invalid_arguments");
        let failed = broker_failure("w", "r", "u", "validator_error", "no", Map::new(), "t", false);
        assert!(failed.get("update_status").is_none());
        assert_eq!(failed["outcome"], "update_validation_failed");
        assert_eq!(failed["approved"], false);
    }

    #[test]
    fn an_update_skips_validation_only_when_every_worker_states_its_validators() {
        let worker = |contract: Value| Registration {
            worker_id: "w".into(), fresh: true, capable: true, protected: false, protected_signals: false,
            workflow_types: vec!["t".into()], contracts: json!({"t":contract}), build_id: None, fingerprints: Value::Null,
        };
        let ask = |contracts: &[Value]| {
            let workers: Vec<_> = contracts.iter().cloned().map(worker).collect();
            validator_declared(&workers, "t", "release").map_err(|(reason, ..)| reason)
        };
        let validated = json!({"updates":["release"],"update_validators":["release"]});
        let plain = json!({"updates":["release"],"update_validators":[]});
        let silent = json!({"updates":["release"]});
        let other = json!({"updates":["other"]});
        assert_eq!(ask(&[validated.clone()]), Ok(true));
        assert_eq!(ask(&[plain.clone()]), Ok(false));
        assert_eq!(ask(&[plain.clone(), other.clone()]), Ok(false));
        // One worker with the validator decides, whatever its peers say.
        assert_eq!(ask(&[plain.clone(), silent.clone(), validated]), Ok(true));
        // A worker that does not say leaves no answer, even beside one that does.
        for unknown in [silent, Value::Null, json!({}), json!({"updates":["release"],"update_validators":null})] {
            assert_eq!(ask(&[unknown.clone()]), Err("update_validator_contract_missing"));
            assert_eq!(ask(&[plain.clone(), unknown]), Err("update_validator_contract_missing"));
        }
        assert_eq!(ask(&[other]), Err("update_validator_worker_incompatible"));
        assert_eq!(ask(&[]), Err("update_validator_worker_incompatible"));
    }

    #[test]
    fn registrations_serve_only_runs_their_contract_validates() {
        let worker = Registration {
            worker_id: "w".into(),
            fresh: true,
            capable: true,
            protected: false,
            protected_signals: false,
            workflow_types: vec!["t".into()],
            contracts: json!({"t":{"update_validators":["check"]}}),
            build_id: Some("b1".into()),
            fingerprints: json!({"t":"sha256:f"}),
        };
        assert!(worker.serves("t", "check", None, None, false));
        assert!(worker.serves("t", "check", Some("b1"), Some("sha256:f"), false));
        assert!(!worker.serves("t", "other", None, None, false));
        assert!(!worker.serves("u", "check", None, None, false));
        assert!(!worker.serves("t", "check", Some("b2"), None, false));
        assert!(!worker.serves("t", "check", None, Some("sha256:g"), false));
    }
}
