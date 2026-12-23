//! Durable updates admitted at a quiescent wait, with original request receipts.
//! Concurrent queued control routing and validator tasks are not qualified.
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    envelope, refuse,
    store::{PreparedControlArguments, Store, id, now, validate_arguments},
    text, wire,
};
use super::laravel_validation::{Rule, failure_messages, rule_errors};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// The intact frame is used for pre-accept validation. After admission the
/// original reference, when present, keeps that frame in durable history.
pub(super) enum PreparedUpdate {
    Plain(PreparedControlArguments),
    Protected { frame: String, stored: Option<String> },
}

pub(super) type UpdateExternalClaim = (crate::external_payload::Reference, String);

/// How long a registration's heartbeat keeps it eligible for an update's
/// task.
pub(super) const UPDATE_WORKER_TTL_SECONDS: i64 = 60;

pub(super) fn protected_update_arguments(arguments: &str) -> bool {
    arguments.starts_with(super::external_resolution::STORED_PREFIX)
        || crate::codec::protected_prefix(arguments.as_bytes())
}

const PROTECTED_UPDATE_FAILURE_TYPES: [&str; 1] = ["update_argument_decode_failed"];

/// Server #1811: the history an update task was delivered, as the run's last
/// history sequence when the task was leased. Kept in the task's claim.
pub(super) const CLAIM_HISTORY_CUT: &str = "workflow_update_claim_history_sequence";
/// Server #1811: an update completion refused because a wait resolved after
/// the history its task was delivered, as `update_queued_behind_signal` is
/// refused for an earlier signal.
pub(super) const QUEUED_BEHIND_WAKE: &str = "update_queued_behind_wake";
/// The wait resolutions other writers recorded after a claim's history cut.
/// The event types are `CooperativeCancellationDelivery::RESOLUTION_TYPES`.
pub(super) const RESOLUTION_AFTER_CUT_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND (workflow_task_id IS NULL OR workflow_task_id<>$3) AND event_type IN ('ActivityCompleted','ActivityFailed','ActivityCancelled','ActivityTimedOut','TimerFired','TimerCancelled','ConditionWaitSatisfied','ConditionWaitTimedOut','SignalApplied','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled','SelectionResolved','SelectionOperationCancelled') ORDER BY sequence";

/// Server #1875: a signal task's completion refused because a selection
/// resolved after the history the task was delivered. Its worker applied
/// the signal to a member of a selection another member had already won.
pub(super) const SIGNAL_BEHIND_SELECTION: &str = "signal_queued_behind_selection";
/// The selection resolutions other writers recorded after a claim's history
/// cut: a child or child group wins without a workflow task.
const SELECTION_AFTER_CUT_SQL: &str = "SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND (workflow_task_id IS NULL OR workflow_task_id<>$3) AND event_type='SelectionResolved' ORDER BY sequence";

/// The task runs an update's handler and doesn't advance the workflow.
pub(super) fn carries_update(payload: &Value) -> bool {
    payload["resume_source_kind"] == "workflow_update"
}

fn protected_update_failure_type(exception_type: Option<&str>) -> Option<&str> {
    exception_type.filter(|kind| PROTECTED_UPDATE_FAILURE_TYPES.contains(kind))
}

impl PreparedUpdate {
    fn frame(&self) -> &str {
        match self {
            Self::Plain(plain) => &plain.arguments,
            Self::Protected { frame, .. } => frame,
        }
    }

    fn arguments(&self) -> &str {
        match self {
            Self::Protected { stored: Some(stored), .. } => stored,
            _ => self.frame(),
        }
    }

    fn command(&self) -> &str {
        match self {
            Self::Plain(plain) => &plain.command,
            _ => self.arguments(),
        }
    }

    fn plain_values(&self) -> Option<&[crate::codec::Value]> {
        match self {
            Self::Plain(plain) => Some(&plain.values),
            _ => None,
        }
    }

    pub(super) fn digest(&self, name: &str, run: Option<&str>) -> String {
        match self.plain_values() {
            Some(values) => super::command_intent::digest("update", name, values, run),
            None => super::command_intent::protected_digest(
                "update", name, &[&super::command_intent::payload_identity(self.frame())], run,
            ),
        }
    }
}

/// What `rejectUpdateCommand` records for one refused update.
struct UpdateRejection<'a, R> {
    workflow_id: &'a str,
    instance: &'a R,
    run: &'a R,
    name: &'a str,
    prepared: &'a PreparedUpdate,
    intent: Option<&'a str>,
    request_id: Option<&'a str>,
    context: Option<Value>,
    reason: &'static str,
    outcome: Option<&'static str>,
    validation_errors: Value,
    /// A structural ceiling keeps no arguments and records its limit.
    exceeded: Option<super::memo_limits::Exceeded>,
    /// A validated update's rejection keeps its validation task's id.
    update_id: Option<String>,
}

/// A validator's approval of one update on one run.
pub(super) struct Approval {
    task_id: String,
    run_id: String,
    input_hash: String,
}

/// One update admission's inputs, as `admit_update` prepares them from its
/// request.
pub(super) struct UpdateAdmission<'a> {
    pub(super) workflow_id: &'a str,
    pub(super) selected_run: Option<&'a str>,
    pub(super) name: &'a str,
    pub(super) prepared: &'a PreparedUpdate,
    /// The command context recorded on the update's command.
    pub(super) context: Option<&'a Value>,
    pub(super) codec: Arc<Semaphore>,
    pub(super) limits: super::memo_limits::StructuralLimits,
    pub(super) external: Option<&'a UpdateExternalClaim>,
    pub(super) approval: Option<&'a Approval>,
    pub(super) bridge: Option<&'a super::bridge_adapters::BridgeKey<'a>>,
    pub(super) trace_parent: Option<&'a str>,
    /// The caller's command key, whose receipt answers a retry.
    pub(super) key: Option<&'a str>,
    pub(super) request_id: Option<&'a str>,
    /// The key's intent digest.
    pub(super) digest: Option<&'a str>,
    pub(super) wait_for: &'a str,
}

/// What an update admission decided under the transition lock.
pub(super) enum UpdateAdmitted {
    /// An answer given with nothing to commit.
    Answer(StatusCode, Value),
    /// The update's validator decides first, outside the transaction.
    Validate(ValidationNeeded),
    /// A durable rejection, written in the transaction.
    Rejected { update_id: String, outcome: Option<&'static str> },
    /// The admitted update, or the receipt its key or bridge identity holds.
    Accepted { update_id: String, retained: bool, intent_verified: bool },
}

/// The run a validated update's validation task is for.
pub(super) struct ValidationNeeded {
    run_id: String,
    workflow_type: String,
    queue: Option<String>,
    compatibility: Option<String>,
    fingerprint: Option<String>,
}

/// The request's own `wait_timeout_seconds`, as PHP echoes it.
fn request_body_timeout(body: &Value) -> Value {
    body.get("wait_timeout_seconds").cloned().unwrap_or(Value::Null)
}

/// A validation answer as the control plane sends it: the requester and the
/// update contract, with the wait the request asked for.
fn validation_response(mut body: Value, wait_for: &str, context: Option<&Value>, name: &str) -> Value {
    if body.get("wait_for").is_none() {
        body["wait_for"] = json!(wait_for);
    }
    if let Some(principal) = context.and_then(principal) {
        body["principal"] = principal;
    }
    super::control_plane::Operation::Update(name).response(body)
}

/// `principalPayload`: the requester's non-empty type, id and label.
fn principal(context: &Value) -> Option<Value> {
    let principal: serde_json::Map<String, Value> = ["type", "id", "label"]
        .iter()
        .filter_map(|field| {
            context["principal"][*field].as_str().filter(|value| !value.trim().is_empty())
                .map(|value| ((*field).to_owned(), json!(value)))
        })
        .collect();
    (!principal.is_empty()).then_some(Value::Object(principal))
}

/// `DefaultWorkflowControlPlane::updateStatus` for a rejected update.
fn rejection_status(outcome: &str) -> StatusCode {
    match outcome {
        "rejected_unknown_update" => StatusCode::NOT_FOUND,
        "rejected_invalid_arguments" => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::CONFLICT,
    }
}

/// `WorkflowStub::normalizePositionalCommandArguments` errors for an update
/// whose contract native can check: required, null and type messages, then
/// any extra arguments.
fn update_argument_errors(contract: &Value, name: &str, values: &[crate::codec::Value]) -> Value {
    use crate::codec::Value as Payload;
    let parameters = contract["declared_update_contracts"]
        .as_array()
        .and_then(|contracts| contracts.iter().find(|contract| contract["name"] == name))
        .and_then(|contract| contract["parameters"].as_array())
        .cloned()
        .unwrap_or_default();
    let mut errors = serde_json::Map::new();
    let mut push = |label: &str, message: String| {
        if let Some(messages) = errors
            .entry(label.to_owned())
            .or_insert_with(|| json!([]))
            .as_array_mut()
        {
            messages.push(json!(message));
        }
    };
    let check = |parameter: &Value, value: &Payload| -> Option<String> {
        let label = parameter["name"].as_str().unwrap_or("argument");
        if matches!(value, Payload::Null) {
            let allows_null = parameter["allows_null"]
                .as_bool()
                .unwrap_or(parameter["type"].is_null() || parameter["type"] == "");
            return (!allows_null).then(|| format!("The {label} argument cannot be null."));
        }
        let kind = parameter["type"].as_str().map(str::trim).unwrap_or_default();
        let valid = match kind {
            "" | "mixed" => true,
            "array" => matches!(value, Payload::Array(_) | Payload::Map(_)),
            "int" => matches!(value, Payload::Long(_)),
            "float" => matches!(value, Payload::Double(_) | Payload::Long(_)),
            "bool" => matches!(value, Payload::Boolean(_)),
            "string" => matches!(value, Payload::String(_)),
            _ => true,
        };
        (!valid).then(|| format!("The {label} argument must be of type {kind}."))
    };
    let mut consumed = 0;
    for parameter in &parameters {
        let label = parameter["name"].as_str().unwrap_or("argument");
        if parameter["variadic"] == true {
            while let Some(value) = values.get(consumed) {
                if let Some(message) = check(parameter, value) {
                    push(label, message);
                }
                consumed += 1;
            }
            continue;
        }
        if let Some(value) = values.get(consumed) {
            if let Some(message) = check(parameter, value) {
                push(label, message);
            }
            consumed += 1;
        } else if parameter["required"] == true {
            push(label, format!("The {label} argument is required."));
        }
    }
    if consumed < values.len() {
        push("arguments", format!("Too many arguments were provided for update [{name}]."));
    }
    Value::Object(errors)
}
// An update reads only its own workflow's command (Server #765).
const UPDATE_ROW: &str = "SELECT u.*,c.workflow_type,c.message_sequence,c.context AS command_context FROM workflow_updates u JOIN workflow_commands c ON c.id=u.workflow_command_id AND c.workflow_instance_id=u.workflow_instance_id WHERE u.id=$1";
// A read names the update's workflow, in the caller's namespace.
const SCOPED_UPDATE_ROW: &str = "SELECT u.id,u.workflow_run_id FROM workflow_updates u JOIN workflow_instances i ON i.id=u.workflow_instance_id WHERE u.id=$1 AND u.workflow_instance_id=$2 AND i.namespace=$3";

#[derive(Clone, Copy)]
enum UpdateLookup {
    AdmissionOwnership,
    AdmissionRun,
    StartContract,
    Inventory,
    HistoryAppend,
    TaskEnqueue,
    ReceiptRead,
}

impl UpdateLookup {
    fn label(self) -> &'static str {
        match self {
            Self::AdmissionOwnership => "admission_ownership",
            Self::AdmissionRun => "admission_run",
            Self::StartContract => "start_contract",
            Self::Inventory => "inventory",
            Self::HistoryAppend => "history_append",
            Self::TaskEnqueue => "task_enqueue",
            Self::ReceiptRead => "receipt_read",
        }
    }
}

fn update_lookup_diagnostic(error: &RuntimeError, lookup: UpdateLookup) -> Option<Value> {
    matches!(error, RuntimeError::Database(sqlx::Error::RowNotFound))
        .then(|| json!({"event":"runtime_update_lookup_missing","lookup":lookup.label()}))
}

fn at_update_lookup(error: RuntimeError, lookup: UpdateLookup) -> RuntimeError {
    if let Some(diagnostic) = update_lookup_diagnostic(&error, lookup) {
        // A closed label inventory identifies the lookup without SQL, IDs,
        // error text or inputs. Keep the original error and HTTP behavior.
        eprintln!("{diagnostic}");
    }
    error
}

// Match PHP trim(), including NUL and vertical tab, without stripping Unicode
// whitespace from an exception's identity or message.
fn php_string(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(|value| value.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b']))
        .filter(|value| !value.is_empty())
}

pub(super) struct UpdateFailure<'a> {
    pub(super) update_id: &'a str,
    message: &'a str,
    exception_class: Option<&'a str>,
    exception_type: Option<&'a str>,
    non_retryable: bool,
    category: &'static str,
}

pub(super) fn update_failure(command: &Value) -> Result<UpdateFailure<'_>> {
    // PHP normalizes the recognized failure fields and ignores extra fields.
    // In particular, an unrelated result cannot turn a failure into success.
    let update_id = php_string(&command["update_id"])
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_update_failure"))?;
    let message = php_string(&command["message"])
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_update_failure"))?;
    let exception_class = php_string(&command["exception_class"]);
    let exception_type = php_string(&command["exception_type"]);
    // Unknown external class names are not PHP inheritance declarations. Keep
    // the original name while applying the published portable message rules.
    let category = super::failure_commands::category(exception_class.unwrap_or_default(), message);
    let non_retryable = command["non_retryable"]
        .as_bool()
        .unwrap_or_else(|| super::failure_commands::default_non_retryable(exception_class.unwrap_or_default()));
    Ok(UpdateFailure {
        update_id,
        message,
        exception_class,
        exception_type,
        non_retryable,
        category,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_lookup_diagnostics_have_only_closed_labels() {
        let lookups = [
            UpdateLookup::AdmissionOwnership,
            UpdateLookup::AdmissionRun,
            UpdateLookup::StartContract,
            UpdateLookup::Inventory,
            UpdateLookup::HistoryAppend,
            UpdateLookup::TaskEnqueue,
            UpdateLookup::ReceiptRead,
        ];
        let expected = [
            "admission_ownership",
            "admission_run",
            "start_contract",
            "inventory",
            "history_append",
            "task_enqueue",
            "receipt_read",
        ];
        for (lookup, label) in lookups.into_iter().zip(expected) {
            assert_eq!(
                update_lookup_diagnostic(&RuntimeError::Database(sqlx::Error::RowNotFound), lookup),
                Some(json!({"event":"runtime_update_lookup_missing","lookup":label}))
            );
        }
    }

    #[test]
    fn unrelated_errors_and_refusals_have_no_lookup_diagnostic() {
        for error in [
            RuntimeError::Database(sqlx::Error::Protocol(
                "SYNTHETIC_PRIVATE_SQL_PAYLOAD_AUTH".into(),
            )),
            RuntimeError::Database(sqlx::Error::ColumnNotFound(
                "SYNTHETIC_PRIVATE_COLUMN".into(),
            )),
            RuntimeError::Database(sqlx::Error::PoolTimedOut),
            refuse(StatusCode::NOT_FOUND, "instance_not_found"),
        ] {
            assert!(update_lookup_diagnostic(&error, UpdateLookup::ReceiptRead).is_none());
        }
    }

    #[tokio::test]
    async fn lookup_annotation_preserves_the_original_http_response() {
        use axum::response::IntoResponse;
        let original = RuntimeError::Database(sqlx::Error::RowNotFound).into_response();
        let annotated = at_update_lookup(
            RuntimeError::Database(sqlx::Error::RowNotFound),
            UpdateLookup::ReceiptRead,
        )
        .into_response();
        assert_eq!(original.status(), annotated.status());
        assert_eq!(original.headers(), annotated.headers());
        assert_eq!(
            axum::body::to_bytes(original.into_body(), 256)
                .await
                .unwrap(),
            axum::body::to_bytes(annotated.into_body(), 256)
                .await
                .unwrap()
        );
    }

    #[test]
    fn failure_commands_keep_php_normalization_and_classification() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/Fixtures/Normalization/update-failure-commands.json"
        ))
        .unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let failure = update_failure(&case["command"]).unwrap();
            assert_eq!(
                json!({"update_id":failure.update_id,"message":failure.message,
                "exception_class":failure.exception_class,"exception_type":failure.exception_type,
                "non_retryable":failure.non_retryable,"category":failure.category}),
                case["expected"]
            );
        }
        for command in fixture["rejected"].as_array().unwrap() {
            assert!(update_failure(command).is_err());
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
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn update_workflow(
        &self,
        workflow_id: &str,
        selected_run: Option<&str>,
        name: &str,
        body: Value,
        prepared: PreparedUpdate,
        context: Option<Value>,
        codec: Arc<Semaphore>,
        limits: super::memo_limits::StructuralLimits,
        external: Option<&UpdateExternalClaim>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        self.admit_update(workflow_id, selected_run, name, body, prepared, context, codec, limits, external, None, bridge, trace_parent)
            .await
    }

    /// One update admission. A validator's approval admits the update under
    /// the validation task's id, once its run is still the current run.
    #[allow(clippy::too_many_arguments)]
    async fn admit_update(
        &self,
        workflow_id: &str,
        selected_run: Option<&str>,
        name: &str,
        body: Value,
        prepared: PreparedUpdate,
        context: Option<Value>,
        codec: Arc<Semaphore>,
        limits: super::memo_limits::StructuralLimits,
        external: Option<&UpdateExternalClaim>,
        approval: Option<Approval>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        // PHP's update_name column holds 255 bytes, one fewer than its
        // validation allows; native refuses what it cannot store.
        if name.trim().is_empty() || name.len() > 255 {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_update_name",
            ));
        }
        // `WorkflowController::update`'s rules, on the trimmed request.
        let request = super::laravel_validation::request_fields(body.clone());
        let rules: &[(&str, &[Rule])] = &[
            ("request_id", &[Rule::Nullable, Rule::String, Rule::Max(255),
                Rule::Pattern(super::command_requests::unreserved_request_id)]),
            ("wait_for", &[Rule::Nullable, Rule::String, Rule::In(&["accepted", "completed"])]),
            ("wait_timeout_seconds", &[Rule::Nullable, Rule::Integer, Rule::Min(1),
                Rule::Max(super::command_requests::UPDATE_WAIT_TIMEOUT_SECONDS_MAX)]),
        ];
        if let Some(error) = failure_messages(rule_errors(&request, rules, |_, _| None)) {
            return Err(error);
        }
        // A bridge update's request id is its bridge identity, which no
        // caller may send.
        let request_id = bridge.map(|key| key.identity.as_str()).or_else(|| request["request_id"].as_str());
        let key = if bridge.is_none() { super::command_intent::caller_key(&request) } else { None };
        let protected = prepared.plain_values().is_none();
        let digest = key.map(|_| prepared.digest(name, selected_run));
        if protected && key.is_none() {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "update_validation_request_id_required"));
        }
        // PHP waits for acceptance unless the request asks for completion.
        let wait_for = request["wait_for"].as_str().unwrap_or("accepted");
        let timeout = super::laravel_validation::integer(&request["wait_timeout_seconds"]);
        let mut tx = self
            .begin()
            .await
            .map_err(|error| at_update_lookup(error, UpdateLookup::AdmissionOwnership))?;
        let admission = UpdateAdmission { workflow_id, selected_run, name, prepared: &prepared, context: context.as_ref(),
            codec: codec.clone(), limits, external, approval: approval.as_ref(), bridge, trace_parent, key, request_id,
            digest: digest.as_deref(), wait_for };
        let (update_id, retained, intent_verified) = match self.admit_update_in(&mut tx, &admission).await? {
            UpdateAdmitted::Answer(status, answer) => return Ok((status, answer)),
            UpdateAdmitted::Accepted { update_id, retained, intent_verified } => (update_id, retained, intent_verified),
            UpdateAdmitted::Rejected { update_id, outcome } => {
                tx.commit().await?;
                let update = Self::query(UPDATE_ROW)
                    .bind(&update_id)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|error| at_update_lookup(error.into(), UpdateLookup::ReceiptRead))?;
                return Ok((
                    rejection_status(outcome.unwrap_or_default()),
                    // A rejected completion wait reports the timeout it
                    // would have used, as `attemptUpdateWithArguments` does.
                    self.rejected_result(
                        codec,
                        &update,
                        wait_for,
                        (wait_for == "completed").then_some(timeout.unwrap_or(self.update_wait_seconds)),
                    )
                    .await?,
                ));
            }
            UpdateAdmitted::Validate(needed) => {
                // The caller waits for the validator without a transaction.
                drop(tx);
                let request_id = request_id.expect("a validated update has a request id");
                let request = super::update_validation::ValidationRequest {
                    workflow_id,
                    run_id: &needed.run_id,
                    workflow_type: &needed.workflow_type,
                    task_queue: needed.queue.as_deref().unwrap_or("default"),
                    compatibility: needed.compatibility.as_deref(),
                    fingerprint: needed.fingerprint.as_deref(),
                    name,
                    request_id,
                    arguments: prepared.frame(),
                    protected,
                    signal_contract: None,
                    context: context.as_ref(),
                };
                let run_id = needed.run_id.clone();
                return match self.validate_command(&request).await? {
                    super::update_validation::Validation::Approved { task_id, input_hash } => {
                        let mut context = context.clone();
                        if let Some(context) = context.as_mut().filter(|context| context["server"]["metadata"].is_object()) {
                            context["server"]["metadata"]["update_validation_task_id"] = json!(task_id);
                            context["server"]["metadata"]["update_validation_input_hash"] = json!(input_hash);
                        }
                        let approval = Approval { task_id, run_id, input_hash };
                        Box::pin(self.admit_update(workflow_id, selected_run, name, body, prepared, context, codec,
                            limits, external, Some(approval), bridge, trace_parent))
                            .await
                    }
                    super::update_validation::Validation::Rejected { failure, validation_errors } => {
                        let timeout = super::laravel_validation::integer(&request_body_timeout(&body));
                        self.record_validator_rejection(workflow_id, &run_id, name, &prepared, request_id,
                            context.clone(), codec, failure, validation_errors, wait_for, timeout,
                            if protected { digest.as_deref() } else { None }, if protected { external } else { None })
                            .await
                    }
                    super::update_validation::Validation::Failed(status, failure) => {
                        Ok((status, validation_response(failure, wait_for, context.as_ref(), name)))
                    }
                    // The run closed before the validator decided (#1817):
                    // admit the update again, as a fresh one. A closed run
                    // rejects it as any update sent to a closed run.
                    super::update_validation::Validation::RunClosed => {
                        Box::pin(self.admit_update(workflow_id, selected_run, name, body, prepared, context, codec,
                            limits, external, None, bridge, trace_parent))
                            .await
                    }
                };
            }
        };
        // A completion wait owns neither the transaction nor a pool connection.
        tx.commit().await?;
        self.wake.notify_waiters();
        let (status, mut response) = self.wait_update(&update_id, wait_for, timeout, codec).await?;
        if let Some(key) = key {
            response["request_id"] = json!(key);
            response["retained"] = json!(retained);
            response["intent_verified"] = json!(intent_verified);
        }
        Ok((status, response))
    }

    /// One update's admission under the transition lock, in `tx`: the
    /// instance, a key's or bridge identity's receipt, the run gate, the
    /// contract, then a durable rejection or the accepted update. Nothing is
    /// committed here. A service call's update (Server #1746) is admitted
    /// this way inside its caller's transaction.
    pub(super) async fn admit_update_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        admission: &UpdateAdmission<'_>,
    ) -> Result<UpdateAdmitted> {
        let UpdateAdmission { workflow_id, selected_run, name, prepared, context, ref codec, limits, external, approval,
            bridge, trace_parent, key, request_id, digest, wait_for } = *admission;
        let codec = codec.clone();
        let protected = prepared.plain_values().is_none();
        let instance = Self::query("SELECT current_run_id,last_message_sequence FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let run_id = DB::string(&instance, "current_run_id")?;
        // Server #934: a caller key's receipt is found before any run gate, so
        // a retry after the run closed or continued as new gets its original
        // answer. A different intent under the key is refused unwritten.
        let keyed = match key {
            Some(key) => Self::retained_command(tx, workflow_id, "update", key).await?,
            None => None,
        };
        // A retained answer must not acquire the retry's payload reference.
        if !protected && keyed.is_none()
            && let Some((reference, uri)) = external
        {
            self.claim_external_in(tx, reference, uri).await?;
        }
        if protected && matches!(keyed, Some((_, None))) {
            return Err(super::command_intent::ambiguous_key(workflow_id));
        }
        if let (Some((command, retained)), Some(digest)) = (&keyed, digest)
            && super::command_intent::compare(retained.as_deref(), digest) == super::command_intent::Intent::Different
        {
            return Err(super::command_intent::conflict(workflow_id, "update", &DB::string(command, "id")?,
                DB::optional_string(command, "outcome")?.as_deref(),
                vec![if selected_run.is_some() { "target_or_arguments" } else { "arguments" }]));
        }
        if let Some((command, None)) = &keyed
            && let Some(selected) = selected_run
            && selected != DB::string(command, "workflow_run_id")?
        {
            return Err(super::command_intent::conflict(workflow_id, "update", &DB::string(command, "id")?,
                DB::optional_string(command, "outcome")?.as_deref(), vec!["target"]));
        }
        if keyed.is_none() && selected_run.is_some_and(|selected| selected != run_id) {
            return Err(refuse(
                StatusCode::CONFLICT,
                "historical_run_command_rejected",
            ));
        }
        if let Some(approval) = approval
            && approval.run_id != run_id
        {
            let (status, failure) = super::update_validation::stale_failure(workflow_id, &approval.run_id, name, &approval.task_id,
                "The workflow advanced to a different run before validation could be committed.");
            return Ok(UpdateAdmitted::Answer(status, validation_response(failure, wait_for, context, name)));
        }
        let existing = if let Some((command, _)) = &keyed {
            Self::query("SELECT u.id,u.update_name,u.workflow_run_id,c.context FROM workflow_updates u JOIN workflow_commands c ON c.id=u.workflow_command_id AND c.workflow_instance_id=u.workflow_instance_id WHERE c.id=$1")
                .bind(DB::string(command, "id")?).fetch_optional(&mut **tx).await?
        } else if let Some(request_id) = request_id.filter(|_| bridge.is_some()) {
            Self::query("SELECT u.id,u.update_name,u.workflow_run_id,c.context FROM workflow_updates u JOIN workflow_commands c ON c.id=u.workflow_command_id AND c.workflow_instance_id=u.workflow_instance_id WHERE c.workflow_instance_id=$1 AND c.command_type='update' AND c.request_id=$2")
                .bind(workflow_id).bind(request_id).fetch_optional(&mut **tx).await?
        } else {
            None
        };
        // An update under a bridge identity, accepted or rejected, is this
        // bridge command's only when it records the same adapter, action,
        // raw key and target; anything else fails closed before its receipt
        // is answered or replayed.
        if let (Some(key), Some(existing)) = (bridge, &existing) {
            key.verify(DB::optional_document_row(existing, "context")?.as_ref())?;
        }
        // A bridge update already accepted is answered, under the transition
        // lock, as the bridge's duplicate. A rejected one keeps the ordinary
        // receipt below, as PHP replays it.
        if let Some(key) = bridge
            && let Some(run) = Self::bridge_receipt(tx, workflow_id, "update", key).await?
        {
            return Ok(UpdateAdmitted::Answer(StatusCode::OK, json!({"workflow_id":workflow_id,"run_id":run,"outcome":"deduped_existing_command"})));
        }
        let update_id = if let Some(existing) = existing {
            // Look up the original receipt before validating changed arguments
            // or admitting another mutation. No result or event is rewritten.
            // A caller key's verified intent already matched above, across
            // runs; a receipt from before intent digests must keep its name.
            // A bridge key keeps its own run binding.
            let keyed_receipt = keyed.is_some();
            if keyed_receipt && DB::string(&existing, "update_name")? != name {
                let (command, _) = keyed.as_ref().expect("keyed receipt");
                return Err(super::command_intent::conflict(workflow_id, "update", &DB::string(command, "id")?,
                    DB::optional_string(command, "outcome")?.as_deref(), vec!["name"]));
            }
            if !keyed_receipt && (DB::string(&existing, "update_name")? != name
                || DB::string(&existing, "workflow_run_id")? != run_id)
            {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    "unsupported_update_request_retargeting",
                ));
            }
            DB::string(&existing, "id")?
        } else {
            let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
                .bind(&run_id)
                .fetch_one(&mut **tx)
                .await
                .map_err(|error| at_update_lookup(error.into(), UpdateLookup::AdmissionRun))?;
            let active = matches!(
                DB::string(&run, "status")?.as_str(),
                "pending" | "running" | "waiting"
            );
            // A closed run's update is rejected durably, as in PHP. A live
            // run keeps the cancellation deadline fence.
            if active {
                Self::active_run(tx, &run_id)
                    .await
                    .map_err(|error| at_update_lookup(error, UpdateLookup::AdmissionRun))?;
            }
            let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
                .bind(&run_id).fetch_one(&mut **tx).await
                .map_err(|error| at_update_lookup(error.into(), UpdateLookup::StartContract))?;
            let started = DB::document_row(&started, "payload")?;
            // Server #962: a run whose start captured no update contract
            // admits updates under the one it bound at its first accepted
            // workflow task. Until then a live run's update waits, retryably,
            // and nothing is recorded.
            let bound = if super::update_contracts::captured(&started) {
                None
            } else {
                Self::bound_contract(&mut **tx, &run_id).await?
            };
            if active && !super::update_contracts::captured(&started) && bound.is_none() {
                return Err(super::RuntimeError::Protocol {
                    status: StatusCode::CONFLICT,
                    response: json!({"workflow_id":workflow_id,"run_id":run_id,"update_name":name,
                        "reason":super::update_contracts::PENDING,"retryable":true,
                        "message":"The workflow run has not bound an update contract yet. Retry after a worker completes its first workflow task."}),
                });
            }
            let contract = super::update_contracts::effective(&started, bound.as_ref());
            let declared = contract["declared_updates"]
                .as_array()
                .is_some_and(|names| names.iter().any(|value| value == name));
            if let Some(approval) = approval
                && (!active || !declared || !Self::approved_validation(tx, &approval.task_id, &run_id, &approval.input_hash).await?)
            {
                let message = if active && declared {
                    "The validator approval no longer matches this update admission attempt."
                } else {
                    "The validated update could not be committed to the current workflow run."
                };
                let (status, failure) = super::update_validation::stale_failure(workflow_id, &run_id, name, &approval.task_id, message);
                return Ok(UpdateAdmitted::Answer(status, validation_response(failure, wait_for, context, name)));
            }
            // `ValidatedExternalWorkflowUpdateAdmission::preAdmissionValidation`:
            // a live run's declared update on a durable contract checks its
            // validator declaration before anything is recorded.
            let payload_limit = super::memo_limits::Exceeded::payload(limits.payload_bytes, prepared.frame());
            let imported = super::workflow_import::imported::<DB>(&run)?;
            if active && declared && approval.is_none()
                && (protected && payload_limit.is_none()
                    || !protected && (imported || super::update_validation::durable_contract(&contract)))
            {
                // Workflow's contract never says which updates have a
                // validator, so an imported run asks the workers that serve
                // it now (Server #2037).
                let has_validator = match contract.get("declared_update_validators").filter(|validators| !imported || validators.is_array()) {
                    Some(validators) => Ok(super::query_route::strings(validators).iter().any(|validator| validator == name)),
                    None if imported => {
                        self.worker_declares_validator(&mut **tx, &run, name).await?
                    }
                    None => Err(("update_validator_contract_missing",
                        "The durable workflow contract does not state whether this update has a validator.", false)),
                };
                let has_validator = match has_validator {
                    Ok(has_validator) => has_validator,
                    Err((reason, message, retryable)) => {
                        let failure = super::update_validation::admission_failure(workflow_id, &run_id, name,
                            reason, message, retryable, None);
                        return Ok(UpdateAdmitted::Answer(StatusCode::CONFLICT, validation_response(failure, wait_for, context, name)));
                    }
                };
                if protected || has_validator {
                    if let Some(values) = prepared.plain_values() {
                        match validate_arguments(&contract, "declared_update_contracts", name, values,
                            "unsupported_update_contract", "invalid_update_arguments")
                        {
                            Ok(()) => {}
                            Err(super::RuntimeError::Refused { reason: "invalid_update_arguments", .. }) => {
                                let failure = super::update_validation::admission_failure(workflow_id, &run_id, name,
                                    "invalid_update_arguments", &format!("Workflow update [{name}] argument validation failed."),
                                    false, Some(update_argument_errors(&contract, name, values)));
                                return Ok(UpdateAdmitted::Answer(StatusCode::UNPROCESSABLE_ENTITY, validation_response(failure, wait_for, context, name)));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    if request_id.is_none() {
                        let failure = super::update_validation::admission_failure(workflow_id, &run_id, name,
                            "update_validation_request_id_required",
                            "Updates with declared validators require request_id so validation and application remain idempotent across retries.",
                            true, None);
                        return Ok(UpdateAdmitted::Answer(StatusCode::UNPROCESSABLE_ENTITY, validation_response(failure, wait_for, context, name)));
                    }
                    // The caller waits for the validator without a transaction.
                    return Ok(UpdateAdmitted::Validate(ValidationNeeded {
                        queue: DB::optional_string(&run, "queue")?.filter(|queue| !queue.trim().is_empty()),
                        compatibility: DB::optional_string(&run, "compatibility")?.filter(|build| !build.is_empty()),
                        fingerprint: super::definition_routing::worker_fingerprint(&contract).map(str::to_owned),
                        workflow_type: DB::string(&run, "workflow_type")?,
                        run_id,
                    }));
                }
            }
            // `WorkflowStub::submitUpdate`'s order: a closed run, an unknown
            // update, then invalid arguments. Each records a rejection.
            let mut rejection = if !active {
                Some(("run_not_active", Some("rejected_not_active"), json!([])))
            } else if !declared {
                Some(("unknown_update", Some("rejected_unknown_update"), json!([])))
            } else if let Some(values) = prepared.plain_values() {
                match validate_arguments(
                    &contract,
                    "declared_update_contracts",
                    name,
                    values,
                    "unsupported_update_contract",
                    "invalid_update_arguments",
                ) {
                    Ok(()) => None,
                    Err(super::RuntimeError::Refused {
                        reason: "invalid_update_arguments",
                        ..
                    }) => Some((
                        "invalid_update_arguments",
                        Some("rejected_invalid_arguments"),
                        update_argument_errors(&contract, name, values),
                    )),
                    Err(error) => return Err(error),
                }
            } else {
                None
            };
            // `guardPendingUpdates`, then `guardPayloadSize` on the
            // serialized arguments: an admissible update over a structural
            // ceiling is rejected durably with the limit's message.
            let mut exceeded = None;
            if rejection.is_some() {
                if protected {
                    exceeded = payload_limit;
                }
            } else {
                if limits.pending_updates.is_some() {
                    let pending = Self::scalar("SELECT COUNT(*) FROM workflow_updates WHERE workflow_run_id=$1 AND status='accepted'")
                        .bind(&run_id).fetch_one(&mut **tx).await
                        .map_err(|error| at_update_lookup(error.into(), UpdateLookup::Inventory))?;
                    exceeded = super::memo_limits::Exceeded::pending_updates(limits.pending_updates, pending);
                }
                if exceeded.is_none() {
                    exceeded = payload_limit;
                }
                if let Some(exceeded) = &exceeded {
                    rejection = Some(("structural_limit_exceeded", None, json!({"arguments":[exceeded.message]})));
                }
            }
            if protected && exceeded.is_none()
                && let Some((reference, uri)) = external
            {
                self.claim_external_in(tx, reference, uri).await?;
            }
            if let Some((reason, outcome, validation_errors)) = rejection {
                let update_id = Self::reject_update(
                    tx,
                    codec.clone(),
                    UpdateRejection {
                        workflow_id,
                        instance: &instance,
                        run: &run,
                        name,
                        prepared,
                        intent: if protected { digest } else { None },
                        request_id,
                        context: context.cloned(),
                        reason,
                        outcome,
                        validation_errors,
                        exceeded,
                        update_id: approval.map(|approval| approval.task_id.clone()),
                    },
                )
                .await?;
                return Ok(UpdateAdmitted::Rejected { update_id, outcome });
            }
            let accepted_at = now();
            Box::pin(Self::settle_timers_before(tx, &run_id, accepted_at)).await?;
            // Published PHP admits an update whenever its run is active. It is
            // queued behind an earlier signal that is not applied yet
            // (`UpdateCommandGate::blockingSignal`).
            let blocking = Self::blocking_signal(tx, &run_id, None, None).await
                .map_err(|error| at_update_lookup(error, UpdateLookup::Inventory))?;
            let open_tasks = Self::scalar("SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased')")
                .bind(&run_id).fetch_one(&mut **tx).await
                .map_err(|error| at_update_lookup(error.into(), UpdateLookup::Inventory))?;
            let command_id = id();
            // `WorkflowUpdateValidationObserver`: an approved update keeps
            // its validation task's id.
            let update_id = approval.map_or_else(id, |approval| approval.task_id.clone());
            let command_sequence = DB::number(&run, "last_command_sequence")?
                .checked_add(1)
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
            let message_sequence = DB::number(&instance, "last_message_sequence")?
                .checked_add(1)
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "message_sequence_exhausted"))?;
            Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,workflow_type,payload_codec,payload,command_sequence,message_sequence,accepted_at,context,request_id) VALUES ($1,$2,$3,$4,'update','control_plane','accepted',$5,'avro',$6,$7,$8,$9,$10,$11)")
                .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(DB::string(&run, "workflow_type")?)
                .bind(prepared.command()).bind(command_sequence).bind(message_sequence).bind(DB::bind_time(accepted_at))
                .bind(DB::document(&context.cloned().unwrap_or_else(|| json!({"request":{"request_id":request_id},"update_name":name}))))
                .bind(key.map(|key| super::command_intent::key_token("update", key)).as_deref().or(request_id)).execute(&mut **tx).await?;
            if let Some(digest) = digest {
                Self::record_command_intent(tx, &command_id, self.namespace.as_ref(), digest).await?;
            }
            if let Some(parent) = trace_parent {
                Self::retain_command_trace(tx, &command_id, parent).await?;
            }
            Self::query("INSERT INTO workflow_updates(id,workflow_command_id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,update_name,status,command_sequence,payload_codec,arguments,accepted_at) VALUES ($1,$2,$3,$4,$5,$6,'accepted',$7,'avro',$8,$9)")
                .bind(&update_id).bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(name).bind(command_sequence)
                .bind(prepared.arguments()).bind(DB::bind_time(accepted_at)).execute(&mut **tx).await?;
            Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
                .bind(command_sequence)
                .bind(&run_id)
                .execute(&mut **tx)
                .await?;
            Self::query("UPDATE workflow_instances SET last_message_sequence=$1 WHERE id=$2")
                .bind(message_sequence)
                .bind(workflow_id)
                .execute(&mut **tx)
                .await?;
            let (queued_id, queued_sequence) = match &blocking {
                Some(command) => (json!(DB::string(command, "id")?), json!(DB::number(command, "command_sequence")?)),
                None => (Value::Null, Value::Null),
            };
            let mut accepted = json!({
                "workflow_command_id":command_id,"update_id":update_id,"workflow_instance_id":workflow_id,
                "workflow_run_id":run_id,"update_name":name,"arguments":wire(prepared.arguments()),
                "ordering_state":if blocking.is_some() {"queued"} else {"ready"},
                "queued_behind_command_id":queued_id,"queued_behind_command_sequence":queued_sequence,
                "queued_behind_command_type":if blocking.is_some() {json!("signal")} else {Value::Null},
            });
            // PHP adds the request id only when the request named one.
            if let Some(request_id) = request_id {
                accepted["request_id"] = json!(request_id);
            }
            Self::append(tx, &run_id, "UpdateAccepted", accepted, None, Some(&command_id)).await
                .map_err(|error| at_update_lookup(error, UpdateLookup::HistoryAppend))?;
            // A ready update is delivered now when the run has no open
            // workflow task. Otherwise the open task's completion delivers
            // the run's next message. PHP instead merges it into a ready task.
            if blocking.is_none() && open_tasks == 0 {
                Self::enqueue_next_message(tx, &run_id, &DB::string(&run, "queue")?, super::wait_history::HeldWaits::Included).await
                    .map_err(|error| at_update_lookup(error, UpdateLookup::TaskEnqueue))?;
            }
            update_id
        };
        Ok(UpdateAdmitted::Accepted { update_id, retained: keyed.is_some(),
            intent_verified: keyed.as_ref().is_none_or(|(_, digest)| digest.is_some()) })
    }

    /// Reads a retained update by id without admitting anything (#1131).
    /// It answers as submission does: `wait_for=completed` waits for the
    /// outcome up to `wait_timeout_seconds`; otherwise an accepted update
    /// still open is 202 with `update_status: accepted`, never a null result.
    /// A run-scoped read (Server #1691) finds only an update of that run.
    pub(crate) async fn read_update(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        update_id: &str,
        query: &Value,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        super::command_requests::update_read(query)?;
        let found = Self::query(SCOPED_UPDATE_ROW)
            .bind(update_id)
            .bind(workflow_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&self.pool)
            .await?;
        let found = match (found, run_id) {
            (Some(row), Some(run_id)) => (DB::string(&row, "workflow_run_id")? == run_id).then_some(row),
            (found, _) => found,
        };
        if found.is_none() {
            // Missing or pruned: this does not prove it was never admitted.
            let mut response = json!({"message":format!("Update [{update_id}] is not retained for workflow [{workflow_id}]."),
                "reason":"update_not_found","workflow_id":workflow_id,"update_id":update_id});
            if let Some(run_id) = run_id {
                response["message"] = json!(format!("Update [{update_id}] is not retained for run [{run_id}] of workflow [{workflow_id}]."));
                response["run_id"] = json!(run_id);
            }
            return Err(RuntimeError::Protocol { status: StatusCode::NOT_FOUND, response });
        }
        let wait_for = query["wait_for"].as_str().unwrap_or("accepted");
        let timeout = super::laravel_validation::integer(&query["wait_timeout_seconds"]);
        self.wait_update(update_id, wait_for, timeout, codec).await
    }

    /// An update's receipt, after waiting for its outcome when asked.
    async fn wait_update(
        &self,
        update_id: &str,
        wait_for: &str,
        timeout: Option<i64>,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        // `UpdateWaitPolicy`: a completion wait lasts the requested seconds,
        // else DW_V2_UPDATE_WAIT_COMPLETION_TIMEOUT_SECONDS, and only a
        // completion wait reports them.
        let wait_seconds = timeout.unwrap_or(self.update_wait_seconds);
        let reported = (wait_for == "completed").then_some(wait_seconds);
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(wait_seconds as u64);
        loop {
            let wake = self.wake.notified();
            let update = Self::query(UPDATE_ROW)
                .bind(update_id)
                .fetch_one(&self.pool)
                .await
                .map_err(|error| at_update_lookup(error.into(), UpdateLookup::ReceiptRead))?;
            let status = DB::string(&update, "status")?;
            let completed = status == "completed";
            let failed = status == "failed";
            if status == "rejected" {
                let outcome = DB::optional_string(&update, "outcome")?;
                return Ok((
                    rejection_status(outcome.as_deref().unwrap_or_default()),
                    self.rejected_result(codec.clone(), &update, wait_for, reported).await?,
                ));
            }
            let timed_out = wait_for == "completed"
                && !completed
                && !failed
                && tokio::time::Instant::now() >= deadline;
            if completed || failed || wait_for == "accepted" || timed_out {
                let mut response = Self::update_result(&update, wait_for, timed_out, reported)?;
                // Published PHP returns a completed update's decoded result;
                // native projects it from the stored envelope (#1701).
                if completed {
                    super::previews::answer_result(codec.clone(), &mut response).await;
                }
                if failed
                    && let Some(kind) = self.retained_protected_update_failure_type(&update).await?
                {
                    response["failure_type"] = json!(kind);
                }
                return Ok((
                    if failed {
                        StatusCode::UNPROCESSABLE_ENTITY
                    } else if completed {
                        StatusCode::OK
                    } else {
                        StatusCode::ACCEPTED
                    },
                    response,
                ));
            }
            tokio::select! { _ = wake => {}, _ = tokio::time::sleep(Duration::from_millis(50)) => {} }
        }
    }

    /// `recordValidatorRejection`: the validator's refusal, recorded as a
    /// rejected command and update under the validation task's id.
    #[allow(clippy::too_many_arguments)]
    async fn record_validator_rejection(
        &self,
        workflow_id: &str,
        run_id: &str,
        name: &str,
        prepared: &PreparedUpdate,
        request_id: &str,
        context: Option<Value>,
        codec: Arc<Semaphore>,
        mut failure: Value,
        validation_errors: Value,
        wait_for: &str,
        timeout: Option<i64>,
        intent: Option<&str>,
        external: Option<&UpdateExternalClaim>,
    ) -> Result<(StatusCode, Value)> {
        let task_id = failure["update_id"].as_str().unwrap_or_default().to_owned();
        let rejection_reason = if failure["reason"] == "invalid_update_arguments" {
            "invalid_update_arguments"
        } else {
            super::update_validation::VALIDATOR_REJECTED
        };
        let mut tx = self.begin().await?;
        let instance = Self::query("SELECT current_run_id,last_message_sequence FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?;
        let Some(instance) = instance.filter(|instance| DB::string(instance, "current_run_id").ok().as_deref() == Some(run_id)) else {
            let (status, failure) = super::update_validation::stale_failure(workflow_id, run_id, name, &task_id,
                "The workflow run changed before the validator rejection could be recorded.");
            return Ok((status, validation_response(failure, wait_for, context.as_ref(), name)));
        };
        if let Some(intent) = intent
            && let Some((command, retained)) = Self::retained_command(&mut tx, workflow_id, "update", request_id).await?
            && super::command_intent::compare(retained.as_deref(), intent) != super::command_intent::Intent::Same
        {
            return Err(super::command_intent::conflict(workflow_id, "update", &DB::string(&command, "id")?,
                DB::optional_string(&command, "outcome")?.as_deref(), vec!["arguments"]));
        }
        let recorded = Self::query("SELECT workflow_command_id FROM workflow_updates WHERE id=$1")
            .bind(&task_id).fetch_optional(&mut *tx).await?;
        let command_id = match recorded {
            Some(recorded) => DB::string(&recorded, "workflow_command_id")?,
            None => {
                if let Some((reference, uri)) = external {
                    self.claim_external_in(&mut tx, reference, uri).await?;
                }
                let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut *tx).await?;
                Self::reject_update(
                    &mut tx,
                    codec,
                    UpdateRejection {
                        workflow_id,
                        instance: &instance,
                        run: &run,
                        name,
                        prepared,
                        intent,
                        request_id: Some(request_id),
                        context: context.clone(),
                        reason: rejection_reason,
                        outcome: Some("rejected_invalid_arguments"),
                        validation_errors,
                        exceeded: None,
                        update_id: Some(task_id.clone()),
                    },
                )
                .await?;
                let recorded = Self::query("SELECT workflow_command_id FROM workflow_updates WHERE id=$1")
                    .bind(&task_id).fetch_one(&mut *tx).await?;
                DB::string(&recorded, "workflow_command_id")?
            }
        };
        tx.commit().await?;
        // `rejectionResponse`: the validator's failure with the rejection
        // receipt's fields.
        for (field, value) in [
            ("accepted", json!(false)),
            ("command_id", json!(command_id)),
            ("command_status", json!("rejected")),
            ("outcome", json!("rejected_invalid_arguments")),
            ("update_id", json!(task_id)),
            ("update_status", json!("rejected")),
            ("rejection_reason", json!(rejection_reason)),
            ("wait_for", json!(wait_for)),
            ("wait_timed_out", json!(false)),
            ("wait_timeout_seconds", json!(timeout)),
        ] {
            failure[field] = value;
        }
        if intent.is_some() {
            failure["request_id"] = json!(request_id);
            failure["intent_verified"] = json!(true);
        }
        Ok((StatusCode::UNPROCESSABLE_ENTITY, validation_response(failure, wait_for, context.as_ref(), name)))
    }

    /// `WorkflowStub::rejectUpdateCommand`: a rejected command and update,
    /// and an `UpdateRejected` event on the run. Nothing is delivered.
    async fn reject_update(
        tx: &mut Transaction<'_, DB>,
        codec: Arc<Semaphore>,
        rejection: UpdateRejection<'_, DB::Row>,
    ) -> Result<String> {
        let UpdateRejection {
            workflow_id,
            instance,
            run,
            name,
            prepared,
            intent,
            request_id,
            context,
            reason,
            outcome,
            validation_errors,
            exceeded,
            update_id,
        } = rejection;
        let run_id = DB::string(run, "id")?;
        let (values, diagnostics, arguments) = match &exceeded {
            Some(exceeded) => (
                vec![],
                exceeded.fields(),
                super::queries::empty_arguments(codec.clone()).await?,
            ),
            None => (prepared.plain_values().unwrap_or_default().to_vec(), json!({}), prepared.arguments().to_owned()),
        };
        let payload = if exceeded.is_none() && prepared.plain_values().is_none() {
            prepared.command().to_owned()
        } else {
            super::store::prepare_rejected_command(
                codec, name.to_owned(), values, validation_errors.clone(), diagnostics, "update_codec_unavailable",
            ).await?
        };
        let command_id = id();
        let update_id = update_id.unwrap_or_else(id);
        let command_sequence = DB::number(run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let message_sequence = DB::number(instance, "last_message_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "message_sequence_exhausted"))?;
        let rejected_at = now();
        let context = context.unwrap_or_else(|| json!({"request":{"request_id":request_id},"update_name":name}));
        let key_token = intent.and(request_id).map(|key| super::command_intent::key_token("update", key));
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,outcome,workflow_type,payload_codec,payload,rejection_reason,command_sequence,message_sequence,rejected_at,context,request_id) VALUES ($1,$2,$3,$4,'update','control_plane','rejected',$5,$6,'avro',$7,$8,$9,$10,$11,$12,$13)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(outcome).bind(DB::string(run, "workflow_type")?)
            .bind(&payload).bind(reason).bind(command_sequence).bind(message_sequence).bind(DB::bind_time(rejected_at))
            .bind(DB::document(&context))
            .bind(key_token.as_deref().or(request_id))
            .execute(&mut **tx).await?;
        if let Some(intent) = intent {
            Self::record_command_intent(tx, &command_id, &DB::string(run, "namespace")?, intent).await?;
        }
        Self::query("INSERT INTO workflow_updates(id,workflow_command_id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,update_name,status,outcome,command_sequence,payload_codec,arguments,validation_errors,rejection_reason,rejected_at,closed_at) VALUES ($1,$2,$3,$4,$5,$6,'rejected',$7,$8,'avro',$9,$10,$11,$12,$13)")
            .bind(&update_id).bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(name).bind(outcome)
            .bind(command_sequence).bind(&arguments).bind(DB::document(&validation_errors)).bind(reason)
            .bind(DB::bind_time(rejected_at)).bind(DB::bind_time(rejected_at)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(command_sequence)
            .bind(&run_id)
            .execute(&mut **tx)
            .await?;
        Self::query("UPDATE workflow_instances SET last_message_sequence=$1 WHERE id=$2")
            .bind(message_sequence)
            .bind(workflow_id)
            .execute(&mut **tx)
            .await?;
        // PHP drops null and empty fields from this event.
        let mut event = json!({"workflow_command_id":command_id,"update_id":update_id,
            "workflow_instance_id":workflow_id,"workflow_run_id":run_id,"update_name":name,
            "arguments":wire(&arguments)});
        if validation_errors.as_object().is_some_and(|errors| !errors.is_empty()) {
            event["validation_errors"] = validation_errors;
        }
        Self::append(tx, &run_id, "UpdateRejected", event, None, Some(&command_id))
            .await
            .map_err(|error| at_update_lookup(error, UpdateLookup::HistoryAppend))?;
        Ok(update_id)
    }

    /// A rejected update's answer. A structural rejection also reports its
    /// command's limit fields, as PHP's update result does.
    async fn rejected_result(
        &self,
        codec: Arc<Semaphore>,
        update: &DB::Row,
        wait_for: &str,
        timeout: Option<i64>,
    ) -> Result<Value> {
        let mut result = Self::update_result(update, wait_for, false, timeout)?;
        if DB::optional_string(update, "rejection_reason")?.as_deref() != Some("structural_limit_exceeded") {
            return Ok(result);
        }
        let command = Self::query("SELECT payload FROM workflow_commands WHERE id=$1")
            .bind(DB::string(update, "workflow_command_id")?)
            .fetch_one(&self.pool)
            .await
            .map_err(|error| at_update_lookup(error.into(), UpdateLookup::ReceiptRead))?;
        let payload = DB::string(&command, "payload")?;
        let unavailable = || refuse(StatusCode::SERVICE_UNAVAILABLE, "update_codec_unavailable");
        let permit = codec.acquire_owned().await.map_err(|_| unavailable())?;
        let fields = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            use crate::codec::Value as Payload;
            let Ok(Payload::Map(command)) = crate::codec::ValueCodec::new().and_then(|codec| codec.decode(&payload)) else {
                return Err(unavailable());
            };
            let mut fields = serde_json::Map::new();
            for key in ["structural_limit_kind", "structural_limit_value", "structural_limit_configured"] {
                match command.get(key) {
                    Some(Payload::String(value)) => fields.insert(key.into(), json!(value)),
                    Some(Payload::Long(value)) => fields.insert(key.into(), json!(value)),
                    _ => None,
                };
            }
            Ok(fields)
        })
        .await
        .map_err(|_| unavailable())??;
        result.as_object_mut().expect("update result").extend(fields);
        Ok(result)
    }

    fn update_result(
        update: &DB::Row,
        wait_for: &str,
        timed_out: bool,
        timeout: Option<i64>,
    ) -> Result<Value> {
        let result = DB::optional_string(update, "result")?;
        let status = DB::string(update, "status")?;
        if status == "completed" && result.is_none() {
            return Err(refuse(StatusCode::CONFLICT, "invalid_stored_update_result"));
        }
        let failure_id = DB::optional_string(update, "failure_id")?;
        let failure_message = DB::optional_string(update, "failure_message")?;
        if status == "failed"
            && (failure_id.as_ref().is_none_or(|value| value.is_empty())
                || failure_message
                    .as_ref()
                    .is_none_or(|value| value.is_empty())
                || result.is_some())
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                "invalid_stored_update_failure",
            ));
        }
        // MariaDB promotes COALESCE(unsigned BIGINT,0) to DECIMAL. Preserve
        // the physical nullable integer and its exact logical value instead.
        let sequence = DB::optional_number(update, "workflow_sequence")?;
        let rejected = status == "rejected";
        let rejection_reason = DB::optional_string(update, "rejection_reason")?;
        let validation_errors = DB::optional_document_row(update, "validation_errors")?
            .filter(|errors| !errors.is_null())
            .unwrap_or_else(|| json!([]));
        let mut response = json!({
            "workflow_id":DB::string(update,"workflow_instance_id")?,"run_id":DB::string(update,"workflow_run_id")?,
            "resolved_run_id":DB::string(update,"resolved_workflow_run_id")?,"requested_run_id":null,"target_scope":"instance",
            "workflow_type":DB::string(update,"workflow_type")?,"command_id":DB::string(update,"workflow_command_id")?,
            "command_sequence":DB::number(update,"command_sequence")?,"command_status":if rejected {"rejected"} else {"accepted"},"command_source":"control_plane",
            "update_id":DB::string(update,"id")?,"update_name":DB::string(update,"update_name")?,"update_status":status,
            "workflow_sequence":sequence,
            "outcome":DB::optional_string(update,"outcome")?,"result":null,"result_envelope":result.as_deref().map(wire),
            "failure_id":failure_id,"failure_message":failure_message,
            "accepted_at":DB::optional_instant(update,"accepted_at")?,"applied_at":DB::optional_instant(update,"applied_at")?,
            "closed_at":DB::optional_instant(update,"closed_at")?,"reason":if rejected {json!(rejection_reason)} else {Value::Null},
            "rejection_reason":rejection_reason,"validation_errors":validation_errors,
            "wait_for":wait_for,"wait_timed_out":timed_out,"wait_timeout_seconds":timeout,
            "rejected_at":DB::optional_instant(update,"rejected_at")?
        });
        // `ControlPlaneResultMapper` drops `accepted` and puts it back only
        // when it is false.
        if rejected {
            response["accepted"] = json!(false);
        }
        // The requester recorded on the command, as `principalPayload`.
        let context = DB::optional_document_row(update, "command_context")?.unwrap_or(Value::Null);
        if let Some(principal) = principal(&context) {
            response["principal"] = principal;
        }
        let name = response["update_name"].as_str().unwrap_or_default().to_owned();
        Ok(super::control_plane::Operation::Update(&name).response(response))
    }

    async fn retained_protected_update_failure_type(
        &self,
        update: &DB::Row,
    ) -> Result<Option<String>> {
        if !protected_update_arguments(&DB::string(update, "arguments")?) {
            return Ok(None);
        }
        let Some(event) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='UpdateCompleted' ORDER BY sequence DESC LIMIT 1")
            .bind(DB::string(update, "workflow_run_id")?)
            .bind(DB::string(update, "workflow_command_id")?)
            .fetch_optional(&self.pool)
            .await?
        else {
            return Ok(None);
        };
        let payload = DB::document_row(&event, "payload")?;
        if payload["update_id"].as_str() != Some(DB::string(update, "id")?.as_str())
            || payload["failure_id"].as_str()
                != DB::optional_string(update, "failure_id")?.as_deref()
        {
            return Ok(None);
        }
        Ok(protected_update_failure_type(payload["exception_type"].as_str()).map(str::to_owned))
    }

    pub(super) fn update_worker_supported(
        worker: &DB::Row,
        workflow_type: &str,
        name: &str,
        protected: bool,
    ) -> Result<bool> {
        let capabilities =
            DB::optional_document_row(worker, "capabilities")?.unwrap_or(Value::Null);
        let contracts =
            DB::optional_document_row(worker, "workflow_command_contracts")?.unwrap_or(Value::Null);
        Ok(DB::string(worker, "status")? == "active"
            && DB::instant(worker, "last_heartbeat_at")? > now() - chrono::Duration::seconds(UPDATE_WORKER_TTL_SECONDS)
            && DB::document_row(worker, "supported_workflow_types")?
                .as_array()
                .is_some_and(|types| types.iter().any(|value| value == workflow_type))
            && capabilities
                .as_array()
                .is_some_and(|names| names.iter().any(|value| value == "workflow_updates"))
            && (!protected || super::update_validation::supports_protected_updates(&capabilities))
            && contracts[workflow_type]["updates"]
                .as_array()
                .is_some_and(|names| names.iter().any(|value| value == name)))
    }

    /// The task that delivers an accepted update to a worker.
    pub(super) async fn create_update_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        update_id: &str,
        command_id: &str,
    ) -> Result<String> {
        let task_id = Self::create_condition_input_task(tx, run_id, queue,
            json!({"resume_source_kind":"workflow_update","workflow_update_id":update_id,"workflow_command_id":command_id})).await?;
        Self::query("UPDATE workflow_run_waits SET task_id=$1,task_type='workflow',task_status='ready',task_backed=TRUE WHERE workflow_run_id=$2 AND wait_id=$3 AND kind='update' AND status='open'")
            .bind(&task_id).bind(run_id).bind(format!("update:{update_id}")).execute(&mut **tx).await?;
        Ok(task_id)
    }

    pub(super) async fn apply_update(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        command: &Value,
        sequence: i64,
        external: Option<&super::external_resolution::PreparedExternal>,
    ) -> Result<()> {
        let failure = (command["type"] == "fail_update")
            .then(|| update_failure(command))
            .transpose()?;
        let update_id = match &failure {
            Some(failure) => failure.update_id,
            None => text(command, "update_id")?,
        };
        let run_id = DB::string(run, "id")?;
        let update = Self::query(UPDATE_ROW)
            .bind(update_id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "update_command_unavailable"))?;
        if DB::string(&update, "workflow_run_id")? != run_id
            || DB::string(&update, "status")? != "accepted"
        {
            return Err(refuse(StatusCode::CONFLICT, "update_not_pending"));
        }
        let name = DB::string(&update, "update_name")?;
        let worker = Self::query("SELECT status,last_heartbeat_at,supported_workflow_types,capabilities,workflow_command_contracts FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(DB::string(task, "namespace")?).bind(DB::string(task,"lease_owner")?).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "update_worker_unavailable"))?;
        let arguments = DB::string(&update, "arguments")?;
        let protected = protected_update_arguments(&arguments);
        if !Self::update_worker_supported(&worker, &DB::string(run, "workflow_type")?, &name, protected)? {
            return Err(refuse(StatusCode::CONFLICT, "update_worker_unavailable"));
        }
        let workflow_id = DB::string(run, "workflow_instance_id")?;
        let command_id = DB::string(&update, "workflow_command_id")?;
        let task_id = DB::string(task, "id")?;
        let message_sequence = DB::number(&update, "message_sequence")?;
        // `validateUpdateCommands`: an update applies only after every
        // earlier signal, except the one this task itself carries.
        let task_payload = DB::document_row(task, "payload")?;
        let carried = task_payload["workflow_command_id"].as_str();
        let turn = task_payload[super::workflow_turns::CLAIM_ORDINAL].as_i64();
        if Self::blocking_signal(
            tx,
            &run_id,
            DB::optional_number(&update, "command_sequence")?,
            carried,
        )
        .await?
        .is_some()
        {
            return Err(refuse(StatusCode::CONFLICT, "update_queued_behind_signal"));
        }
        // Server #1811: nor after a wait that resolved since the history its
        // task was delivered. The completion path releases such a task
        // first; this covers every other path that applies an update.
        if failure.is_none() && Self::update_behind_wake(tx, &run_id, task).await?.is_some() {
            return Err(refuse(StatusCode::CONFLICT, QUEUED_BEHIND_WAKE));
        }
        // Read the cursor here: a signal applied earlier in this completion
        // may have moved it.
        let previous = DB::number(
            &Self::query("SELECT message_cursor_position FROM workflow_runs WHERE id=$1")
                .bind(&run_id)
                .fetch_one(&mut **tx)
                .await?,
            "message_cursor_position",
        )?;
        let payload = json!({
            "workflow_command_id":command_id,"update_id":update_id,"workflow_instance_id":workflow_id,
            "workflow_run_id":run_id,"update_name":name,"sequence":sequence
        });
        // Server #1746: a service call's update closes its call with it.
        let context = DB::optional_document_row(&update, "command_context")?;
        let service_call = super::service_calls::handlers::context_call(context.as_ref()).is_some();
        let closed;
        if let Some(failure) = failure {
            let failure = if protected {
                UpdateFailure { message: "Protected update execution failed.", exception_class: Some("ProtectedUpdateFailed"),
                    exception_type: protected_update_failure_type(failure.exception_type), ..failure }
            } else {
                failure
            };
            let failure_id = id();
            let closed_at = now();
            Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,exception_class,message,non_retryable,handled,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_command',$3,'update',$4,$5,$6,CASE WHEN $7='true' THEN TRUE ELSE FALSE END,FALSE,'',0,'',$8,$9)")
                .bind(&failure_id).bind(&run_id).bind(&command_id).bind(failure.category)
                .bind(failure.exception_class.unwrap_or_default()).bind(super::workflow_failures::stored_message(failure.message).as_ref()).bind(if failure.non_retryable {"true"} else {"false"})
                .bind(DB::bind_time(closed_at)).bind(DB::bind_time(closed_at)).execute(&mut **tx).await?;
            let mut completed = payload;
            completed["failure_id"] = json!(failure_id);
            completed["failure_category"] = json!(failure.category);
            completed["non_retryable"] = json!(failure.non_retryable);
            completed["exception_type"] = json!(failure.exception_type);
            completed["exception_class"] = json!(failure.exception_class);
            completed["message"] = json!(failure.message);
            completed["code"] = json!(0);
            completed["exception"] = json!({"class":failure.exception_class,"type":failure.exception_type,
                "message":failure.message,"code":0,"file":"","line":0,"trace":[],"properties":[]});
            closed = service_call.then(|| completed.clone());
            Self::append_turn_application(
                tx,
                &run_id,
                &task_id,
                turn,
                "UpdateCompleted",
                completed,
                Some(&command_id),
            )
            .await?;
            Self::query("UPDATE workflow_updates SET status='failed',outcome='update_failed',workflow_sequence=$1,failure_id=$2,failure_message=$3,applied_at=$4,closed_at=$5 WHERE id=$6")
                .bind(sequence).bind(&failure_id).bind(failure.message).bind(DB::bind_time(closed_at))
                .bind(DB::bind_time(closed_at)).bind(update_id).execute(&mut **tx).await?;
            Self::query(
                "UPDATE workflow_commands SET outcome='update_failed',applied_at=$1 WHERE id=$2 AND workflow_instance_id=$3",
            )
            .bind(DB::bind_time(closed_at))
            .bind(&command_id)
            .bind(&workflow_id)
            .execute(&mut **tx)
            .await?;
        } else {
            let result = if let Some(external) = external {
                // A protected update's result stays protected, by reference
                // too; an unprotected update's may be either (Server #1802).
                if protected && !external.protected {
                    return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "protected_update_result_required"));
                }
                Self::claim_external_for(tx, &DB::string(run, "namespace")?, &external.reference, &external.uri).await?;
                external.stored()
            } else {
                let result = envelope(command, "result")?;
                if protected && !crate::codec::protected_prefix(result.as_bytes()) {
                    return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "protected_update_result_required"));
                }
                result
            };
            let mut applied = payload.clone();
            applied["arguments"] = wire(&arguments);
            Self::append_turn_application(
                tx,
                &run_id,
                &task_id,
                turn,
                "UpdateApplied",
                applied,
                Some(&command_id),
            )
            .await?;
            let mut completed = payload;
            completed["result"] = wire(&result);
            closed = service_call.then(|| completed.clone());
            Self::append(
                tx,
                &run_id,
                "UpdateCompleted",
                completed,
                Some(&task_id),
                Some(&command_id),
            )
            .await?;
            let applied_at = now();
            Self::query("UPDATE workflow_updates SET status='completed',outcome='update_completed',workflow_sequence=$1,result=$2,applied_at=$3,closed_at=$4 WHERE id=$5")
            .bind(sequence).bind(result).bind(DB::bind_time(applied_at)).bind(DB::bind_time(applied_at)).bind(update_id).execute(&mut **tx).await?;
            Self::query(
                "UPDATE workflow_commands SET outcome='update_completed',applied_at=$1 WHERE id=$2 AND workflow_instance_id=$3",
            )
            .bind(DB::bind_time(applied_at))
            .bind(&command_id)
            .bind(&workflow_id)
            .execute(&mut **tx)
            .await?;
        }
        if let Some(closed) = closed {
            Self::close_update_service_call(tx, context.as_ref(), update_id, &run_id, &closed).await?;
        }
        // `MessageStreamCursor::advanceCursor` only moves forward.
        if message_sequence > previous {
            Self::query("UPDATE workflow_runs SET message_cursor_position=$1 WHERE id=$2")
                .bind(message_sequence)
                .bind(&run_id)
                .execute(&mut **tx)
                .await?;
            Self::append(tx, &run_id, "MessageCursorAdvanced", json!({
                "stream_key":format!("instance:{workflow_id}"),"previous_position":previous,"new_position":message_sequence
            }), Some(&task_id), None).await?;
        }
        Ok(())
    }

    /// Server #1811: the first wait resolution recorded after the history an
    /// update task was delivered, by any writer but the task itself. Its
    /// worker applied the update at a wait open in that history. Recording
    /// the application after the resolution would say the update ran after
    /// the wait closed, and replay (Go's `bindWorkflowUpdates`) refuses that
    /// history. A claim from before the cut was recorded is not fenced.
    pub(super) async fn update_behind_wake(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
    ) -> Result<Option<i64>> {
        let payload = DB::document_row(task, "payload")?;
        let Some(cut) = payload[super::cooperative::CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64() else {
            return Ok(None);
        };
        if !carries_update(&payload) {
            return Ok(None);
        }
        let events = Self::query(RESOLUTION_AFTER_CUT_SQL)
            .bind(run_id)
            .bind(cut)
            .bind(DB::string(task, "id")?)
            .fetch_all(&mut **tx)
            .await?;
        for event in &events {
            // A receipt-ordered condition's timer fire leaves its wait open
            // until a workflow task decides the outcome.
            if DB::string(event, "event_type")? == "TimerFired"
                && super::wait_timeouts::uses_condition_input_order(&DB::document_row(event, "payload")?)
            {
                continue;
            }
            return Ok(Some(DB::number(event, "sequence")?));
        }
        Ok(None)
    }

    /// Server #1875: the first selection resolution recorded after the
    /// history a signal task was delivered, by any writer but the task
    /// itself, while the task's signal is still unapplied. Its worker
    /// decided the selection from that history: a signal member, or a
    /// condition the signal wakes, won. Recording the signal after another
    /// member's win would leave commands that don't follow from the
    /// recorded winner. A claim from before the cut was recorded is not
    /// fenced.
    pub(super) async fn signal_behind_selection(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
    ) -> Result<Option<i64>> {
        let payload = DB::document_row(task, "payload")?;
        if payload["resume_source_kind"] != "workflow_signal" {
            return Ok(None);
        }
        let Some(signal_id) = payload["workflow_signal_id"].as_str() else {
            return Ok(None);
        };
        let status = Self::query("SELECT status FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2")
            .bind(signal_id)
            .bind(run_id)
            .fetch_optional(&mut **tx)
            .await?;
        if status.map(|row| DB::string(&row, "status")).transpose()?.as_deref() != Some("received") {
            return Ok(None);
        }
        Self::selection_after_claim(tx, run_id, &payload, &DB::string(task, "id")?).await
    }

    /// The first selection resolution recorded after the history a task was
    /// delivered, by any writer but the task itself. A claim from before the
    /// cut was recorded finds none.
    pub(super) async fn selection_after_claim(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        payload: &Value,
        task_id: &str,
    ) -> Result<Option<i64>> {
        let Some(cut) = payload[super::cooperative::CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64() else {
            return Ok(None);
        };
        let resolved = Self::query(SELECTION_AFTER_CUT_SQL).bind(run_id).bind(cut).bind(task_id).fetch_optional(&mut **tx).await?;
        resolved.map(|row| DB::number(&row, "sequence")).transpose()
    }

    /// Server #1811: whether an update task waits behind another workflow
    /// task of its run. That is a task holding a lease, which may record a
    /// wait's resolution, or a ready task that resumes a resolution already
    /// in history. A ready signal task does not count: its signal is not
    /// applied yet, so the wait it resumes is still open in history. Nor does
    /// the timer of a receipt-ordered condition, whose wait stays open. An
    /// update claimed before such a task ran would see a resolved wait that
    /// no workflow task has consumed, and could not apply at an open wait.
    /// A lease without an expiry never fences, as in Server #1282.
    ///
    /// Server #2063: an update also waits from the workflow's first turn
    /// after the run's cancellation was requested. Cleanup can't complete it,
    /// and it closes with the run (`docs/contracts/terminal-update-closure.md`).
    /// Without such a turn, which only an earlier Server leaves out, the
    /// update's completion creates it (`release_update_behind_cancellation`).
    pub(super) async fn update_waits_behind_wake(executor: &mut DB::Connection, run_id: &str, task_id: &str) -> Result<bool> {
        if Self::updates_held(&mut *executor, run_id).await? {
            return Ok(true);
        }
        let tasks = Self::query("SELECT status,lease_expires_at,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') AND id<>$2")
            .bind(run_id).bind(task_id).fetch_all(&mut *executor).await?;
        for task in &tasks {
            let payload = DB::optional_document_row(task, "payload")?.unwrap_or(Value::Null);
            if carries_update(&payload) {
                continue;
            }
            let waits = if DB::string(task, "status")? == "leased" {
                DB::optional_instant(task, "lease_expires_at")?.is_some()
            } else {
                payload["resume_source_kind"] != "workflow_signal"
                    && !super::wait_timeouts::uses_condition_input_order(&payload)
            };
            if waits {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the run's accepted updates can no longer be delivered: its
    /// cancellation was requested, and the workflow has had a turn since.
    pub(super) async fn updates_held(executor: &mut DB::Connection, run_id: &str) -> Result<bool> {
        let cancelled = Self::query("SELECT cancellation_requested_at FROM workflow_runs WHERE id=$1 AND cancellation_request_command_id IS NOT NULL")
            .bind(run_id).fetch_optional(&mut *executor).await?;
        match cancelled {
            Some(run) => Self::turn_since(executor, run_id, DB::optional_instant(&run, "cancellation_requested_at")?).await,
            None => Ok(false),
        }
    }

    /// Closes the ready update tasks of a run whose updates are held. The
    /// updates stay accepted and close with the run, which needs no task.
    ///
    /// This is the one place that decides it. A held task must not stay open:
    /// everything that asks whether a run has an open workflow task would
    /// count one that no worker ever gets. Signals would wait behind it,
    /// queries too, and a lost wake-up wouldn't be found. A task that a worker
    /// still holds follows when it comes back or its lease runs out. Then the
    /// signals that waited behind it get their turn.
    pub(super) async fn retire_held_updates(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        if !Self::updates_held(tx, run_id).await? {
            return Ok(());
        }
        let (mut retired, at) = (false, now());
        for task in Self::query("SELECT id,status,lease_expires_at,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') ORDER BY id")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let held = DB::string(&task, "status")? == "leased" && DB::optional_instant(&task, "lease_expires_at")?.is_none_or(|expires| expires > at);
            if held || !carries_update(&DB::optional_document_row(&task, "payload")?.unwrap_or(Value::Null)) {
                continue;
            }
            let task_id = DB::string(&task, "id")?;
            Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,updated_at=$1 WHERE id=$2")
                .bind(DB::bind_time(now())).bind(&task_id).execute(&mut **tx).await?;
            Self::query("UPDATE workflow_run_waits SET task_backed=FALSE,task_id=NULL,task_type=NULL,task_status=NULL,updated_at=$1 WHERE workflow_run_id=$2 AND task_id=$3 AND kind='update' AND status='open'")
                .bind(DB::bind_time(now())).bind(run_id).bind(&task_id).execute(&mut **tx).await?;
            retired = true;
        }
        if retired {
            let run = Self::query("SELECT queue FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
            Self::enqueue_next_message(tx, run_id, &DB::string(&run, "queue")?, super::wait_history::HeldWaits::Scoped).await?;
            tx.summary_changed(run_id);
        }
        Ok(())
    }

    /// Server #1811: whether the task writes the run's open logical turn.
    pub(super) async fn writes_open_turn<'e, E>(executor: E, run_id: &str, task_id: &str) -> Result<bool>
    where
        E: Executor<'e, Database = DB>,
    {
        Ok(Self::query("SELECT turn_sequence FROM dw_workflow_turns WHERE workflow_run_id=$1 AND writing_task_id=$2 AND open_guard=1")
            .bind(run_id).bind(task_id).fetch_optional(executor).await?.is_some())
    }

    /// Server #1811: returns an update task whose completion came after a
    /// wait resolved to polling, unchanged, with no failure recorded, and
    /// closes the logical turn it opened, which recorded nothing. The run's
    /// pending workflow task then takes the next turn, and the update is
    /// delivered again after it with the resolution in its history.
    /// Answers the refusal its worker gets: nothing was recorded.
    pub(super) async fn release_update_behind_wake(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        attempt: &Value,
        resolved: i64,
    ) -> Result<Value> {
        Self::release_behind_resolution(tx, run_id, task, attempt, resolved, QUEUED_BEHIND_WAKE,
            "A wait resolved after the history this update task was delivered. The update is delivered again after that resolution.").await
    }

    /// Server #2063: returns an update task whose completion came after the
    /// run's cancellation was requested, which no longer accepts one. The
    /// cancellation gets its turn first. The update is delivered again if the
    /// workflow hasn't seen the cancellation by then, and closes with the run
    /// otherwise. `None` when the task or its commands are something else.
    pub(super) async fn release_update_behind_cancellation(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        attempt: &Value,
        commands: &[Value],
    ) -> Result<Option<Value>> {
        if Self::cancellation_request(run)?.is_none()
            || !carries_update(&DB::document_row(task, "payload")?)
            || !commands.iter().any(|command| matches!(command["type"].as_str(), Some("complete_update" | "fail_update")))
        {
            return Ok(None);
        }
        let run_id = DB::string(run, "id")?;
        let requested = Self::query("SELECT sequence FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationRequested' ORDER BY sequence DESC LIMIT 1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let Some(requested) = requested else { return Ok(None) };
        let response = Self::release_behind_resolution(tx, &run_id, task, attempt, DB::number(&requested, "sequence")?, QUEUED_BEHIND_WAKE,
            "The run's cancellation was requested. The workflow sees the cancellation before the update is delivered again.").await?;
        Self::resume_undelivered_cancellation(tx, &run_id, task, &DB::string(run, "queue")?).await?;
        Ok(Some(response))
    }

    /// Returns a task whose commands can't follow the cancellation that was
    /// requested while the worker ran it.
    pub(super) async fn release_behind_request(
        tx: &mut Transaction<'_, DB>, run_id: &str, task: &DB::Row, attempt: &Value, reason: &'static str,
    ) -> Result<Value> {
        let mut response = Self::release_behind_resolution(tx, run_id, task, attempt, 0, reason,
            "The run's cancellation was requested while this task ran. The task is delivered again with the cancellation.").await?;
        // Every released SDK takes this reason for a claim it no longer holds
        // and goes on. The refused step's reason stays beside it.
        response["reason"] = json!("task_not_leased");
        response["refused_reason"] = json!(reason);
        response.as_object_mut().map(|fields| fields.shift_remove("resolved_sequence"));
        Ok(response)
    }

    /// Server #1875: returns a signal task whose completion came after a
    /// selection resolved to polling, unchanged, as an update behind a wake
    /// is returned. Its signal stays received, and the task is delivered
    /// again with the resolution in its history, where the signal reaches
    /// the losing member.
    pub(super) async fn release_signal_behind_selection(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        attempt: &Value,
        resolved: i64,
    ) -> Result<Value> {
        Self::release_behind_resolution(tx, run_id, task, attempt, resolved, SIGNAL_BEHIND_SELECTION,
            "A selection resolved after the history this signal task was delivered. The signal is delivered again after that resolution.").await
    }

    async fn release_behind_resolution(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        attempt: &Value,
        resolved: i64,
        reason: &str,
        error: &str,
    ) -> Result<Value> {
        use super::workflow_turns::{CLAIM_CURSOR_KEY, CLAIM_ORDINAL, CLAIM_SNAPSHOT};
        let task_id = DB::string(task, "id")?;
        let mut payload = DB::document_row(task, "payload")?;
        let turn = payload[CLAIM_ORDINAL].as_i64();
        if let Some(map) = payload.as_object_mut() {
            for key in [super::cooperative::CLAIM_KEY, "_server_poll_request_id", CLAIM_ORDINAL, CLAIM_SNAPSHOT, CLAIM_CURSOR_KEY] {
                map.remove(key);
            }
        }
        Self::release_workflow_reader_lease(tx, &task_id, run_id, &payload, reason).await?;
        Self::query("UPDATE workflow_run_waits SET task_status='ready',updated_at=$1 WHERE workflow_run_id=$2 AND task_id=$3 AND kind='update' AND status='open'")
            .bind(DB::bind_time(now())).bind(run_id).bind(&task_id).execute(&mut **tx).await?;
        if let Some(ordinal) = turn {
            Self::advance_workflow_turn(tx, run_id, ordinal, &task_id).await?;
        }
        Self::retire_held_updates(tx, run_id).await?;
        Ok(json!({"task_id":task_id,"workflow_task_attempt":attempt.as_i64().map_or(Value::Null, Value::from),
            "error":error,
            "reason":reason,"protocol_version":super::WORKER_PROTOCOL_VERSION,
            "server_capabilities":super::store::capabilities_slot(),"recorded":false,"run_id":run_id,"task_status":"ready",
            "resolved_sequence":resolved}))
    }

    /// `validateUpdateCommands`: each update command in a completion names a
    /// different update accepted on this run, the task's own update when the
    /// task carries one, with no earlier signal still to apply. A task may
    /// complete its update together with other commands, or leave it for a
    /// later task, and any task may complete an accepted update.
    pub(super) async fn validate_update_commands(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        commands: &[Value],
    ) -> Result<()> {
        let payload = DB::document_row(task, "payload")?;
        let own = payload["workflow_update_id"].as_str().filter(|id| !id.is_empty());
        let carried = payload["workflow_command_id"].as_str().filter(|id| !id.is_empty());
        let invalid = || refuse(StatusCode::CONFLICT, "invalid_commands");
        let mut seen = std::collections::BTreeSet::new();
        for command in commands
            .iter()
            .filter(|command| matches!(command["type"].as_str(), Some("complete_update" | "fail_update")))
        {
            let update_id = command["update_id"].as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?;
            if !seen.insert(update_id) || own.is_some_and(|own| own != update_id) {
                return Err(invalid());
            }
            let update = Self::query("SELECT status,command_sequence FROM workflow_updates WHERE id=$1 AND workflow_run_id=$2")
                .bind(update_id)
                .bind(run_id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(invalid)?;
            if DB::string(&update, "status")? != "accepted"
                || Self::blocking_signal(tx, run_id, DB::optional_number(&update, "command_sequence")?, carried)
                    .await?
                    .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// `UpdateCommandGate::blockingSignal`: the earliest accepted signal not
    /// yet applied, optionally only one before `before` and other than
    /// `ignored`.
    pub(super) async fn blocking_signal(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        before: Option<i64>,
        ignored: Option<&str>,
    ) -> Result<Option<DB::Row>> {
        let query = match (before, ignored) {
            (None, None) => Self::query("SELECT id,command_sequence FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='signal' AND status='accepted' AND applied_at IS NULL ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,created_at,id LIMIT 1").bind(run_id),
            (Some(before), None) => Self::query("SELECT id,command_sequence FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='signal' AND status='accepted' AND applied_at IS NULL AND command_sequence<$2 ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,created_at,id LIMIT 1")
                .bind(run_id).bind(before),
            (None, Some(ignored)) => Self::query("SELECT id,command_sequence FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='signal' AND status='accepted' AND applied_at IS NULL AND id<>$2 ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,created_at,id LIMIT 1")
                .bind(run_id).bind(ignored.to_owned()),
            (Some(before), Some(ignored)) => Self::query("SELECT id,command_sequence FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='signal' AND status='accepted' AND applied_at IS NULL AND command_sequence<$2 AND id<>$3 ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,created_at,id LIMIT 1")
                .bind(run_id).bind(before).bind(ignored.to_owned()),
        };
        Ok(query.fetch_optional(&mut **tx).await?)
    }
}
