//! Server #1746 (slice 2): the workflow-bound handler kinds of a service
//! call, as the published engine runs them (Workflow
//! `DefaultServiceControlPlane::dispatchWorkflowRun`, `dispatchWorkflowSignal`,
//! `dispatchWorkflowUpdate` and `dispatchWorkflowQuery`, with
//! `LinkedServiceCallCloser` for an update's outcome). The client execute
//! path and the authored path (`start_service_operation`) run the same code.
//!
//! Each handler acts on its target in the call's target namespace, through
//! the path a client request to that namespace takes:
//! - `workflow_run` starts a run (`Store::start_in`). The run's close closes
//!   the call (`authored::close_linked_service_calls`).
//! - `workflow_signal` admits the signal as `signal_external_workflow`
//!   admits one (`deliver_external`), in the call's transaction. The call
//!   completes when the signal is accepted, with a null result.
//! - `workflow_update` admits the update in the call's transaction
//!   (`admit_update_in`) and waits only for acceptance, as the engine does
//!   inside a transaction. The update's `UpdateCompleted` closes the call
//!   with its result or failure. An update whose validator must decide
//!   first is deferred: the validator runs after commit, through the update
//!   route's own path.
//! - `workflow_query` checks that the instance exists, then is deferred: the
//!   query runs after commit through the query route's path, which waits for
//!   a worker to answer, and the answer completes the call.
//!
//! A deferred handler is recorded on the call's metadata
//! (`service_call_dispatch`) in the call's transaction. A node runs it after
//! the commit under a lease, taken under the transition lock, so one
//! dispatch runs at a time across nodes. Every node's background loop runs,
//! every few seconds, any deferred handler whose lease has lapsed: a dispatch
//! that failed on storage after taking its lease, or a node that stopped
//! mid-dispatch. A query repeated this way is harmless, being read-only; an
//! update is keyed by its call, so a repeat finds the same update.
//!
//! Differences from the engine:
//! - The engine runs a query inline (protocol 1.20) or schedules it after
//!   commit (1.21). Native always runs it after commit. An authored call
//!   that waits only for acceptance resumes at admission without the
//!   answer, as on 1.21.
//! - A deferred handler is one attempt. The client path's `retry_policy`
//!   retries the in-transaction handlers only.
use super::*;
use crate::runtime::transaction::Transaction;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The call metadata key holding a deferred handler.
pub(super) const DISPATCH: &str = "service_call_dispatch";

/// The deferred calls a caller's completion admitted. A dispatch's lease is
/// in its metadata.
pub(super) const DEFERRED_SQL: &str = "SELECT id,metadata FROM workflow_service_calls WHERE caller_workflow_run_id=$1 AND status='accepted' AND resolved_binding_kind IN ('workflow_query','workflow_update','invocable_carrier_request')";
/// Every deferred call, for the periodic recovery: one seek of the open
/// status on `wf_service_calls_status_idx` (PostgreSQL 18 may skip-scan a
/// `(namespace, status)` index instead), so a pass reads open calls, never
/// the retained ones (server#1898, `service_call_recovery_tests`).
pub(crate) const RECOVERABLE_SQL: &str = "SELECT id,metadata,updated_at FROM workflow_service_calls WHERE status='accepted' AND resolved_binding_kind IN ('workflow_query','workflow_update','invocable_carrier_request')";

/// How often a node looks for deferred handlers to recover.
pub(crate) const RECOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the recovery leaves a deferred handler that has never been
/// leased to the node that admitted it, which runs it after its commit.
const UNCLAIMED_GRACE_SECONDS: i64 = 30;

/// One call by id, with its deadline.
pub(super) const CALL_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.id=$1";

/// The instance a query or signal names, in the target namespace.
const INSTANCE_SQL: &str = "SELECT current_run_id FROM workflow_instances WHERE id=$1 AND namespace=$2";

/// An update's state, read after its admission.
const UPDATE_SQL: &str = "SELECT id,workflow_run_id,status,outcome,rejection_reason FROM workflow_updates WHERE id=$1";

/// The binding kinds these handlers run.
pub(crate) fn workflow_bound(kind: Option<&str>) -> bool {
    matches!(kind, Some("workflow_run" | "workflow_signal" | "workflow_update" | "workflow_query"))
}

/// The key a call's signal or update is recorded under on its target: one
/// per call, in the key space no client request may use.
pub(super) fn target_key(call_id: &str) -> String {
    format!("{}service-call:{call_id}", crate::runtime::command_intent::WORKFLOW_SIGNAL_KEY_PREFIX)
}

/// The command context a call's signal, update or query records on its
/// target: the call, its caller and its principal.
pub(super) fn command_context(call: &Call) -> Value {
    let mut context = json!({
        "caller": {"type": "service_call", "label": "Service call"},
        "auth": {"status": "not_applicable", "method": "none"},
        "service_call": {"id": call.id, "namespace": call.namespace, "endpoint_name": call.endpoint_name,
            "service_name": call.service_name, "operation_name": call.operation_name,
            "caller_namespace": call.caller_namespace, "caller_workflow_instance_id": call.caller_instance,
            "caller_workflow_run_id": call.caller_run},
    });
    if let Some(subject) = &call.principal_subject {
        context["principal"] = json!({"subject": subject, "method": call.principal_method, "roles": array_value(&call.principal_roles),
            "tenant": call.principal_tenant});
    }
    context
}

/// The call a target command's context names, if any.
pub(crate) fn context_call(context: Option<&Value>) -> Option<&str> {
    context.and_then(|context| context["service_call"]["id"].as_str()).filter(|id| !id.is_empty())
}

/// What a workflow-bound handler reads besides its call and operation.
pub(crate) struct HandlerInput<'a> {
    /// The request: the authored `request_payload`, or the execute
    /// request's `arguments`, as one Avro blob.
    pub(crate) blob: Option<&'a str>,
    /// `target_workflow_instance_id`, which a signal, update or query
    /// binding without an instance falls back to.
    pub(crate) target_instance: Option<&'a str>,
    pub(crate) business_key: Option<&'a str>,
    /// The request's `queue` and `connection`, which an activity binding
    /// without its own falls back to.
    pub(crate) queue: Option<&'a str>,
    pub(crate) connection: Option<&'a str>,
    /// The start options a `workflow_run` binding without its own takes
    /// (`workflowStartOptions`): visibility labels, memo, search attributes
    /// and the duplicate start policy.
    pub(crate) labels: Option<&'a Value>,
    pub(crate) memo: Option<&'a Value>,
    pub(crate) search_attributes: Option<&'a Value>,
    pub(crate) duplicate_start_policy: Option<&'a str>,
    pub(crate) codec: Arc<Semaphore>,
    pub(crate) limits: crate::runtime::memo_limits::StructuralLimits,
    pub(crate) attempt: i64,
    pub(crate) max: i64,
}

/// A deferred handler a node runs after the call's transaction commits.
#[derive(Clone, Debug)]
pub(crate) struct Dispatch {
    pub(crate) call_id: String,
    pub(crate) kind: String,
    pub(crate) namespace: String,
    pub(crate) instance: String,
    pub(crate) name: String,
    pub(crate) blob: Option<String>,
    pub(crate) context: Value,
    /// A carrier delivery's fields (slice 4).
    pub(crate) carrier: Option<super::carriers::CarrierDispatch>,
}

/// A deferred handler's answer from its target.
#[derive(Debug)]
pub(crate) enum Dispatched {
    /// A query's answer, or an update's acceptance.
    Accepted(Value),
    /// The target's refusal, typed.
    Refused { reason: String, message: String, control_plane: Value },
    /// A carrier's answer, or its typed transport failure (slice 4), from
    /// the dispatch's claim with this count. A later claim (another node took
    /// over a lapsed lease) supersedes it, and it records nothing.
    Carrier(crate::runtime::invocable_http::Dispatched, i64),
}

/// A target's refusal as the handler's typed failure: a 4xx answer from the
/// path the handler runs through, or a timeout. Anything else is not the
/// target's answer, and fails the transaction it happened in.
pub(crate) fn refusal(error: RuntimeError, fallback: &str) -> std::result::Result<(String, String, Value), RuntimeError> {
    match error {
        RuntimeError::Protocol { status, response } if status.is_client_error() || status == StatusCode::GATEWAY_TIMEOUT => {
            let reason = string_from(at(&response, "reason")).unwrap_or_else(|| fallback.to_owned());
            let message = string_from(at(&response, "message")).unwrap_or_else(|| reason.clone());
            Ok((reason, message, response))
        }
        RuntimeError::Refused { status, reason } if status.is_client_error() => {
            Ok((reason.to_owned(), reason.to_owned(), json!({"reason": reason})))
        }
        other => Err(other),
    }
}

/// The handler's view of a target's answer, without its payloads
/// (`publicResult`).
fn public_result(result: &Value) -> Value {
    let mut result = result.clone();
    if let Value::Object(fields) = &mut result {
        for key in ["result", "result_envelope", "payload", "payload_blob", "arguments"] {
            fields.remove(key);
        }
        fields.retain(|_, value| !value.is_null());
    }
    result
}

/// `workflowResultEnvelope`: an answer's result envelope.
fn answer_envelope(answer: &Value) -> Option<Value> {
    let envelope = at(answer, "result_envelope");
    let codec = at(envelope, "codec").as_str().unwrap_or("avro");
    if let Some(blob) = at(envelope, "blob").as_str() {
        return Some(json!({"codec": codec, "blob": blob}));
    }
    if at(at(envelope, "external_storage"), "uri").is_string() {
        return Some(json!({"codec": codec, "external_storage": at(envelope, "external_storage")}));
    }
    None
}

/// Stores a result envelope on the call as `ServiceCallResultEnvelope`
/// reads it.
fn store_result(call: &mut Call, envelope: &Value) {
    let codec = at(envelope, "codec").as_str().unwrap_or("avro").to_owned();
    if let Some(blob) = at(envelope, "blob").as_str() {
        call.output_reference = None;
        call.metadata = merge_policy(&[&array_value(&call.metadata), &json!({"nexus_result": {"codec": codec, "blob": blob}})]);
    } else if let Some(storage) = at(envelope, "external_storage").as_object() {
        let mut reference = storage.clone();
        call.output_reference = reference.remove("uri").and_then(|uri| uri.as_str().map(str::to_owned));
        call.metadata = merge_policy(&[&array_value(&call.metadata), &json!({"nexus_result": {"codec": codec, "external_reference": reference}})]);
    }
    call.payload_codec = Some(codec);
}

/// `markCompleted`.
#[allow(clippy::too_many_arguments)]
fn mark_completed(call: &mut Call, kind: &str, reference: String, instance: Option<String>, run: Option<String>,
    update: Option<String>, metadata: Value, envelope: Option<&Value>)
{
    let now = crate::runtime::store::now();
    call.status = "completed".into();
    call.outcome = Some("completed".into());
    call.outcome_category = Some(category("completed").into());
    call.outcome_reason = Some("completed".into());
    call.outcome_message = None;
    call.outcome_metadata = Value::Null;
    call.binding_kind = Some(kind.into());
    call.target_reference = Some(reference);
    call.linked_instance = instance;
    call.linked_run = run;
    call.linked_update = update;
    call.metadata = merge_metadata(&call.metadata, &metadata);
    if let Some(envelope) = envelope {
        store_result(call, envelope);
    }
    call.started_at = call.started_at.or(Some(now));
    call.completed_at = call.completed_at.or(Some(now));
    call.failed_at = None;
    call.failure_message = None;
}

/// `markStarted`.
#[allow(clippy::too_many_arguments)]
fn mark_started(call: &mut Call, kind: &str, reference: String, instance: Option<String>, run: Option<String>,
    update: Option<String>, metadata: Value)
{
    call.binding_kind = Some(kind.into());
    call.target_reference = Some(reference);
    call.linked_instance = call.linked_instance.take().or(instance);
    call.linked_run = call.linked_run.take().or(run);
    call.linked_update = call.linked_update.take().or(update);
    call.metadata = merge_metadata(&call.metadata, &metadata);
    call.status = "started".into();
    call.outcome = Some("accepted".into());
    call.outcome_category = Some("accepted".into());
    call.outcome_reason = None;
    call.outcome_message = None;
    call.outcome_metadata = Value::Null;
    call.started_at = call.started_at.or_else(|| Some(crate::runtime::store::now()));
    call.failed_at = None;
    call.failure_message = None;
}

/// The call's metadata without its deferred handler.
fn without_dispatch(metadata: &Value) -> Value {
    let mut metadata = array_value(metadata);
    if let Value::Object(fields) = &mut metadata {
        fields.remove(DISPATCH);
    }
    if values(&metadata).is_empty() { Value::Null } else { php_document(metadata) }
}

/// The call's metadata with a deferred handler's `fields` merged in. The
/// `service_call_dispatch` that `fields` holds replaces the call's outright:
/// a recursive merge would keep any dispatch key it does not set, such as a
/// `lease_expires_at` that would hold the dispatch forever.
pub(super) fn deferred_metadata(metadata: &Value, fields: &Value) -> Value {
    merge_metadata(&without_dispatch(metadata), fields)
}

/// `LinkedServiceCallCloser::closeForTerminalEvent` for an update's
/// `UpdateCompleted`: its result completes the call, its failure fails it.
fn close_for_update(call: &mut Call, update_id: &str, run_id: &str, payload: &Value, closed_at: DateTime<Utc>) {
    call.linked_run = Some(run_id.to_owned());
    call.linked_update = Some(update_id.to_owned());
    call.target_reference = Some(update_id.to_owned());
    call.binding_kind = Some("workflow_update".into());
    call.metadata = without_dispatch(&call.metadata);
    let failed = !at(payload, "failure_id").is_null() || !at(payload, "exception_class").is_null() || !at(payload, "exception_type").is_null();
    if failed {
        let kind = string_from(at(payload, "exception_type")).or_else(|| string_from(at(payload, "exception_class")))
            .unwrap_or_else(|| "handler_failed".into());
        let message = string_from(at(payload, "message")).or_else(|| string_from(at(payload, "reason")))
            .unwrap_or_else(|| "handler_failed".into());
        call.status = "failed".into();
        call.outcome = Some("handler_failed".into());
        call.outcome_category = Some(category("handler_failed").into());
        call.outcome_reason = Some("handler_failed".into());
        call.outcome_message = Some(message.clone());
        call.failure_message = Some(message.clone());
        call.outcome_metadata = json!({"service_error_type": kind, "caller_observed_error_type": kind, "typed_error_message": message});
        call.failed_at = Some(closed_at);
    } else {
        call.status = "completed".into();
        call.outcome = Some("completed".into());
        call.outcome_category = Some(category("completed").into());
        call.outcome_reason = Some("completed".into());
        // The event keeps the result as a wire envelope.
        let result = match at(payload, "result") {
            Value::String(blob) => json!({"codec": "avro", "blob": blob}),
            other => other.clone(),
        };
        store_result(call, &result);
        call.completed_at = Some(closed_at);
    }
}

store_methods! {
    /// `dispatchHandlerAttempt` for a workflow-bound binding, in the call's
    /// transaction. Returns the handler's result. A deferred handler leaves
    /// the call accepted with its dispatch recorded.
    pub(crate) async fn run_workflow_handler(
        &self,
        tx: &mut Transaction<'_, DB>,
        call: &mut Call,
        operation: &Operation,
        input: &HandlerInput<'_>,
    ) -> Result<Value> {
        match binding_kind(operation.kind()) {
            Some("workflow_run") => self.start_target(tx, call, operation, input).await,
            Some("workflow_signal") => self.signal_target(tx, call, operation, input).await,
            Some("workflow_update") => self.update_target(tx, call, operation, input).await,
            Some("workflow_query") => self.query_handler_target(tx, call, operation, input).await,
            _ => Err(not_implemented()),
        }
    }

    /// The instance and the command name a signal, update or query binding
    /// names (`dispatchWorkflowSignal` and its siblings).
    fn command_target(operation: &Operation, input: &HandlerInput<'_>, names: [&str; 2]) -> (Option<String>, String) {
        let binding = array_value(operation.document("handler_binding"));
        let instance = binding_string(&binding, &["workflow_instance_id", "instance_id", "target_instance_id"])
            .or_else(|| input.target_instance.and_then(|instance| string_from(&json!(instance))));
        let name = binding_string(&binding, &names)
            .or_else(|| operation.target().and_then(|target| string_from(&json!(target))))
            .unwrap_or_else(|| operation.row.name.clone());
        (instance, name)
    }

    /// The request's arguments, or none.
    async fn request_arguments(input: &HandlerInput<'_>) -> Result<String> {
        match input.blob {
            Some(blob) => Ok(blob.to_owned()),
            None => crate::runtime::queries::empty_arguments(input.codec.clone()).await,
        }
    }

    /// `dispatchWorkflowRun`: one attempt to start the target run in the
    /// target namespace, recorded on the call. Returns the handler result.
    async fn start_target(&self, tx: &mut Transaction<'_, DB>, call: &mut Call, operation: &Operation, input: &HandlerInput<'_>) -> Result<Value> {
        let binding = array_value(operation.document("handler_binding"));
        let (attempt, max) = (input.attempt, input.max);
        let target = operation.target().and_then(|target| string_from(&json!(target)));
        let Some(workflow_type) = binding_string(&binding, &["workflow_type", "workflow_class", "type"]).or(target) else {
            return Self::handler_failure(&mut **tx, call, "handler_target_missing", "Workflow start binding has no workflow type.", attempt, max).await;
        };
        let instance = binding_string(&binding, &["workflow_instance_id", "instance_id"]).unwrap_or_else(crate::runtime::store::id);
        let mut body = json!({"workflow_id": instance, "workflow_type": workflow_type,
            "task_queue": binding_string(&binding, &["queue"]).unwrap_or_else(|| "default".into())});
        if let Some(key) = binding_string(&binding, &["business_key"]).or_else(|| input.business_key.map(str::to_owned)) {
            body["business_key"] = json!(key);
        }
        for timeout in ["execution_timeout_seconds", "run_timeout_seconds"] {
            if let Some(seconds) = at(&binding, timeout).as_i64() {
                body[timeout] = json!(seconds);
            }
        }
        // `workflowStartOptions`: the binding's start options, else the
        // request's. `return_existing_active` links a running instance the
        // binding names instead of refusing the duplicate.
        let option = |key: &str, requested: Option<&Value>| match at(&binding, key) {
            Value::Null => requested.filter(|value| value.is_object() || value.is_array()).cloned(),
            value => (value.is_object() || value.is_array()).then(|| value.clone()),
        };
        let labels = option("labels", input.labels);
        let memo = option("memo", input.memo);
        let attributes = option("search_attributes", input.search_attributes);
        if binding_string(&binding, &["duplicate_start_policy"]).as_deref().or(input.duplicate_start_policy) == Some("return_existing_active") {
            body["duplicate_policy"] = json!("use-existing");
        }
        let namespace = call.target_namespace.clone().unwrap_or_default();
        let prepared = match &memo {
            Some(memo) => crate::runtime::memos::prepare_initial(input.codec.clone(), memo.clone()).await.map(Some),
            None => Ok(None),
        };
        let validated = match &attributes {
            Some(attributes) => Self::validate_start_search_attributes(tx, &namespace, attributes).await,
            None => Ok(None),
        };
        let (prepared, validated) = match (prepared, validated) {
            (Ok(prepared), Ok(validated)) => (prepared, validated),
            (Err(error), _) | (_, Err(error)) => {
                let (_, message, _) = refusal(error, "workflow_start_exception")?;
                return Self::handler_failure(&mut **tx, call, "workflow_start_exception", &message, attempt, max).await;
            }
        };
        if let Some(memo) = &memo {
            body["memo"] = memo.clone();
        }
        if let Some(attributes) = &attributes {
            body["search_attributes"] = attributes.clone();
        }
        let metadata = crate::runtime::store::StartMetadata { memo: prepared.as_ref(), search_attributes: validated.as_ref(),
            instance_id: None, labels: labels.as_ref() };
        // A request without arguments starts the run with none.
        let arguments = Self::request_arguments(input).await?;
        let started = Self::start_in(tx, &body, &namespace, metadata, Some(&arguments), None, self.worker_stale_after_seconds).await;
        let failure = match started {
            Ok(started) if started["outcome"] == "started_new" || started["outcome"] == "returned_existing_active" => {
                // `markStarted`.
                let run_id = string_from(&started["run_id"]);
                call.status = "started".into();
                call.outcome = Some("accepted".into());
                call.outcome_category = Some("accepted".into());
                call.binding_kind = Some("workflow_run".into());
                call.target_reference = run_id.clone().or_else(|| Some(workflow_type.clone()));
                call.linked_instance = string_from(&started["workflow_id"]);
                call.linked_run = run_id;
                call.linked_update = None;
                call.started_at = Some(crate::runtime::store::now());
                let control_plane = json!({"started": true, "workflow_instance_id": started["workflow_id"],
                    "workflow_run_id": started["run_id"], "workflow_type": workflow_type, "namespace": started["namespace"],
                    "outcome": started["outcome"]});
                call.metadata = merge_metadata(&call.metadata, &json!({"workflow_type": workflow_type, "control_plane": control_plane}));
                Self::save_service_call(&mut **tx, call).await?;
                let mut result = json!({"accepted": true, "kind": "workflow_run"});
                for (key, value) in control_plane.as_object().expect("an object") {
                    result[key] = value.clone();
                }
                return Ok(result);
            }
            Ok(refused) => (string_from(&refused["reason"]).unwrap_or_else(|| "workflow_start_rejected".into()),
                string_from(&refused["message"]).unwrap_or_else(|| "The target workflow start was rejected.".into())),
            Err(RuntimeError::Protocol { response, .. }) => ("workflow_start_exception".into(),
                string_from(&response["message"]).or_else(|| string_from(&response["reason"])).unwrap_or_else(|| "workflow_start_exception".into())),
            Err(RuntimeError::Refused { reason, .. }) => ("workflow_start_exception".into(), reason.into()),
            Err(error) => return Err(error),
        };
        Self::handler_failure(&mut **tx, call, &failure.0, &failure.1, attempt, max).await
    }

    /// `dispatchWorkflowSignal`: the signal is admitted on the target's
    /// current run in this transaction, and the call completes when it is.
    async fn signal_target(&self, tx: &mut Transaction<'_, DB>, call: &mut Call, operation: &Operation, input: &HandlerInput<'_>) -> Result<Value> {
        let (attempt, max) = (input.attempt, input.max);
        let (instance, name) = Self::command_target(operation, input, ["signal_name", "name"]);
        let Some(instance) = instance else {
            return Self::handler_failure(&mut **tx, call, "handler_target_missing", "Workflow signal binding has no workflow instance id.", attempt, max).await;
        };
        let arguments = Self::request_arguments(input).await?;
        let prepared = match crate::runtime::store::prepare_control_arguments(input.codec.clone(), name.clone(), arguments,
            "invalid_signal_arguments", true).await
        {
            Ok(prepared) => crate::runtime::signal_payloads::PreparedSignal::Plain(prepared),
            Err(error) => {
                let (_, message, _) = refusal(error, "invalid_signal_arguments")?;
                return Self::handler_failure(&mut **tx, call, "workflow_signal_exception", &message, attempt, max).await;
            }
        };
        let namespace = call.target_namespace.clone().unwrap_or_default();
        let target = self.in_namespace(&namespace);
        let context = command_context(call);
        let resolution = target.deliver_external(tx, &instance, None, &name, &prepared, input.codec.clone(), input.limits, &context,
            &target_key(&call.id), "control_plane").await?;
        let control_plane = public_result(&json!({"accepted": resolution.outcome == "delivered", "workflow_instance_id": instance,
            "workflow_id": instance, "run_id": resolution.target_run, "signal_name": name, "outcome": resolution.outcome,
            "workflow_command_id": resolution.target_command, "workflow_signal_id": resolution.target_signal,
            "reason": resolution.reason, "message": resolution.message}));
        if resolution.outcome != "delivered" {
            let reason = resolution.reason.clone().unwrap_or_else(|| "workflow_signal_rejected".into());
            let message = resolution.message.clone().unwrap_or_else(|| reason.clone());
            call.metadata = merge_metadata(&call.metadata, &json!({"control_plane": control_plane}));
            return Self::handler_failure(&mut **tx, call, &reason, &message, attempt, max).await;
        }
        // `Serializer::serializeWithCodec($codec, null)`.
        let null_blob = crate::runtime::queries::encode_arguments(input.codec.clone(), crate::codec::Value::Null).await?;
        let reference = resolution.target_command.clone().unwrap_or_else(|| name.clone());
        mark_completed(call, "workflow_signal", reference, Some(instance), resolution.target_run.clone(), None,
            json!({"signal_name": name, "control_plane": control_plane}), Some(&json!({"codec": "avro", "blob": null_blob})));
        Self::save_service_call(&mut **tx, call).await?;
        let mut result = json!({"accepted": true, "kind": "workflow_signal"});
        for (key, value) in control_plane.as_object().cloned().unwrap_or_default() {
            result[key] = value;
        }
        Ok(result)
    }

    /// `dispatchWorkflowUpdate` inside a transaction: the update is
    /// admitted on the target's current run, waiting for acceptance only.
    /// Its `UpdateCompleted` closes the call.
    async fn update_target(&self, tx: &mut Transaction<'_, DB>, call: &mut Call, operation: &Operation, input: &HandlerInput<'_>) -> Result<Value> {
        use crate::runtime::updates::{PreparedUpdate, UpdateAdmission, UpdateAdmitted};
        let (attempt, max) = (input.attempt, input.max);
        let (instance, name) = Self::command_target(operation, input, ["update_name", "name"]);
        let Some(instance) = instance else {
            return Self::handler_failure(&mut **tx, call, "handler_target_missing", "Workflow update binding has no workflow instance id.", attempt, max).await;
        };
        let arguments = Self::request_arguments(input).await?;
        let prepared = match crate::runtime::store::prepare_control_arguments(input.codec.clone(), name.clone(), arguments,
            "invalid_update_arguments", true).await
        {
            Ok(prepared) => PreparedUpdate::Plain(prepared),
            Err(error) => {
                let (_, message, _) = refusal(error, "invalid_update_arguments")?;
                return Self::handler_failure(&mut **tx, call, "workflow_update_exception", &message, attempt, max).await;
            }
        };
        let namespace = call.target_namespace.clone().unwrap_or_default();
        let target = self.in_namespace(&namespace);
        let context = command_context(call);
        let key = target_key(&call.id);
        let digest = prepared.digest(&name, None);
        let admission = UpdateAdmission { workflow_id: &instance, selected_run: None, name: &name, prepared: &prepared,
            context: Some(&context), codec: input.codec.clone(), limits: input.limits, external: None, approval: None, bridge: None,
            trace_parent: None, key: Some(&key), request_id: Some(&key), digest: Some(&digest), wait_for: "accepted" };
        let admitted = match target.admit_update_in(tx, &admission).await {
            Ok(admitted) => admitted,
            Err(error) => {
                let (reason, message, response) = refusal(error, "workflow_update_rejected")?;
                call.metadata = merge_metadata(&call.metadata, &json!({"update_name": name, "control_plane": public_result(&response)}));
                return Self::handler_failure(&mut **tx, call, &reason, &message, attempt, max).await;
            }
        };
        let update_id = match admitted {
            UpdateAdmitted::Accepted { update_id, .. } => update_id,
            UpdateAdmitted::Rejected { update_id, outcome } => {
                let update = Self::query(UPDATE_SQL).bind(update_id.as_str()).fetch_one(&mut **tx).await?;
                let reason = DB::optional_string(&update, "rejection_reason")?.unwrap_or_else(|| "workflow_update_rejected".into());
                let message = format!("Workflow [{instance}] rejected update [{name}]: {reason}.");
                call.metadata = merge_metadata(&call.metadata, &json!({"update_name": name, "control_plane": {"accepted": false,
                    "workflow_instance_id": instance, "update_id": update_id, "update_status": "rejected", "outcome": outcome,
                    "reason": reason}}));
                return Self::handler_failure(&mut **tx, call, &reason, &message, attempt, max).await;
            }
            UpdateAdmitted::Answer(_, response) => {
                let reason = string_from(at(&response, "reason")).unwrap_or_else(|| "workflow_update_rejected".into());
                let message = string_from(at(&response, "message")).unwrap_or_else(|| reason.clone());
                call.metadata = merge_metadata(&call.metadata, &json!({"update_name": name, "control_plane": public_result(&response)}));
                return Self::handler_failure(&mut **tx, call, &reason, &message, attempt, max).await;
            }
            UpdateAdmitted::Validate(_) => {
                // The validator must decide outside this transaction.
                return Self::defer(tx, call, "workflow_update", &instance, &name, input.blob, None).await;
            }
        };
        let update = Self::query(UPDATE_SQL).bind(update_id.as_str()).fetch_one(&mut **tx).await?;
        let run = DB::string(&update, "workflow_run_id")?;
        let control_plane = json!({"accepted": true, "workflow_instance_id": instance, "workflow_id": instance, "run_id": run,
            "update_id": update_id, "update_name": name, "update_status": DB::string(&update, "status")?});
        mark_started(call, "workflow_update", update_id.clone(), Some(instance), Some(run), Some(update_id),
            json!({"update_name": name, "control_plane": control_plane}));
        Self::save_service_call(&mut **tx, call).await?;
        let mut result = json!({"accepted": true, "kind": "workflow_update"});
        for (key, value) in control_plane.as_object().cloned().unwrap_or_default() {
            result[key] = value;
        }
        Ok(result)
    }

    /// `dispatchWorkflowQuery`: the instance must exist in the target
    /// namespace. The query itself runs after commit.
    async fn query_handler_target(&self, tx: &mut Transaction<'_, DB>, call: &mut Call, operation: &Operation, input: &HandlerInput<'_>) -> Result<Value> {
        let (attempt, max) = (input.attempt, input.max);
        let (instance, name) = Self::command_target(operation, input, ["query_name", "name"]);
        let Some(instance) = instance else {
            return Self::handler_failure(&mut **tx, call, "handler_target_missing", "Workflow query binding has no workflow instance id.", attempt, max).await;
        };
        let namespace = call.target_namespace.clone().unwrap_or_default();
        let Some(found) = Self::query(INSTANCE_SQL).bind(instance.as_str()).bind(namespace.as_str()).fetch_optional(&mut **tx).await? else {
            let message = format!("Workflow instance [{instance}] was not found in namespace [{namespace}].");
            call.metadata = merge_metadata(&call.metadata, &json!({"query_name": name}));
            return Self::handler_failure(&mut **tx, call, "instance_not_found", &message, attempt, max).await;
        };
        let run = DB::optional_string(&found, "current_run_id")?;
        Self::defer(tx, call, "workflow_query", &instance, &name, input.blob, run).await
    }

    /// Records a deferred handler on the call, which stays accepted. The
    /// dispatch replaces any `service_call_dispatch` already in the call's
    /// metadata outright: a merge would keep a key such as
    /// `lease_expires_at` from elsewhere.
    async fn defer(tx: &mut Transaction<'_, DB>, call: &mut Call, kind: &str, instance: &str, name: &str, blob: Option<&str>,
        run: Option<String>) -> Result<Value>
    {
        let label = if kind == "workflow_query" { "query_name" } else { "update_name" };
        call.binding_kind = Some(kind.into());
        call.target_reference = Some(run.clone().unwrap_or_else(|| instance.to_owned()));
        call.linked_instance = Some(instance.to_owned());
        call.linked_run = run;
        call.metadata = deferred_metadata(&call.metadata, &json!({label: name, DISPATCH: {"kind": kind,
            "workflow_instance_id": instance, "name": name, "request_payload": blob, "attempts": 0}}));
        Self::save_service_call(&mut **tx, call).await?;
        Ok(json!({"accepted": true, "kind": kind, "workflow_instance_id": instance, label: name, "dispatch": "after_commit"}))
    }

    /// The deferred calls a caller run admitted.
    pub(crate) async fn deferred_service_calls(&self, caller_run: &str) -> Result<Vec<String>> {
        let rows = Self::query(DEFERRED_SQL).bind(caller_run).fetch_all(&self.pool).await?;
        let mut ids = Vec::new();
        for row in rows {
            let metadata = DB::optional_document_row(&row, "metadata")?.unwrap_or(Value::Null);
            if at(&metadata, DISPATCH).is_object() {
                ids.push(DB::string(&row, "id")?);
            }
        }
        Ok(ids)
    }

    /// The deferred calls the periodic recovery runs, in every namespace:
    /// those whose lease has lapsed, and those never leased once the node
    /// that admitted them has had its turn. A live lease is left to its
    /// holder. Nothing is read under storage pressure.
    pub(crate) async fn recoverable_service_calls(&self) -> Result<Vec<String>> {
        if !self.storage_admission.snapshot().accepts_new_work() {
            return Ok(Vec::new());
        }
        let now = crate::runtime::store::now();
        let rows = Self::query(RECOVERABLE_SQL).fetch_all(&self.pool).await?;
        let mut ids = Vec::new();
        for row in rows {
            let metadata = DB::optional_document_row(&row, "metadata")?.unwrap_or(Value::Null);
            let dispatch = at(&metadata, DISPATCH);
            if !dispatch.is_object() {
                continue;
            }
            let due = match at(dispatch, "lease_expires_at").as_str() {
                Some(lease) => DateTime::parse_from_rfc3339(lease).is_ok_and(|lease| lease <= now),
                None => DB::optional_instant(&row, "updated_at")?
                    .is_none_or(|updated| updated <= now - chrono::Duration::seconds(UNCLAIMED_GRACE_SECONDS)),
            };
            if due {
                ids.push(DB::string(&row, "id")?);
            }
        }
        Ok(ids)
    }

    /// Takes a deferred handler's lease, under the transition lock. None
    /// when the call is closed, holds no deferred handler, or another
    /// dispatch holds a live lease.
    pub(crate) async fn claim_service_call_dispatch(&self, call_id: &str, lease_seconds: i64) -> Result<Option<Dispatch>> {
        let mut tx = self.begin().await?;
        let Some(row) = Self::query(CALL_SQL).bind(call_id).fetch_optional(&mut *tx).await? else {
            return Ok(None);
        };
        let mut call = Self::service_call_row(&row)?;
        let now = crate::runtime::store::now();
        if call.expire(now) {
            call.metadata = without_dispatch(&call.metadata);
            Self::save_service_call(&mut tx, &mut call).await?;
            Self::deliver_service_call(&mut tx, &call).await?;
            tx.commit().await?;
            return Ok(None);
        }
        let dispatch = at(&call.metadata, DISPATCH).clone();
        if !call.is_open() || !dispatch.is_object() {
            return Ok(None);
        }
        let leased = at(&dispatch, "lease_expires_at").as_str()
            .and_then(|lease| DateTime::parse_from_rfc3339(lease).ok())
            .is_some_and(|lease| lease > now);
        if leased {
            return Ok(None);
        }
        let attempts = at(&dispatch, "attempts").as_i64().unwrap_or(0) + 1;
        let kind = string_from(at(&dispatch, "kind")).unwrap_or_default();
        // A carrier delivery holds its call for the carrier's whole budget.
        let lease_seconds = match kind.as_str() {
            super::carriers::KIND => string_from(at(&dispatch, "carrier")).and_then(|name| self.carriers().named(&name))
                .map_or(lease_seconds, |carrier| super::carriers::lease_seconds(&carrier)),
            _ => lease_seconds,
        };
        let carrier = (kind == super::carriers::KIND).then(|| super::carriers::claimed(&call, &dispatch, attempts));
        let mut renewed = dispatch.clone();
        renewed["attempts"] = json!(attempts);
        renewed["lease_expires_at"] = micros(Some(now + chrono::Duration::seconds(lease_seconds)));
        call.metadata = merge_policy(&[&array_value(&call.metadata), &json!({DISPATCH: renewed})]);
        Self::save_service_call(&mut tx, &mut call).await?;
        tx.commit().await?;
        Ok(Some(Dispatch {
            call_id: call.id.clone(),
            kind,
            namespace: call.target_namespace.clone().unwrap_or_default(),
            instance: string_from(at(&dispatch, "workflow_instance_id")).unwrap_or_default(),
            name: string_from(at(&dispatch, "name")).unwrap_or_default(),
            blob: string_from(at(&dispatch, "request_payload")),
            context: command_context(&call),
            carrier,
        }))
    }

    /// Records a deferred handler's answer on its call and delivers a
    /// closed call to its caller.
    pub(crate) async fn finish_service_call_dispatch(&self, call_id: &str, dispatched: Dispatched) -> Result<()> {
        let mut tx = self.begin().await?;
        let Some(row) = Self::query(CALL_SQL).bind(call_id).fetch_optional(&mut *tx).await? else {
            return Ok(());
        };
        let mut call = Self::service_call_row(&row)?;
        let attempted = call.updated_at.unwrap_or_else(crate::runtime::store::now);
        if !call.is_open() || !at(&call.metadata, DISPATCH).is_object() {
            return Ok(());
        }
        if let Dispatched::Carrier(_, claims) = &dispatched
            && at(at(&call.metadata, DISPATCH), "attempts").as_i64() != Some(*claims)
        {
            return Ok(());
        }
        let kind = string_from(at(at(&call.metadata, DISPATCH), "kind")).unwrap_or_default();
        let name = string_from(at(at(&call.metadata, DISPATCH), "name")).unwrap_or_default();
        let instance = string_from(at(at(&call.metadata, DISPATCH), "workflow_instance_id"));
        call.metadata = without_dispatch(&call.metadata);
        let result = if call.expire(crate::runtime::store::now()) {
            json!({"accepted": false, "kind": kind, "reason": call.outcome_reason, "retry_scheduled": false})
        } else {
            match dispatched {
                Dispatched::Carrier(sent, _) => {
                    use crate::runtime::invocable_http::Outcome;
                    let carrier = string_from(at(at(&call.metadata, "carrier_delivery"), "carrier"))
                        .or_else(|| string_from(at(&call.metadata, "carrier")));
                    let mut delivery = json!({"carrier": carrier, "deliveries": sent.deliveries, "http_status": sent.http_status,
                        "duration_ms": sent.duration_ms, "result": sent.result()});
                    let reference = call.target_reference.clone().unwrap_or_else(|| call.id.clone());
                    match sent.outcome {
                        Outcome::Succeeded(envelope) => {
                            let linked = call.linked_instance.clone();
                            mark_completed(&mut call, "invocable_carrier_request", reference.clone(), linked, None, None,
                                json!({"carrier_delivery": delivery}), envelope.as_ref());
                            Self::save_service_call(&mut tx, &mut call).await?;
                            json!({"accepted": true, "kind": "invocable_carrier_request", "carrier_request_id": reference})
                        }
                        Outcome::Failed { reason, message, details } => {
                            if let Value::Object(details) = details {
                                for (key, value) in details {
                                    delivery[key] = value;
                                }
                            }
                            call.metadata = merge_metadata(&call.metadata, &json!({"carrier_delivery": delivery}));
                            Self::handler_failure(&mut tx, &mut call, &reason, &message, 1, 1).await?
                        }
                    }
                }
                Dispatched::Accepted(answer) if kind == "workflow_query" => {
                    let run = string_from(at(&answer, "run_id"));
                    let control_plane = public_result(&answer);
                    let reference = run.clone().or_else(|| instance.clone()).unwrap_or_default();
                    mark_completed(&mut call, "workflow_query", reference, instance, run, None,
                        json!({"query_name": name, "control_plane": control_plane}), answer_envelope(&answer).as_ref());
                    Self::save_service_call(&mut tx, &mut call).await?;
                    let mut result = json!({"accepted": true, "kind": "workflow_query"});
                    for (key, value) in control_plane.as_object().cloned().unwrap_or_default() {
                        result[key] = value;
                    }
                    result
                }
                Dispatched::Accepted(answer) => {
                    // An update the validator approved: linked, and closed
                    // by its outcome.
                    let update_id = string_from(at(&answer, "update_id")).unwrap_or_default();
                    let run = string_from(at(&answer, "run_id"));
                    let control_plane = public_result(&answer);
                    mark_started(&mut call, "workflow_update", update_id.clone(), instance, run.clone(), Some(update_id.clone()),
                        json!({"update_name": name, "control_plane": control_plane}));
                    Self::save_service_call(&mut tx, &mut call).await?;
                    let mut result = json!({"accepted": true, "kind": "workflow_update"});
                    for (key, value) in control_plane.as_object().cloned().unwrap_or_default() {
                        result[key] = value;
                    }
                    result
                }
                Dispatched::Refused { reason, message, control_plane } => {
                    call.metadata = merge_metadata(&call.metadata, &json!({"control_plane": public_result(&control_plane)}));
                    Self::handler_failure(&mut tx, &mut call, &reason, &message, 1, 1).await?
                }
            }
        };
        Self::save_service_call(&mut tx, &mut call).await?;
        let entry = Self::attempt_entry(&call, &result, 1, attempted, false, None);
        Self::record_attempt(&mut tx, &mut call, entry).await?;
        Self::deliver_service_call(&mut tx, &call).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(())
    }

    /// `LinkedServiceCallCloser` for `UpdateCompleted`: the call an update's
    /// command context names closes with the update, in the update's
    /// transaction, and its caller receives the outcome.
    pub(crate) async fn close_update_service_call(
        tx: &mut Transaction<'_, DB>,
        context: Option<&Value>,
        update_id: &str,
        run_id: &str,
        payload: &Value,
    ) -> Result<()> {
        let Some(call_id) = context_call(context) else {
            return Ok(());
        };
        let Some(row) = Self::query(CALL_SQL).bind(call_id).fetch_optional(&mut **tx).await? else {
            return Ok(());
        };
        let mut call = Self::service_call_row(&row)?;
        if !call.is_open() {
            return Ok(());
        }
        let closed_at = crate::runtime::store::now();
        if call.expire(closed_at) {
            call.metadata = without_dispatch(&call.metadata);
        } else {
            close_for_update(&mut call, update_id, run_id, payload, closed_at);
        }
        Self::save_service_call(&mut **tx, &mut call).await?;
        Self::deliver_service_call(tx, &call).await
    }

    /// Waits up to `seconds` for a call to close, as an update route's
    /// completion wait does.
    pub(crate) async fn await_service_call(&self, call_id: &str, seconds: i64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(u64::try_from(seconds.max(0)).unwrap_or(0));
        loop {
            let wake = self.wake.notified();
            let row = Self::query("SELECT status FROM workflow_service_calls WHERE id=$1").bind(call_id).fetch_optional(&self.pool).await?;
            let open = row.map(|row| DB::string(&row, "status")).transpose()?
                .is_some_and(|status| matches!(status.as_str(), "pending" | "accepted" | "started"));
            if !open || tokio::time::Instant::now() >= deadline || self.stopping() {
                return Ok(());
            }
            tokio::select! {
                _ = wake => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
    }
}

impl crate::runtime::Runtime {
    /// How long one deferred dispatch holds its call: the query wait, or a
    /// validator's, with a margin.
    fn dispatch_lease_seconds(&self) -> i64 {
        self.queries.timeout_seconds.max(60) + 30
    }

    /// Runs one call's deferred handler through its target namespace's own
    /// route path, then records the answer. A call another dispatch holds,
    /// or one already closed, is left alone: the answer is whether this
    /// dispatch ran. A storage failure after the lease is taken leaves the
    /// call to the periodic recovery once the lease lapses.
    pub(crate) async fn dispatch_service_call(&self, call_id: &str) -> Result<bool> {
        // Slice 4: a carrier dispatch is re-checked against the configuration
        // and takes its delivery slots before it is claimed. One whose
        // deadline has passed goes straight to the claim, which expires it.
        let mut carrier = None;
        if let Some(target) = self.carrier_dispatch_target(call_id).await?
            && !target.expired
        {
            let Some(held) = self.carrier_before_claim(call_id, &target).await else {
                return Ok(false);
            };
            carrier = Some(held);
        }
        let Some(dispatch) = self.claim_service_call_dispatch(call_id, self.dispatch_lease_seconds()).await? else {
            return Ok(false);
        };
        if let Some(carrier_dispatch) = &dispatch.carrier {
            // A carrier dispatch is only created at admission, before this
            // read, so a claim always finds the carrier checked above. If it
            // did not, the claim's lease lapses and recovery sends it.
            let Some((carrier, _slots)) = &carrier else {
                return Ok(false);
            };
            let sent = self.send_carrier_dispatch(&dispatch, carrier_dispatch, carrier).await?;
            self.finish_service_call_dispatch(&dispatch.call_id, sent).await?;
            return Ok(true);
        }
        let target = self.in_namespace(&dispatch.namespace);
        let input = match &dispatch.blob {
            Some(blob) => json!({"input": {"codec": "avro", "blob": blob}}),
            None => json!({}),
        };
        let answered = if dispatch.kind == "workflow_query" {
            target.query_workflow(&dispatch.instance, None, &dispatch.name, input, Some(dispatch.context.clone())).await
        } else {
            let mut body = input;
            body["request_id"] = json!(target_key(&dispatch.call_id));
            body["wait_for"] = json!("accepted");
            target.update_workflow(&dispatch.instance, None, &dispatch.name, body, Some(dispatch.context.clone()), None).await
        };
        let fallback = if dispatch.kind == "workflow_query" { "workflow_query_rejected" } else { "workflow_update_rejected" };
        let dispatched = match answered {
            Ok((status, answer)) if status.is_success() && answer["accepted"] != json!(false) => Dispatched::Accepted(answer),
            Ok((_, answer)) => {
                let reason = string_from(at(&answer, "reason")).or_else(|| string_from(at(&answer, "rejection_reason")))
                    .unwrap_or_else(|| fallback.to_owned());
                let message = string_from(at(&answer, "message")).unwrap_or_else(|| reason.clone());
                Dispatched::Refused { reason, message, control_plane: answer }
            }
            // After commit, any refusal from the route is the target's answer:
            // only a storage failure leaves the dispatch to be recovered.
            Err(RuntimeError::Protocol { response, .. }) => {
                let reason = string_from(at(&response, "reason")).unwrap_or_else(|| fallback.to_owned());
                let message = string_from(at(&response, "message")).unwrap_or_else(|| reason.clone());
                Dispatched::Refused { reason, message, control_plane: response }
            }
            Err(RuntimeError::Refused { reason, .. }) => {
                Dispatched::Refused { reason: reason.to_owned(), message: reason.to_owned(), control_plane: json!({"reason": reason}) }
            }
            Err(error) => return Err(error),
        };
        self.finish_service_call_dispatch(&dispatch.call_id, dispatched).await?;
        Ok(true)
    }

    /// How long a client request waits for a deferred handler another
    /// dispatch holds.
    pub(crate) fn dispatch_wait_seconds(&self) -> i64 {
        self.dispatch_lease_seconds()
    }

    /// Runs, off the request, the deferred handlers a caller's completion
    /// admitted.
    pub(crate) fn spawn_service_call_dispatches(&self, caller_run: String) {
        let runtime = self.clone();
        tokio::spawn(async move {
            match runtime.deferred_service_calls(&caller_run).await {
                Ok(calls) => runtime.spawn_dispatches(calls),
                Err(error) => eprintln!("service_call_dispatch_failed: {error}"),
            }
        });
    }

    /// One pass of the periodic recovery: every deferred handler whose lease
    /// has lapsed, or that was never leased, runs again off the pass. The
    /// lease, taken under the transition lock, lets one node run it.
    pub(crate) async fn recover_service_call_dispatches(&self) {
        match self.recoverable_service_calls().await {
            Ok(calls) => self.spawn_dispatches(calls),
            Err(error) => eprintln!("service_call_dispatch_recovery_failed: {error}"),
        }
    }

    /// One recovery pass whose dispatches are awaited (tests).
    #[cfg(debug_assertions)]
    pub(crate) async fn recover_service_call_dispatches_and_wait(&self) {
        let calls = match self.recoverable_service_calls().await {
            Ok(calls) => calls,
            Err(error) => return eprintln!("service_call_dispatch_recovery_failed: {error}"),
        };
        let dispatches = calls.into_iter().map(|call| {
            let runtime = self.clone();
            tokio::spawn(async move { runtime.dispatch_service_call(&call).await })
        }).collect::<Vec<_>>();
        for dispatch in dispatches {
            if let Ok(Err(error)) = dispatch.await {
                eprintln!("service_call_dispatch_failed: {error}");
            }
        }
    }

    pub(crate) fn spawn_dispatches(&self, calls: Vec<String>) {
        for call in calls {
            let runtime = self.clone();
            tokio::spawn(async move {
                if let Err(error) = runtime.dispatch_service_call(&call).await {
                    eprintln!("service_call_dispatch_failed: {error}");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend::Backend;

    #[test]
    fn mysql_converts_the_handler_statements() {
        for (sql, positions) in [(DEFERRED_SQL, 1), (RECOVERABLE_SQL, 0), (CALL_SQL, 1), (INSTANCE_SQL, 2), (UPDATE_SQL, 1)] {
            assert_eq!(sqlx::MySql::statement(sql).matches('?').count(), positions, "{sql}");
        }
    }

    #[test]
    fn targets_keys_and_contexts_name_the_call() {
        assert_eq!(target_key("01call"), "workflow-signal:service-call:01call");
        let call = Call { id: "01call".into(), caller_run: Some("run-1".into()), principal_subject: Some("worker".into()),
            ..Call::default() };
        let context = command_context(&call);
        assert_eq!(context_call(Some(&context)), Some("01call"));
        assert_eq!(context["service_call"]["caller_workflow_run_id"], "run-1");
        assert_eq!(context["principal"]["subject"], "worker");
        assert_eq!(context_call(Some(&json!({"caller": {"type": "http"}}))), None);
        assert!(workflow_bound(Some("workflow_query")) && !workflow_bound(Some("activity_execution")) && !workflow_bound(None));
    }

    #[test]
    fn an_update_outcome_closes_its_call_as_the_closer_does() {
        let at = crate::runtime::store::now();
        let mut completed = Call { id: "c".into(), status: "started".into(), ..Call::default() };
        close_for_update(&mut completed, "u1", "r1", &json!({"update_id": "u1", "result": {"codec": "avro", "blob": "AA=="}}), at);
        assert_eq!((completed.status.as_str(), completed.outcome.as_deref(), completed.linked_update.as_deref(),
            completed.target_reference.as_deref()), ("completed", Some("completed"), Some("u1"), Some("u1")));
        assert_eq!(result_envelope(&completed), json!({"codec": "avro", "blob": "AA=="}));
        let mut failed = Call { id: "c".into(), status: "started".into(), ..Call::default() };
        close_for_update(&mut failed, "u1", "r1", &json!({"failure_id": "f", "exception_type": "declined",
            "exception_class": "App\\Declined", "message": "No."}), at);
        assert_eq!((failed.status.as_str(), failed.outcome.as_deref(), failed.failure_message.as_deref()),
            ("failed", Some("handler_failed"), Some("No.")));
        assert_eq!(failed.outcome_metadata["caller_observed_error_type"], "declined");
        assert_eq!(without_dispatch(&json!({DISPATCH: {"kind": "workflow_query"}})), Value::Null);
    }

    #[test]
    fn a_deferred_handlers_dispatch_replaces_any_already_in_the_metadata() {
        // No stale lease or kind survives, as it would a recursive merge.
        let stale = json!({"trace": "t-1", DISPATCH: {"kind": "workflow_query", "lease_expires_at": "2999-01-01T00:00:00.000000Z",
            "attempts": 4, "extra": true}});
        let fresh = json!({"kind": "invocable_http", "carrier": "billing", "attempts": 0});
        let deferred = deferred_metadata(&stale, &json!({"carrier": "billing", DISPATCH: fresh.clone()}));
        assert_eq!(deferred, json!({"trace": "t-1", "carrier": "billing", DISPATCH: fresh}));
    }

    #[test]
    fn answers_and_refusals_are_typed() {
        assert_eq!(answer_envelope(&json!({"result_envelope": {"codec": "avro", "blob": "AQ=="}})),
            Some(json!({"codec": "avro", "blob": "AQ=="})));
        assert_eq!(answer_envelope(&json!({"result": null})), None);
        assert_eq!(public_result(&json!({"result": 1, "result_envelope": {}, "run_id": "r", "reason": null})), json!({"run_id": "r"}));
        let refused = refusal(RuntimeError::Refused { status: StatusCode::NOT_FOUND, reason: "instance_not_found" }, "x").unwrap();
        assert_eq!((refused.0.as_str(), refused.1.as_str()), ("instance_not_found", "instance_not_found"));
        let typed = refusal(RuntimeError::Protocol { status: StatusCode::CONFLICT, response: json!({"reason": "query_rejected", "message": "No."}) }, "x").unwrap();
        assert_eq!((typed.0.as_str(), typed.1.as_str()), ("query_rejected", "No."));
        assert!(refusal(RuntimeError::Refused { status: StatusCode::SERVICE_UNAVAILABLE, reason: "busy" }, "x").is_err());
    }
}
