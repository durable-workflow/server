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
//! This slice runs the `workflow_run` binding (`start_workflow`): the target
//! run starts in the target namespace with the request as its arguments, and
//! its close closes the call. Not in this slice, refused 501
//! `rust_capability_not_implemented` before anything is written:
//! - the other handler kinds (activity, invocable carrier, signal, update and
//!   query workflow);
//! - an external request payload reference;
//! - the options `service_call_id`, `target_workflow_instance_id`,
//!   `target_workflow_run_id`, `labels`, `memo`, `search_attributes`,
//!   `duplicate_start_policy` and `request_payload_reference`;
//! - a call made in a cancellation scope checkpoint.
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

/// Options a later slice applies.
const LATER: &[&str] = &["service_call_id", "target_workflow_instance_id", "target_workflow_run_id", "labels", "memo",
    "search_attributes", "duplicate_start_policy", "request_payload_reference"];

/// Open calls a closing run is the linked target of.
pub(super) const LINKED_CALLS_SQL: &str = "SELECT c.*,d.call_deadline_at FROM workflow_service_calls c LEFT JOIN dw_service_call_deadlines d ON d.service_call_id=c.id WHERE c.linked_workflow_run_id=$1 AND c.resolved_binding_kind='workflow_run' AND c.status IN ('pending','accepted','started') ORDER BY c.created_at,c.id";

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
/// worker controller's refusal of caller authority fields, then what native
/// does not run yet. Nothing is read from the database.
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
    let external = command["request_payload"].get("external_payload").is_some() || command["request_payload"].get("external_storage").is_some();
    if external || LATER.iter().any(|name| !command[*name].is_null()) {
        return Err(not_implemented());
    }
    Ok(())
}

/// A resolved caller identity and the command's options.
struct Authored<'a> {
    command: &'a Value,
    sequence: i64,
    caller_namespace: String,
    target_namespace: String,
    instance: String,
    run: String,
    blob: String,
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
            "request_payload": crate::runtime::external_resolution::stored_envelope(&self.blob).unwrap_or_else(|| json!(self.blob)),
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
    ) -> Result<()> {
        let Some(principal) = worker else {
            return Err(not_implemented());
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
        let authored = Authored {
            command,
            sequence,
            caller_namespace,
            target_namespace,
            instance: DB::string(run, "workflow_instance_id")?,
            run: DB::string(run, "id")?,
            blob: crate::runtime::envelope(command, "request_payload")?,
        };
        let caller = Caller::from_principal(principal);
        let mode_override = trimmed(command, "mode_override").map(|mode| mode.to_ascii_lowercase());
        let execution = Execution {
            caller_namespace: authored.caller_namespace.clone(),
            mode_override: mode_override.clone(),
            // `defaultIdempotencyKey`: the caller run and its sequence.
            idempotency_key: Some(trimmed(command, "idempotency_key")
                .unwrap_or_else(|| format!("workflow-service-operation:{}:{}:{sequence}", authored.instance, authored.run))),
            caller_instance: Some(authored.instance.clone()),
            caller_run: Some(authored.run.clone()),
            connection: trimmed(command, "connection"),
            queue: trimmed(command, "queue"),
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
        // `authorizeServiceOperationReplays`: a key names one call, which
        // only its own caller run may reuse, under the current policy.
        let key = execution.idempotency_key.clone().expect("a key");
        if let Some(mut prior) = Self::keyed_service_call(&mut **tx, &request.target_namespace,
            [&endpoint.row.name, &service.row.name, &operation.row.name], &key).await?
        {
            if !replay_owner(&prior, &execution, [&endpoint.row.id, &service.row.id, &operation.row.id]) || !request.base_decision().allowed() {
                return Err(service_operation_forbidden());
            }
            Self::reconcile_service_call(tx, &mut prior).await?;
            return Self::record_admission(tx, &authored, &prior, true, Value::Null, task, start_turn).await;
        }
        if let Some(message) = deadline_policy_error(&array_or_null(operation.document("deadline_policy"))) {
            return Err(invalid("deadline_policy", message));
        }
        if kind != Some("workflow_run") {
            return Err(not_implemented());
        }
        // An authored call's concurrency lease lives until it expires, as an
        // async call's does.
        let (decision, _lease) = Self::admission_decision(&mut **tx, &request).await?;
        let mut call = self.admission_row(&request, &execution, kind, &decision);
        call.payload_codec = Some("avro".into());
        call.metadata = merge_metadata(&Self::caller_metadata(&authored), &call.metadata);
        Self::insert_service_call(&mut **tx, &call).await?;
        let mut handler = Value::Null;
        if decision.allowed() {
            if call.expire(crate::runtime::store::now()) {
                Self::save_service_call(&mut **tx, &mut call).await?;
            } else {
                handler = self.start_target(tx, &mut call, &operation, &authored).await?;
            }
        }
        Self::record_admission(tx, &authored, &call, false, handler, task, start_turn).await
    }

    /// The call metadata the bridge stamps (`applyStartServiceOperation`).
    fn caller_metadata(authored: &Authored<'_>) -> Value {
        let mut metadata = json!({"caller_sdk_language": string_from(at(&authored.command["metadata"], "caller_sdk_language"))
            .unwrap_or_else(|| "workflow-php".into()), "caller_workflow_instance_id": authored.instance,
            "caller_workflow_run_id": authored.run, "workflow_sequence": authored.sequence});
        if let (Value::Object(fields), Value::Object(extra)) = (&mut metadata, &authored.command["metadata"]) {
            for (key, value) in extra {
                fields.insert(key.clone(), value.clone());
            }
        }
        metadata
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
            failed_at: Some(now),
            created_at: Some(now),
            updated_at: Some(now),
            ..Call::default()
        }
    }

    /// `dispatchWorkflowRun`: one attempt to start the target run in the
    /// target namespace, recorded on the call. Returns the handler result.
    async fn start_target(&self, tx: &mut Transaction<'_, DB>, call: &mut Call, operation: &Operation, authored: &Authored<'_>) -> Result<Value> {
        let binding = array_value(operation.document("handler_binding"));
        let attempted = crate::runtime::store::now();
        let target = operation.target().and_then(|target| string_from(&json!(target)));
        let Some(workflow_type) = binding_string(&binding, &["workflow_type", "workflow_class", "type"]).or(target) else {
            let result = Self::handler_failure(&mut **tx, call, "handler_target_missing", "Workflow start binding has no workflow type.", 1, 1).await?;
            Self::record_attempt(&mut **tx, call, Self::attempt_entry(call, &result, 1, attempted, false, None)).await?;
            return Ok(result);
        };
        let instance = binding_string(&binding, &["workflow_instance_id", "instance_id"]).unwrap_or_else(crate::runtime::store::id);
        let mut body = json!({"workflow_id": instance, "workflow_type": workflow_type,
            "task_queue": binding_string(&binding, &["queue"]).unwrap_or_else(|| "default".into())});
        if let Some(key) = binding_string(&binding, &["business_key"]).or_else(|| trimmed(authored.command, "business_key")) {
            body["business_key"] = json!(key);
        }
        for timeout in ["execution_timeout_seconds", "run_timeout_seconds"] {
            if let Some(seconds) = at(&binding, timeout).as_i64() {
                body[timeout] = json!(seconds);
            }
        }
        let metadata = crate::runtime::store::StartMetadata { memo: None, search_attributes: None, instance_id: None };
        let started = Self::start_in(tx, &body, &authored.target_namespace, metadata, Some(&authored.blob), None,
            self.worker_stale_after_seconds).await;
        let failure = match started {
            Ok(started) if started["outcome"] == "started_new" => {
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
                Self::record_attempt(&mut **tx, call, Self::attempt_entry(call, &result, 1, attempted, false, None)).await?;
                return Ok(result);
            }
            Ok(refused) => (string_from(&refused["reason"]).unwrap_or_else(|| "workflow_start_rejected".into()),
                string_from(&refused["message"]).unwrap_or_else(|| "The target workflow start was rejected.".into())),
            Err(RuntimeError::Protocol { response, .. }) => ("workflow_start_exception".into(),
                string_from(&response["message"]).or_else(|| string_from(&response["reason"])).unwrap_or_else(|| "workflow_start_exception".into())),
            Err(RuntimeError::Refused { reason, .. }) => ("workflow_start_exception".into(), reason.into()),
            Err(error) => return Err(error),
        };
        let result = Self::handler_failure(&mut **tx, call, &failure.0, &failure.1, 1, 1).await?;
        Self::record_attempt(&mut **tx, call, Self::attempt_entry(call, &result, 1, attempted, false, None)).await?;
        Ok(result)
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
    /// closing run is the started target of close with it, and their callers
    /// receive the outcome. A call past its deadline times out instead.
    pub(crate) async fn close_linked_service_calls(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        resolution: ChildResolution<'_>,
        closed_at: DateTime<Utc>,
    ) -> Result<()> {
        let calls = Self::query(LINKED_CALLS_SQL).bind(DB::string(run, "id")?).fetch_all(&mut **tx).await?;
        for row in calls {
            let mut call = Self::service_call_row(&row)?;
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
        for (sql, positions) in [(LINKED_CALLS_SQL, 1), (ADMISSIONS_SQL, 1), (OPEN_CALLER_SQL, 1), (KEYED_CALL_SQL, 5)] {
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
        assert_eq!(refused(json!({"memo": {"a": 1}})), (StatusCode::NOT_IMPLEMENTED, vec!["rust_capability_not_implemented".to_owned()]));
        assert_eq!(refused(json!({"request_payload": {"codec": "avro", "external_payload": {}}})).0, StatusCode::NOT_IMPLEMENTED);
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
