//! Server #1746: a service call written in workflow code, the
//! `start_service_operation` workflow task command, as the published engine
//! records it (Workflow `DefaultWorkflowTaskBridge::applyStartServiceOperation`
//! over `DefaultServiceControlPlane`, with the caller's resume from
//! `ServiceCallWorkflowDelivery` and the target's close from
//! `LinkedServiceCallCloser`).
//!
//! The caller's completion admits the call at the boundary of the operation
//! in its target namespace, in the completion's transaction, and records one
//! admission event at the command's sequence:
//! - `ServiceCallStarted` for a call whose handler started;
//! - `ServiceCallFailed` for a boundary refusal, an unknown target, a handler
//!   failure or a deadline already past.
//!
//! The caller resumes at once when that event is terminal, or when the call
//! waits only for acceptance (`wait_for: accepted`, or async mode). Otherwise
//! it resumes when the call closes: the call's terminal event,
//! `ServiceCallCompleted`, `ServiceCallFailed` or `ServiceCallCancelled`, is
//! appended at the same sequence with a workflow task. A call that resumed at
//! admission records no terminal event, as in the engine.
//!
//! The workflow-bound bindings run here (`handlers`, shared with the client
//! execute path): `workflow_run` starts the target run, whose close closes
//! the call; `workflow_signal` completes when its signal is accepted;
//! `workflow_update` closes with its update's outcome; `workflow_query`
//! completes with its answer, which a node fetches after the caller's turn
//! commits. A binding without an instance takes the command's
//! `target_workflow_instance_id`. An `activity_execution` binding schedules
//! its activity in the target namespace (`activities`), whose host run's
//! close closes the call. An `invocable_http` binding that names a carrier the
//! operator configured for the target namespace is sent after the caller's
//! turn commits (`carriers`), and the carrier's result envelope closes the
//! call.
//!
//! The command's options run as the engine runs them: `service_call_id`
//! reattaches the caller's own call (`service_call_not_found` when there is
//! none), `labels`, `memo`, `search_attributes` and `duplicate_start_policy`
//! are a `workflow_run` target's start options, `request_payload_reference` is
//! the call's input reference, and `target_workflow_run_id` is recorded by the
//! SDK and read by no handler, as in the engine.
//!
//! What native admits but cannot run fails the call with a typed failure at
//! admission (`handler_failed`), so workflow code catches it instead of its
//! completion being refused:
//! - `invocable_carrier_unavailable`: an invocable carrier operation
//!   (`invocable_http`) whose binding names no carrier the operator
//!   configured (`DW_INVOCABLE_CARRIERS_PATH`) for the target namespace.
//! - `issued_activity_unavailable`: an activity binding that names an
//!   already issued activity, which no lane runs for a workflow caller.
//!
//! A request payload stored by reference (`external_payload`) is read in the
//! caller's namespace before the transaction and carried into the target
//! namespace as its handler kind takes it (`requests`): a copy in the target
//! namespace's storage, or the bytes inline. What cannot be read or carried
//! fails the call with a typed `external_request_payload_*` failure.
//!
//! A call made in a cancellation scope checkpoint is refused 409
//! `service_operation_not_at_checkpoint` before anything is written.
//!
//! Differences from the engine:
//! - Native records the engine's inline (protocol 1.20) history: the handler
//!   runs in the caller's transaction, so admission records
//!   `ServiceCallStarted`, never `ServiceOperationScheduled`. Both published
//!   SDKs build their pending step from `ServiceCallStarted`.
//! - The terminal event is appended when the call closes, not when the
//!   caller's resume task is claimed. Its payload is the same.
//! - A failed target start is one attempt: native does not retry a start in
//!   the caller's completion. A start the binding names an existing instance
//!   for is refused by the start, as the engine's control plane refuses it.
//! - A completed target's externally stored output reaches the caller as its
//!   reference, not re-stored in the caller's namespace.
use super::*;
use crate::runtime::children::ChildResolution;
use crate::runtime::runtime_credentials::Principal;
use crate::runtime::transaction::Transaction;

/// The command type.
pub(crate) const COMMAND: &str = "start_service_operation";

/// `UpdateWaitPolicy::MAX_COMPLETION_TIMEOUT_SECONDS`.
const MAX_WAIT_TIMEOUT_SECONDS: i64 = 60;

/// Optional string fields the normalizer reads.
const STRINGS: &[&str] = &["namespace", "caller_namespace", "service_call_id", "idempotency_key", "target_workflow_instance_id",
    "target_workflow_run_id", "connection", "queue", "business_key", "duplicate_start_policy", "request_payload_reference"];

/// Optional object fields the normalizer reads.
const OBJECTS: &[&str] = &["labels", "memo", "search_attributes", "metadata"];

/// Caller authority comes from the authenticated worker, never the command
/// (`WorkflowServiceOperationAuthority::options`).
const PRINCIPAL_FIELDS: &[&str] = &["principal_subject", "principal_method", "principal_roles", "principal_tenant", "principal_claims"];

/// Call metadata keys the Server writes and reads back to run, deliver or
/// close a call. A command's `metadata` never sets them: a copied
/// `service_call_dispatch.lease_expires_at` would hold the call's dispatch
/// forever, and a copied `nexus_result` or `carrier_delivery` would read as
/// the Server's own record. The caller fields the bridge stamps
/// (`caller_workflow_*`, `workflow_sequence`) are written after the copy.
const SERVER_OWNED_METADATA: &[&str] = &[super::handlers::DISPATCH, "nexus_result", "control_plane", "service_call_attempts",
    "retry_attempt_count", "last_retry_failure", "linked_cancel", "linked_initial_workflow_run_id", super::activities::HOST_RUN,
    "service_call_idempotency_key", "caller_workflow_instance_id", "caller_workflow_run_id", "workflow_sequence",
    REQUEST_COPY];

/// The call metadata naming the copy of its request its target holds
/// (Server #1746): the target namespace and the copy's reference id.
pub(super) const REQUEST_COPY: &str = "request_payload_copy";

/// Whether a command metadata key is one the Server owns: the list above,
/// and every `carrier*` key (`carrier`, `carrier_request_id`,
/// `carrier_endpoint`, `carrier_handler`, `carrier_delivery`), which name
/// where and how a call's carrier request is sent.
fn server_owned_metadata(key: &str) -> bool {
    SERVER_OWNED_METADATA.contains(&key) || key.starts_with("carrier")
}

/// The typed failures of a call native admits but cannot run: the reason and
/// the message the caller's `ServiceCallFailed` carries.
const CARRIER_UNAVAILABLE: (&str, &str) = ("invocable_carrier_unavailable",
    "Native sends invocable carrier requests (invocable_http) only to carriers the operator configures in DW_INVOCABLE_CARRIERS_PATH for the operation's namespace, and none matches this binding. Configure one, or bind the operation to a workflow or an activity type instead.");
const ISSUED_ACTIVITY_UNAVAILABLE: (&str, &str) = ("issued_activity_unavailable",
    "Native does not run an activity_execution binding that names an already issued activity (activity_execution_id or an owning workflow): no lane runs it for a workflow caller. Bind the operation to an activity type instead.");

/// A call by its id in the target namespace (`existingCall`).
pub(super) const EXPLICIT_CALL_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.id=$1 AND c.namespace=$2";

/// Open calls a closing run is the linked target of: a run a call started,
/// or the host run of an activity a call scheduled.
pub(super) const LINKED_CALLS_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.linked_workflow_run_id=$1 AND c.resolved_binding_kind IN ('workflow_run','activity_execution') AND c.status IN ('pending','accepted','started') ORDER BY c.created_at,c.id";

/// The admission events a caller's run recorded for its calls.
pub(super) const ADMISSIONS_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ServiceOperationScheduled','ServiceCallStarted') ORDER BY sequence";

/// The caller's run, while it is its instance's open current run.
pub(super) const OPEN_CALLER_SQL: &str = "SELECT r.*,i.current_run_id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$1 AND r.status IN ('pending','running','waiting')";

fn field(index: usize, name: &str) -> String {
    format!("commands.{index}.{name}")
}

fn trimmed(command: &Value, name: &str) -> Option<String> {
    command[name].as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

/// A non-negative whole number, as a JSON integer or a string of digits.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().filter(|seconds| *seconds >= 0),
        Value::String(text) if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    }
}

/// `WorkflowCommandNormalizer`'s `start_service_operation` rules, then the
/// worker controller's refusal of caller authority fields, then the runtime
/// transport's refusal of a provider `external_storage` reference, as for
/// every other command payload. Nothing is read from the database.
pub(crate) fn validate(index: usize, command: &Value) -> Result<()> {
    let mut errors = Vec::new();
    for name in ["endpoint_name", "service_name", "operation_name"] {
        if trimmed(command, name).is_none() {
            errors.push((field(index, name), vec![format!("Workflow task command field [{name}] must be a non-empty string.")]));
        }
    }
    // The payload checks have already given a string its envelope.
    if !command["request_payload"].as_object().is_some_and(|envelope| envelope.contains_key("codec")) {
        errors.push((field(index, "request_payload"),
            vec!["Start service operation commands require a string request_payload or payload envelope.".to_owned()]));
    }
    for name in STRINGS {
        let value = &command[*name];
        if !value.is_null() && !value.as_str().is_some_and(|text| !text.trim().is_empty()) {
            errors.push((field(index, name), vec![format!("Workflow task command field [{name}] must be a non-empty string when provided.")]));
        }
    }
    for (name, allowed) in [("mode_override", ["sync", "async"]), ("wait_for", ["accepted", "completed"])] {
        let Some(text) = command[name].as_str() else { continue };
        if !text.trim().is_empty() && !allowed.contains(&text.trim().to_ascii_lowercase().as_str()) {
            errors.push((field(index, name), vec![format!("The {name} must be one of: {}.", allowed.join(", "))]));
        }
    }
    let wait = &command["wait_timeout_seconds"];
    if !wait.is_null() {
        match whole(wait) {
            None => errors.push((field(index, "wait_timeout_seconds"),
                vec!["Workflow task command field [wait_timeout_seconds] must be a non-negative integer when provided.".to_owned()])),
            Some(seconds) if seconds > MAX_WAIT_TIMEOUT_SECONDS => errors.push((field(index, "wait_timeout_seconds"),
                vec![format!("Workflow task command field [wait_timeout_seconds] must not exceed {MAX_WAIT_TIMEOUT_SECONDS} seconds.")])),
            Some(_) => {}
        }
    }
    for name in OBJECTS {
        let value = &command[*name];
        if !value.is_null() && !value.is_object() && !value.is_array() {
            errors.push((field(index, name), vec![format!("Workflow task command field [{name}] must be an object when provided.")]));
        }
    }
    for name in PRINCIPAL_FIELDS {
        if command.get(*name).is_some() {
            errors.push((field(index, name),
                vec![format!("Workflow task command field [{name}] is not accepted: the Server assigns caller authority from the authenticated worker.")]));
        }
    }
    if let Some(error) = crate::runtime::laravel_validation::failure_messages(errors) {
        return Err(error);
    }
    if command["request_payload"].get("external_storage").is_some() {
        return Err(crate::runtime::external_transport::provider_reference());
    }
    Ok(())
}

/// A request payload stored by reference (`external_payload`).
fn external_request(command: &Value) -> bool {
    command["request_payload"].get("external_payload").is_some()
}

/// A resolved caller identity and the command's options.
struct Authored<'a> {
    command: &'a Value,
    sequence: i64,
    caller_namespace: String,
    target_namespace: String,
    instance: String,
    run: String,
    /// The request as one Avro blob, or none when it is stored by reference.
    blob: Option<String>,
    /// The request as the admission event records it.
    request: Value,
}

impl Authored<'_> {
    /// `serviceOperationEventIsWorkflowVisible` for an admission event.
    fn resumes_at_admission(&self, call: &Call) -> bool {
        let lower = |name: &str| trimmed(self.command, name).map(|text| text.to_ascii_lowercase());
        lower("wait_for").as_deref() == Some("accepted") || lower("mode_override").as_deref() == Some("async") || call.operation_mode == "async"
    }

    /// `serviceOperationEventPayload`: the admission event, nulls removed.
    fn admission_payload(&self, call: &Call, replay: bool, handler: Value, task: Value) -> Value {
        let mut surface = plane_view(call);
        let accepted = call.accepted_shape();
        surface.insert("accepted".into(), json!(accepted));
        surface.insert("idempotent_replay".into(), json!(replay));
        surface.insert("reason".into(), if call.is_failed() { json!(call.outcome_reason) } else { Value::Null });
        if !handler.is_null() {
            surface.insert("handler".into(), handler);
        }
        let surface = Value::Object(surface);
        let metadata = &self.command["metadata"];
        let metadata_string = |source: &Value, key: &str| string_from(at(source, key));
        let response = [at(&surface, "response_payload"), at(&surface, "result_envelope"), at(&surface, "result")]
            .into_iter().find(|value| !value.is_null()).cloned().unwrap_or(Value::Null);
        let mut payload = json!({
            "sequence": self.sequence,
            "service_call_id": call.id,
            "workflow_instance_id": self.instance,
            "workflow_run_id": self.run,
            "caller_workflow_instance_id": self.instance,
            "caller_workflow_run_id": self.run,
            "caller_sdk_language": metadata_string(metadata, "caller_sdk_language").unwrap_or_else(|| "workflow-php".into()),
            "endpoint_name": trimmed(self.command, "endpoint_name"),
            "service_name": trimmed(self.command, "service_name"),
            "operation_name": trimmed(self.command, "operation_name"),
            "service_sdk_language": metadata_string(&surface, "service_sdk_language").or_else(|| metadata_string(metadata, "service_sdk_language")),
            "request_payload": self.request.clone(),
            "response_payload": response,
            "payload_codec": "avro",
            "operation_mode": string_from(at(&surface, "operation_mode")).or_else(|| trimmed(self.command, "mode_override")),
            "wait_for": string_from(at(&surface, "wait_for")).or_else(|| trimmed(self.command, "wait_for").map(|text| text.to_ascii_lowercase())),
            "status": string_from(at(&surface, "status")),
            "outcome": string_from(at(&surface, "outcome")),
            "resolved_binding_kind": string_from(at(&surface, "resolved_binding_kind")),
            "resolved_target_reference": string_from(at(&surface, "resolved_target_reference")),
            "linked_workflow_instance_id": string_from(at(&surface, "linked_workflow_instance_id")),
            "linked_workflow_run_id": string_from(at(&surface, "linked_workflow_run_id")),
            "linked_workflow_update_id": string_from(at(&surface, "linked_workflow_update_id")),
            "service_call": surface.clone(),
            "response_or_failure_surface": surface.clone(),
            "task": task,
        });
        if !accepted || call.status == "failed" {
            let failure = failure_payload(&surface);
            for key in ["type", "class", "message", "code"] {
                let name = match key { "type" => "exception_type", "class" => "exception_class", other => other };
                payload[name] = failure[key].clone();
            }
            payload["exception"] = failure;
        }
        if call.status == "cancelled" {
            let message = string_from(at(&surface, "failure_message")).unwrap_or_else(|| "Service operation cancelled.".into());
            let failure = json!({"class": "RuntimeException", "type": "service_call_cancelled", "message": message, "code": 0});
            for (name, key) in [("exception_type", "type"), ("exception_class", "class"), ("message", "message"), ("code", "code")] {
                payload[name] = failure[key].clone();
            }
            payload["exception"] = failure;
        }
        if let Value::Object(fields) = &mut payload {
            fields.retain(|_, value| !value.is_null());
        }
        payload
    }
}

/// `serviceOperationFailurePayload`.
fn failure_payload(surface: &Value) -> Value {
    let outcome = at(surface, "outcome_metadata");
    let kind = string_from(at(surface, "caller_observed_error_type"))
        .or_else(|| string_from(at(surface, "service_error_type")))
        .or_else(|| string_from(at(outcome, "caller_observed_error_type")))
        .or_else(|| string_from(at(outcome, "service_error_type")))
        .or_else(|| string_from(at(surface, "failure_type")))
        .or_else(|| string_from(at(surface, "error_type")))
        .or_else(|| string_from(at(surface, "outcome_reason")))
        .or_else(|| string_from(at(surface, "reason")))
        .unwrap_or_else(|| "service_operation_failed".into());
    let message = string_from(at(surface, "typed_error_message"))
        .or_else(|| string_from(at(outcome, "typed_error_message")))
        .or_else(|| string_from(at(surface, "outcome_message")))
        .or_else(|| string_from(at(surface, "failure_message")))
        .or_else(|| string_from(at(surface, "message")))
        .or_else(|| string_from(at(surface, "reason")))
        .unwrap_or_else(|| "Service operation failed.".into());
    json!({"class": "RuntimeException", "type": kind, "message": message, "code": 0})
}

/// `ServiceCallWorkflowDelivery::terminalPayload`: the admission event's
/// payload with the call's terminal surface.
fn terminal_payload(call: &Call, admission: &Value) -> Value {
    let mut payload = admission.clone();
    if let Value::Object(fields) = &mut payload {
        fields.remove("task");
        fields.remove("command");
    }
    let failure = array_value(&call.outcome_metadata);
    let failure_field = |key: &str| at(&failure, key).clone();
    let mut surface = at(admission, "service_call").as_object().cloned().unwrap_or_default();
    let result = result_envelope(call);
    for (key, value) in [
        ("service_call_id", json!(call.id)),
        ("status", json!(call.status)),
        ("outcome", json!(call.outcome)),
        ("outcome_category", json!(call.outcome_category)),
        ("outcome_reason", json!(call.outcome_reason)),
        ("outcome_message", json!(call.outcome_message)),
        ("outcome_metadata", failure.clone()),
        ("failure_message", json!(call.failure_message)),
        ("service_error_type", failure_field("service_error_type")),
        ("caller_observed_error_type", failure_field("caller_observed_error_type")),
        ("typed_error_message", failure_field("typed_error_message")),
        ("resolved_binding_kind", json!(call.binding_kind)),
        ("resolved_target_reference", json!(call.target_reference)),
        ("linked_workflow_instance_id", json!(call.linked_instance)),
        ("linked_workflow_run_id", json!(call.linked_run)),
        ("linked_workflow_update_id", json!(call.linked_update)),
        ("completed_at", micros(call.completed_at)),
        ("failed_at", micros(call.failed_at)),
        ("cancelled_at", micros(call.cancelled_at)),
        ("result_envelope", result.clone()),
    ] {
        surface.insert(key.into(), value);
    }
    let surface = Value::Object(surface);
    for (key, value) in [("status", json!(call.status)), ("outcome", json!(call.outcome)), ("response_payload", result),
        ("service_call", surface.clone()), ("response_or_failure_surface", surface)]
    {
        payload[key] = value;
    }
    if call.status != "completed" {
        let kind = if call.status == "cancelled" {
            "service_call_cancelled".to_owned()
        } else {
            string_from(at(&failure, "caller_observed_error_type"))
                .or_else(|| string_from(at(&failure, "service_error_type")))
                .unwrap_or_else(|| "service_operation_failed".into())
        };
        let message = string_from(at(&failure, "typed_error_message"))
            .or_else(|| call.failure_message.clone())
            .unwrap_or_else(|| "Service operation failed.".into());
        for (key, value) in [("exception_type", json!(kind)), ("exception_class", json!("RuntimeException")), ("message", json!(message)),
            ("code", json!(0)), ("exception", json!({"class": "RuntimeException", "type": kind, "message": message, "code": 0}))]
        {
            payload[key] = value;
        }
    }
    payload
}

/// The history event a call's terminal status records.
fn terminal_event(call: &Call) -> &'static str {
    match call.status.as_str() {
        "completed" => "ServiceCallCompleted",
        "cancelled" => "ServiceCallCancelled",
        _ => "ServiceCallFailed",
    }
}

/// `serviceOperationEventTypeForSurface`, for a call admitted inline.
fn admission_event(call: &Call) -> &'static str {
    match call.status.as_str() {
        "completed" | "failed" | "cancelled" => terminal_event(call),
        _ if !call.accepted_shape() => "ServiceCallFailed",
        _ => "ServiceCallStarted",
    }
}

/// `serviceCallStartedEventIsVisible` on a recorded admission event. A
/// scheduled event names its own visibility, since its `wait_for` is the
/// scheduler's.
fn resumed_at_admission(payload: &Value) -> bool {
    if let Some(visible) = payload["workflow_resume_on_admission"].as_bool() {
        return visible;
    }
    payload["wait_for"] == "accepted" || payload["operation_mode"] == "async" || payload["service_call"]["wait_for"] == "accepted"
}

/// `LinkedServiceCallCloser`'s terminal values for a closing target run.
fn close_linked(call: &mut Call, resolution: ChildResolution<'_>, closed_at: DateTime<Utc>) {
    let (status, outcome) = match resolution {
        ChildResolution::Completed(_) => ("completed", "completed"),
        ChildResolution::Cancelled(_) => ("cancelled", "cancelled"),
        ChildResolution::Terminated(_) | ChildResolution::Failed(_) => ("failed", "handler_failed"),
    };
    call.status = status.into();
    call.outcome = Some(outcome.into());
    call.outcome_category = Some(category(outcome).into());
    call.outcome_reason = Some(outcome.into());
    match status {
        "completed" => call.completed_at = Some(closed_at),
        "cancelled" => call.cancelled_at = Some(closed_at),
        _ => call.failed_at = Some(closed_at),
    }
    let mut metadata = array_value(&call.metadata);
    match resolution {
        ChildResolution::Completed(output) => {
            let envelope = crate::runtime::wire(output);
            let codec = at(&envelope, "codec").as_str().unwrap_or("avro").to_owned();
            if let Some(blob) = at(&envelope, "blob").as_str() {
                call.output_reference = None;
                metadata = merge_policy(&[&metadata, &json!({"nexus_result": {"codec": codec, "blob": blob}})]);
            } else if let Some(storage) = at(&envelope, "external_storage").as_object() {
                let mut reference = storage.clone();
                call.output_reference = reference.remove("uri").and_then(|uri| uri.as_str().map(str::to_owned));
                metadata = merge_policy(&[&metadata, &json!({"nexus_result": {"codec": codec, "external_reference": reference}})]);
            }
        }
        ChildResolution::Cancelled(failure) | ChildResolution::Terminated(failure) | ChildResolution::Failed(failure) => {
            let kind = string_from(&failure["exception_type"]).or_else(|| string_from(&failure["exception_class"]))
                .unwrap_or_else(|| outcome.to_owned());
            let message = string_from(&failure["message"]).or_else(|| string_from(&failure["reason"])).unwrap_or_else(|| outcome.to_owned());
            call.failure_message = Some(message.clone());
            call.outcome_message = Some(message.clone());
            call.outcome_metadata = json!({"service_error_type": kind, "caller_observed_error_type": kind, "typed_error_message": message});
        }
    }
    call.metadata = php_document(metadata);
}

store_methods! {
    /// `applyStartServiceOperation` at `sequence`, in the caller's
    /// completion. A refusal returned here rolls the completion back.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn apply_authored_service_call(
        &self,
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        index: usize,
        command: &Value,
        sequence: i64,
        worker: Option<&Principal>,
        start_turn: &std::sync::Mutex<Option<Value>>,
        codec: std::sync::Arc<tokio::sync::Semaphore>,
        limits: crate::runtime::memo_limits::StructuralLimits,
        prepared: Option<&super::requests::ServiceRequest>,
    ) -> Result<()> {
        use super::requests::{Carried, ServiceRequest};
        // Caller authority comes from the authenticated worker; a completion
        // without one has none to admit a call under.
        let Some(principal) = worker else {
            return Err(service_operation_forbidden());
        };
        let caller_namespace = DB::optional_string(run, "namespace")?.unwrap_or_else(|| "default".into()).to_lowercase();
        // `authorizeServiceOperationCommands`.
        if trimmed(command, "caller_namespace").is_some_and(|namespace| namespace.to_lowercase() != caller_namespace) {
            return Err(crate::runtime::laravel_validation::failure_messages(vec![(field(index, "caller_namespace"),
                vec!["The caller namespace must match the leased workflow namespace.".to_owned()])]).expect("one message"));
        }
        let target_namespace = trimmed(command, "namespace").map_or_else(|| caller_namespace.clone(), |namespace| namespace.to_lowercase());
        // The request-bound authorizer: a namespace-bound worker reaches only
        // its own namespace's operations.
        if principal.visible_tenant().is_some_and(|tenant| tenant != target_namespace) {
            return Err(service_operation_forbidden());
        }
        let external = external_request(command);
        // A request stored by reference was prepared before this
        // transaction; one that was not is retried, and prepared then.
        let prepared = match (external, prepared) {
            (false, _) => None,
            (true, Some(prepared)) => Some(prepared),
            (true, None) => return Err(super::requests::retry()),
        };
        // The caller's history records the caller's reference, so it is
        // claimed in the caller's namespace with that history.
        if let Some(ServiceRequest::Resolved(resolved)) = prepared {
            Self::claim_external_for(tx, &caller_namespace, &resolved.reference, &resolved.uri).await
                .map_err(super::requests::retry_on_refusal)?;
        }
        let blob = if external { None } else { Some(crate::runtime::envelope(command, "request_payload")?) };
        let request_payload = match &blob {
            Some(blob) => crate::runtime::external_resolution::stored_envelope(blob).unwrap_or_else(|| json!(blob)),
            None => command["request_payload"].clone(),
        };
        let authored = Authored {
            command,
            sequence,
            caller_namespace,
            target_namespace,
            instance: DB::string(run, "workflow_instance_id")?,
            run: DB::string(run, "id")?,
            blob,
            request: request_payload,
        };
        let caller = Caller::from_principal(principal);
        let mode_override = trimmed(command, "mode_override").map(|mode| mode.to_ascii_lowercase());
        // `serviceOperationControlPlaneOptions`: a command that names its
        // call reattaches it, and gets no default key.
        let explicit = trimmed(command, "service_call_id");
        let execution = Execution {
            caller_namespace: authored.caller_namespace.clone(),
            mode_override: mode_override.clone(),
            // `defaultIdempotencyKey`: the caller run and its sequence.
            idempotency_key: trimmed(command, "idempotency_key").or_else(|| explicit.is_none()
                .then(|| format!("workflow-service-operation:{}:{}:{sequence}", authored.instance, authored.run))),
            caller_instance: Some(authored.instance.clone()),
            caller_run: Some(authored.run.clone()),
            connection: trimmed(command, "connection"),
            queue: trimmed(command, "queue"),
            ..Execution::default()
        };
        let names = ["endpoint_name", "service_name", "operation_name"].map(|name| trimmed(command, name).unwrap_or_default());
        let target = self.in_namespace(&authored.target_namespace);
        let (endpoint, service, operation) = match target.required_operation(&mut **tx, [&names[0], &names[1], &names[2]]).await {
            Ok(found) => found,
            Err(RuntimeError::Protocol { status, response }) if status == StatusCode::NOT_FOUND => {
                let failed_at = match response["reason"].as_str() {
                    Some("endpoint_not_found") => "endpoint",
                    Some("service_not_found") => "service",
                    _ => "operation",
                };
                let call = Self::unresolved_call(&authored, &execution, &caller, &names, failed_at, mode_override.as_deref());
                Self::insert_service_call(&mut **tx, &call).await?;
                return Self::record_admission(tx, &authored, &call, false, Value::Null, task, start_turn).await;
            }
            Err(error) => return Err(error),
        };
        let mode = match mode_override.as_deref().unwrap_or(operation.mode()).trim().to_ascii_lowercase().as_str() {
            "sync" => "sync",
            _ => "async",
        };
        let request = BoundaryRequest {
            caller: &caller,
            caller_namespace: authored.caller_namespace.clone(),
            target_namespace: operation.row.namespace.clone().unwrap_or_else(|| authored.target_namespace.clone()),
            endpoint: &endpoint,
            service: &service,
            operation: &operation,
            mode,
        };
        let kind = binding_kind(operation.kind());
        let ids = [&endpoint.row.id, &service.row.id, &operation.row.id];
        // `existingCall` and `authorizeWorkflowCall`: a named call is the
        // caller's own, through the same operation, under the current policy
        // and under its own key. It is recorded again at this sequence and
        // nothing starts; a name with no call is `service_call_not_found`.
        if let Some(id) = explicit {
            let Some(mut prior) = Self::query(EXPLICIT_CALL_SQL).bind(id.as_str()).bind(request.target_namespace.as_str())
                .fetch_optional(&mut **tx).await?.map(|row| Self::service_call_row(&row)).transpose()?
            else {
                let call = Self::missing_call(&authored, &execution, &names, &id, mode);
                return Self::record_admission(tx, &authored, &call, false, Value::Null, task, start_turn).await;
            };
            let other_key = execution.idempotency_key.as_ref()
                .is_some_and(|key| prior.idempotency_key.as_ref().is_some_and(|own| own != key));
            if other_key || !replay_owner(&prior, &execution, ids) || !request.base_decision().allowed() {
                return Err(service_operation_forbidden());
            }
            Self::reconcile_service_call(tx, &mut prior).await?;
            return Self::record_admission(tx, &authored, &prior, false, Value::Null, task, start_turn).await;
        }
        // `authorizeServiceOperationReplays`: a key names one call, which
        // only its own caller run may reuse, under the current policy.
        let key = execution.idempotency_key.clone().expect("a key");
        if let Some(mut prior) = Self::keyed_service_call(&mut **tx, &request.target_namespace,
            [&endpoint.row.name, &service.row.name, &operation.row.name], &key).await?
        {
            if !replay_owner(&prior, &execution, ids) || !request.base_decision().allowed() {
                return Err(service_operation_forbidden());
            }
            Self::reconcile_service_call(tx, &mut prior).await?;
            return Self::record_admission(tx, &authored, &prior, true, Value::Null, task, start_turn).await;
        }
        if let Some(message) = deadline_policy_error(&array_or_null(operation.document("deadline_policy"))) {
            return Err(invalid("deadline_policy", message));
        }
        let activity = super::activities::runs(kind, &operation);
        // Slice 4: a carrier the operator configured for the target namespace.
        let carrier = (kind == Some("invocable_carrier_request")).then(|| self.configured_carrier(&operation, &request.target_namespace)).flatten();
        // A request stored by reference, as the handler takes it: a copy in
        // the target namespace, the bytes inline, or a typed failure.
        let carried = match prepared {
            None => None,
            Some(ServiceRequest::Reused) => return Err(super::requests::retry()),
            // The boundary refuses the call below; a policy that allows it
            // now prepares the request again.
            Some(ServiceRequest::Refused) if request.base_decision().allowed() => return Err(super::requests::retry()),
            Some(ServiceRequest::Refused) => None,
            Some(ServiceRequest::Failed { reason, message }) => Some(Carried::Failed(*reason, message.clone())),
            Some(ServiceRequest::Resolved(resolved)) => match super::requests::carry(kind, activity) {
                Some(carry) => match resolved.carried(carry, &request.target_namespace) {
                    Carried::Stale => return Err(super::requests::retry()),
                    carried => Some(carried),
                },
                None => None,
            },
        };
        let copy = match (&carried, prepared) {
            (Some(Carried::Request { copy: true, .. }), Some(ServiceRequest::Resolved(resolved))) => resolved.copy.as_ref(),
            _ => None,
        };
        let carried_blob = match &carried {
            Some(Carried::Request { blob, .. }) => Some(blob.as_str()),
            _ => None,
        };
        let carry_failure = match &carried {
            Some(Carried::Failed(reason, message)) => Some((*reason, message.as_str())),
            _ => None,
        };
        // A request the caller's namespace could not read fails first; then
        // what native admits but cannot run; then a request its handler
        // cannot take.
        let unavailable = if let Some(failure) = carry_failure.filter(|_| matches!(prepared, Some(ServiceRequest::Failed { .. }))) {
            Some(failure)
        } else if kind == Some("invocable_carrier_request") && carrier.is_none() {
            Some(CARRIER_UNAVAILABLE)
        } else if kind == Some("activity_execution") && !activity {
            Some(ISSUED_ACTIVITY_UNAVAILABLE)
        } else if !super::handlers::workflow_bound(kind) && !activity && carrier.is_none() {
            return Err(not_implemented());
        } else {
            carry_failure
        };
        // An authored call's concurrency lease lives until it expires, as an
        // async call's does.
        let (decision, _lease) = Self::admission_decision(&mut **tx, &request).await?;
        let mut call = self.admission_row(&request, &execution, kind, &decision);
        call.payload_codec = Some("avro".into());
        call.input_reference = trimmed(command, "request_payload_reference");
        call.metadata = merge_metadata(&Self::caller_metadata(&authored), &call.metadata);
        Self::insert_service_call(&mut **tx, &call).await?;
        let mut handler = Value::Null;
        if decision.allowed() {
            if call.expire(crate::runtime::store::now()) {
                Self::save_service_call(&mut **tx, &mut call).await?;
            } else {
                // One attempt: a failed start is not retried inside the
                // caller's completion.
                let target_instance = trimmed(command, "target_workflow_instance_id");
                let business_key = trimmed(command, "business_key");
                let duplicate_start_policy = trimmed(command, "duplicate_start_policy");
                let document = |name: &str| Some(&command[name]).filter(|value| value.is_object() || value.is_array());
                let input = super::handlers::HandlerInput { blob: carried_blob.or(authored.blob.as_deref()),
                    target_instance: target_instance.as_deref(),
                    business_key: business_key.as_deref(), queue: execution.queue.as_deref(),
                    connection: execution.connection.as_deref(), labels: document("labels"), memo: document("memo"),
                    search_attributes: document("search_attributes"), duplicate_start_policy: duplicate_start_policy.as_deref(),
                    codec, limits, attempt: 1, max: 1 };
                let attempted = crate::runtime::store::now();
                handler = match unavailable {
                    Some((reason, message)) => Self::handler_failure(&mut **tx, &mut call, reason, message, 1, 1).await?,
                    None if activity => self.schedule_activity(tx, &mut call, &operation, &input).await?,
                    None if let Some(carrier) = &carrier => Self::defer_carrier(&mut **tx, &mut call, &operation, carrier, &input).await?,
                    None => self.run_workflow_handler(tx, &mut call, &operation, &input).await?,
                };
                // The target holds the request's copy: it is claimed in the
                // target namespace and named on the call. A copy the target
                // does not hold is left to expire as an abandoned upload.
                if let Some(copy) = copy.filter(|_| super::requests::holds_request(&call)) {
                    Self::claim_external_for(tx, &copy.namespace, &copy.reference, &copy.uri).await
                        .map_err(super::requests::retry_on_refusal)?;
                    call.metadata = merge_metadata(&call.metadata, &json!({REQUEST_COPY: {"namespace": copy.namespace,
                        "reference_id": copy.reference.reference_id, "size_bytes": copy.reference.size_bytes}}));
                    Self::save_service_call(&mut **tx, &mut call).await?;
                }
                // A deferred handler's attempt is recorded when it runs.
                if at(&call.metadata, super::handlers::DISPATCH).is_null() {
                    let entry = Self::attempt_entry(&call, &handler, 1, attempted, false, None);
                    Self::record_attempt(&mut **tx, &mut call, entry).await?;
                }
            }
        }
        Self::record_admission(tx, &authored, &call, false, handler, task, start_turn).await
    }

    /// The call metadata the bridge stamps (`applyStartServiceOperation`):
    /// the command's own metadata, without any key the Server owns, under
    /// the caller fields the Server stamps.
    fn caller_metadata(authored: &Authored<'_>) -> Value {
        let mut fields = Map::new();
        fields.insert("caller_sdk_language".into(), json!(string_from(at(&authored.command["metadata"], "caller_sdk_language"))
            .unwrap_or_else(|| "workflow-php".into())));
        if let Value::Object(extra) = &authored.command["metadata"] {
            for (key, value) in extra {
                if !server_owned_metadata(key) {
                    fields.insert(key.clone(), value.clone());
                }
            }
        }
        fields.insert("caller_workflow_instance_id".into(), json!(authored.instance));
        fields.insert("caller_workflow_run_id".into(), json!(authored.run));
        fields.insert("workflow_sequence".into(), json!(authored.sequence));
        Value::Object(fields)
    }

    /// `stampPending` then `markResolutionFailure`: a call whose catalog
    /// target did not resolve.
    fn unresolved_call(
        authored: &Authored<'_>,
        execution: &Execution,
        caller: &Caller,
        names: &[String; 3],
        failed_at: &str,
        mode_override: Option<&str>,
    ) -> Call {
        let now = crate::runtime::store::now();
        let message = format!("Service contract component [{failed_at}] did not resolve.");
        let outcome_metadata = json!({"failure_reason": "resolution_failure", "resolution_failed_at": failed_at});
        Call {
            id: crate::runtime::store::id().to_ascii_lowercase(),
            namespace: Some(authored.target_namespace.clone()),
            endpoint_name: names[0].to_lowercase(),
            service_name: names[1].to_lowercase(),
            operation_name: names[2].to_lowercase(),
            caller_namespace: Some(authored.caller_namespace.clone()),
            caller_instance: execution.caller_instance.clone(),
            caller_run: execution.caller_run.clone(),
            target_namespace: Some(authored.target_namespace.clone()),
            status: "failed".into(),
            outcome: Some("rejected_not_found".into()),
            operation_mode: if mode_override == Some("sync") { "sync" } else { "async" }.into(),
            binding_kind: Some("unresolved".into()),
            payload_codec: Some("avro".into()),
            idempotency_key: execution.idempotency_key.clone(),
            metadata: merge_metadata(&Self::caller_metadata(authored), &outcome_metadata),
            outcome_category: Some(category("rejected_not_found").into()),
            outcome_reason: Some("unknown_target".into()),
            outcome_message: Some(message.clone()),
            outcome_metadata,
            principal_subject: Some(caller.subject.clone()),
            principal_method: Some(caller.method.clone()),
            principal_roles: if caller.roles.is_empty() { Value::Null } else { json!(caller.roles) },
            principal_tenant: caller.tenant.clone(),
            principal_claims: if values(&caller.claims).is_empty() { Value::Null } else { caller.claims.clone() },
            failure_message: Some(message),
            input_reference: trimmed(authored.command, "request_payload_reference"),
            failed_at: Some(now),
            created_at: Some(now),
            updated_at: Some(now),
            ..Call::default()
        }
    }

    /// The control plane's answer for a `service_call_id` that names no call
    /// in the target namespace: not accepted, `service_call_not_found`, and
    /// nothing written. Only the caller's history records it.
    fn missing_call(authored: &Authored<'_>, execution: &Execution, names: &[String; 3], id: &str, mode: &str) -> Call {
        let message = format!("Service call [{id}] was not found.");
        Call {
            id: id.to_owned(),
            namespace: Some(authored.target_namespace.clone()),
            endpoint_name: names[0].to_lowercase(),
            service_name: names[1].to_lowercase(),
            operation_name: names[2].to_lowercase(),
            caller_namespace: Some(authored.caller_namespace.clone()),
            caller_instance: execution.caller_instance.clone(),
            caller_run: execution.caller_run.clone(),
            target_namespace: Some(authored.target_namespace.clone()),
            status: "failed".into(),
            operation_mode: mode.into(),
            payload_codec: Some("avro".into()),
            outcome_reason: Some("service_call_not_found".into()),
            outcome_message: Some(message.clone()),
            failure_message: Some(message),
            ..Call::default()
        }
    }

    /// Records the call's admission event at the command's sequence, and
    /// gives the caller its turn when the event resumes it.
    #[allow(clippy::too_many_arguments)]
    async fn record_admission(
        tx: &mut Transaction<'_, DB>,
        authored: &Authored<'_>,
        call: &Call,
        replay: bool,
        handler: Value,
        task: &DB::Row,
        start_turn: &std::sync::Mutex<Option<Value>>,
    ) -> Result<()> {
        let event = admission_event(call);
        let payload = authored.admission_payload(call, replay, handler, Self::task_snapshot(task)?);
        let task_id = DB::string(task, "id")?;
        Self::append(tx, &authored.run, event, payload, Some(&task_id), None).await?;
        if event != "ServiceCallStarted" || authored.resumes_at_admission(call) {
            let turn = json!({"resume_source_kind": "service_call", "service_call_id": call.id, "workflow_event_type": event,
                "workflow_sequence": authored.sequence});
            let mut first = start_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            first.get_or_insert(turn);
        }
        Ok(())
    }

    /// `LinkedServiceCallCloser::closeForTerminalEvent`: the open calls a
    /// closing run is the started target of, or hosts the activity of, close
    /// with it, and their callers receive the outcome. A call past its
    /// deadline times out instead.
    pub(crate) async fn close_linked_service_calls(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        resolution: ChildResolution<'_>,
        closed_at: DateTime<Utc>,
    ) -> Result<()> {
        let calls = Self::query(LINKED_CALLS_SQL).bind(run_id).fetch_all(&mut **tx).await?;
        for row in calls {
            let mut call = Self::service_call_row(&row)?;
            // An activity call that only records an owning workflow is not
            // closed by that workflow's close.
            if call.binding_kind.as_deref() == Some("activity_execution") && !super::activities::hosted_by(&call, run_id) {
                continue;
            }
            if !call.expire(closed_at) {
                close_linked(&mut call, resolution, closed_at);
            }
            Self::save_service_call(&mut **tx, &mut call).await?;
            Self::deliver_service_call(tx, &call).await?;
        }
        Ok(())
    }

    /// `ServiceCallWorkflowDelivery::enqueue`: a closed call's open caller
    /// run receives the terminal event at each sequence that admitted it and
    /// waits for it, with a workflow task. Calls made outside workflow code
    /// have no admission event, and a closed caller receives nothing.
    pub(crate) async fn deliver_service_call(tx: &mut Transaction<'_, DB>, call: &Call) -> Result<()> {
        let Some(caller_run) = call.caller_run.as_deref().filter(|_| call.is_terminal() && !at(&call.metadata, "workflow_sequence").is_null())
        else {
            return Ok(());
        };
        let Some(caller) = Self::query(OPEN_CALLER_SQL).bind(caller_run).fetch_optional(&mut **tx).await? else {
            return Ok(());
        };
        if DB::string(&caller, "current_run_id")? != caller_run {
            return Ok(());
        }
        let admissions: Vec<Value> = Self::query(ADMISSIONS_SQL).bind(caller_run).fetch_all(&mut **tx).await?
            .iter().map(|row| DB::document_row(row, "payload")).collect::<Result<_>>()?;
        let mut delivered = None;
        for admission in admissions.iter().filter(|payload| payload["service_call_id"] == call.id.as_str() && !resumed_at_admission(payload)) {
            let event = terminal_event(call);
            Self::append(tx, caller_run, event, terminal_payload(call, admission), None, None).await?;
            delivered.get_or_insert((event, admission["sequence"].clone()));
        }
        let Some((event, sequence)) = delivered else {
            return Ok(());
        };
        if let crate::runtime::children::ChildParentResume::New = Self::child_parent_resume(tx, &caller, None).await? {
            let resume = json!({"resume_source_kind": "service_call", "service_call_id": call.id, "workflow_event_type": event,
                "workflow_sequence": sequence});
            Self::create_task(tx, caller_run, &DB::string(&caller, "queue")?, "workflow", resume).await?;
        }
        tx.summary_changed(caller_run);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend::Backend;

    #[test]
    fn mysql_converts_the_authored_call_statements() {
        for (sql, positions) in [(LINKED_CALLS_SQL, 1), (ADMISSIONS_SQL, 1), (OPEN_CALLER_SQL, 1), (KEYED_CALL_SQL, 5),
            (EXPLICIT_CALL_SQL, 2)]
        {
            assert_eq!(sqlx::MySql::statement(sql).matches('?').count(), positions, "{sql}");
        }
    }

    #[test]
    fn the_command_follows_the_normalizer_rules() {
        let command = json!({"type": COMMAND, "endpoint_name": "pay", "service_name": "invoices", "operation_name": "invoice",
            "request_payload": {"codec": "avro", "blob": "AA=="}});
        assert!(validate(0, &command).is_ok());
        let refused = |change: Value| {
            let mut changed = command.clone();
            for (key, value) in change.as_object().unwrap() {
                changed[key] = value.clone();
            }
            match validate(3, &changed) {
                Err(RuntimeError::Protocol { status, response }) => (status, response["errors"].as_object().unwrap().keys().cloned().collect::<Vec<_>>()),
                Err(RuntimeError::Refused { status, reason }) => (status, vec![reason.to_owned()]),
                other => panic!("{change}: {other:?}"),
            }
        };
        assert_eq!(refused(json!({"wait_for": "Forever"})).1, ["commands.3.wait_for"]);
        assert!(validate(0, &{ let mut c = command.clone(); c["wait_for"] = json!("ACCEPTED"); c["wait_timeout_seconds"] = json!("60"); c }).is_ok());
        assert_eq!(refused(json!({"wait_timeout_seconds": 61})).1, ["commands.3.wait_timeout_seconds"]);
        assert_eq!(refused(json!({"operation_name": " ", "labels": "x"})).1, ["commands.3.operation_name", "commands.3.labels"]);
        assert_eq!(refused(json!({"request_payload": null})).1, ["commands.3.request_payload"]);
        assert_eq!(refused(json!({"principal_roles": ["admin"]})).1, ["commands.3.principal_roles"]);
        // Server #1746: every engine option runs, and a request stored by
        // reference fails the call as a typed failure at admission.
        for options in [json!({"memo": {"a": 1}}), json!({"labels": ["a"], "search_attributes": {"region": "eu"}}),
            json!({"service_call_id": "01JCALL", "target_workflow_run_id": "01JRUN", "duplicate_start_policy": "return_existing_active",
                "request_payload_reference": "s3://request"}),
            json!({"request_payload": {"codec": "avro", "external_payload": {}}})]
        {
            let mut changed = command.clone();
            for (key, value) in options.as_object().unwrap() {
                changed[key] = value.clone();
            }
            assert!(validate(0, &changed).is_ok(), "{options}");
            assert_eq!(external_request(&changed), options.get("request_payload").is_some(), "{options}");
        }
        // A provider reference is refused as on every other command payload.
        let mut provider = command.clone();
        provider["request_payload"] = json!({"codec": "avro", "external_storage": {"uri": "s3://bucket/key"}});
        assert!(matches!(validate(0, &provider), Err(RuntimeError::Protocol { status: StatusCode::UNPROCESSABLE_ENTITY, .. })));
    }

    #[test]
    fn events_carry_the_engine_failure_shape() {
        let call = Call { id: "call-1".into(), status: "failed".into(), outcome: Some("handler_failed".into()),
            outcome_metadata: json!({"service_error_type": "declined", "caller_observed_error_type": "declined", "typed_error_message": "No."}),
            failure_message: Some("No.".into()), metadata: json!({"workflow_sequence": 1}), ..Call::default() };
        let admission = json!({"sequence": 1, "service_call_id": "call-1", "wait_for": "completed", "task": {"id": "t"},
            "service_call": {"service_call_id": "call-1", "status": "started", "target_namespace": "billing"}});
        let payload = terminal_payload(&call, &admission);
        assert!(payload.get("task").is_none());
        assert_eq!((payload["exception_type"].clone(), payload["message"].clone(), payload["response_payload"].clone(),
            payload["service_call"]["status"].clone(), payload["service_call"]["target_namespace"].clone()),
            (json!("declined"), json!("No."), Value::Null, json!("failed"), json!("billing")));
        assert_eq!(terminal_event(&call), "ServiceCallFailed");
        assert!(!resumed_at_admission(&admission));
        assert!(resumed_at_admission(&json!({"operation_mode": "async"})));
        assert!(!resumed_at_admission(&json!({"wait_for": "accepted", "workflow_resume_on_admission": false})));
        assert_eq!(failure_payload(&json!({"outcome_reason": "unknown_target"}))["type"], "unknown_target");
    }
}
