//! Server #1746 (slice 3): the `activity_execution` handler kind of a service
//! call, on the client execute path and the authored path
//! (`start_service_operation`).
//!
//! The published engine's control plane (`dispatchActivityExecution`) only
//! resolves an activity binding: it stamps an activity execution id on the
//! call and leaves it `accepted`, "an issued activity that its lane has not
//! started yet", for an execution lane the engine does not ship. Native runs
//! that lane with the engine's own primitive for an activity with no
//! workflow, the standalone activity (`StandaloneActivityStartService`):
//! - The activity starts in the call's target namespace, in the call's
//!   transaction, on its own host run of type `dw.standalone_activity`, with
//!   a ready activity task on the binding's task queue. Its standalone
//!   activity id is `service-call:{call id}`. Any activity worker
//!   there polls, claims, heartbeats and answers it as it would any other.
//! - The binding names the activity (`activity_type` or `type`, else
//!   `activity_class` or `class`, else the operation's handler target), its
//!   task queue (`task_queue` or `queue`, else the request's `queue`, else
//!   `default`), its retry policy (`retry_policy`, else the operation's) and
//!   its timeouts (`start_to_close_timeout_seconds`,
//!   `schedule_to_start_timeout_seconds`, `schedule_to_close_timeout_seconds`
//!   and `heartbeat_timeout_seconds`). The request payload is its arguments.
//! - The call is stamped as `dispatchActivityExecution` stamps it: it stays
//!   `accepted`, its target reference is the activity execution id, and it is
//!   linked to the host run, the workflow run that hosts the activity.
//! - The activity's retries and timeouts are the standalone activity's. Its
//!   terminal outcome closes the host run, and the host run's terminal event
//!   closes the call as `LinkedServiceCallCloser` maps one: a result
//!   completes it, and a failure after the last retry, or a timeout, fails it
//!   with the failure's `exception_type`, else its `exception_class`.
//!
//! A binding that names an `activity_execution_id` or an owning workflow
//! refers to an activity that is already issued, which the engine records
//! and nothing runs. The client path records it as before; the authored path
//! fails the call at admission with the typed failure
//! `issued_activity_unavailable`, since its caller would wait for nothing.
use super::*;
use crate::runtime::transaction::Transaction;

/// The call metadata key naming the run that hosts a scheduled activity.
pub(super) const HOST_RUN: &str = "activity_workflow_run_id";

/// The standalone activity id a call's activity takes: this prefix and the
/// call's id. A host run's close looks for its call only under this prefix.
pub(crate) const HOST_PREFIX: &str = "service-call:";

/// Binding fields that name an already issued activity.
const ISSUED: &[&str] = &["activity_execution_id", "workflow_instance_id", "owning_workflow_instance_id", "workflow_run_id",
    "owning_workflow_run_id"];

/// Timeout fields a binding may set, as the standalone start names them.
const TIMEOUTS: &[&str] = &["start_to_close_timeout_seconds", "schedule_to_start_timeout_seconds",
    "schedule_to_close_timeout_seconds", "heartbeat_timeout_seconds"];

/// Whether the operation's binding is an activity native runs.
pub(crate) fn runs(kind: Option<&str>, operation: &Operation) -> bool {
    let binding = array_value(operation.document("handler_binding"));
    kind == Some("activity_execution") && binding_string(&binding, ISSUED).is_none()
}

/// Whether `run_id` is the host run of the activity `call` scheduled.
pub(crate) fn hosted_by(call: &Call, run_id: &str) -> bool {
    at(&call.metadata, HOST_RUN).as_str() == Some(run_id)
}

/// The standalone start request a binding describes: its integers as the
/// start's rules read them, its retry policy from the binding, else the
/// operation's.
fn start_body(call: &Call, binding: &Value, operation: &Operation, kind: &str, class: &str, queue: &str, business_key: Option<String>)
    -> Value
{
    let mut body = json!({"activity_id": format!("{HOST_PREFIX}{}", call.id), "activity_type": kind, "activity_class": class,
        "task_queue": queue});
    if let Some(key) = business_key {
        body["business_key"] = json!(key);
    }
    let policy = match at(binding, "retry_policy") {
        Value::Null => array_or_null(operation.document("retry_policy")),
        policy => policy.clone(),
    };
    if is_array(&policy) {
        let attempts = ["max_attempts", "maximum_attempts", "maximumAttempts"].iter()
            .map(|key| at(&policy, key)).find(|value| !value.is_null()).cloned().unwrap_or(Value::Null);
        let backoff = match ["backoff_seconds", "backoffSeconds"].iter().map(|key| at(&policy, key)).find(|value| !value.is_null()) {
            Some(Value::Array(values)) => json!(values),
            Some(value) => json!([value]),
            None => Value::Null,
        };
        let mut retry = json!({"max_attempts": attempts, "backoff_seconds": backoff});
        let types = non_retryable(&policy);
        if !types.is_empty() {
            retry["non_retryable_error_types"] = json!(types);
        }
        body["retry_policy"] = retry;
    }
    for field in TIMEOUTS {
        let value = at(binding, field);
        if !value.is_null() {
            body[*field] = value.clone();
        }
    }
    body
}

store_methods! {
    /// The `activity_execution` handler: one attempt to start the activity
    /// in the target namespace, recorded on the call. Returns the handler
    /// result.
    pub(crate) async fn schedule_activity(
        &self,
        tx: &mut Transaction<'_, DB>,
        call: &mut Call,
        operation: &Operation,
        input: &super::handlers::HandlerInput<'_>,
    ) -> Result<Value> {
        let (attempt, max) = (input.attempt, input.max);
        let binding = array_value(operation.document("handler_binding"));
        let class = binding_string(&binding, &["activity_class", "class"])
            .or_else(|| operation.target().and_then(|target| string_from(&json!(target))));
        let Some(kind) = binding_string(&binding, &["activity_type", "type"]).or_else(|| class.clone()) else {
            return Self::handler_failure(&mut **tx, call, "handler_target_missing", "Activity binding has no activity class or type.", attempt, max).await;
        };
        let class = class.unwrap_or_else(|| kind.clone());
        let queue = binding_string(&binding, &["task_queue", "queue"]).or_else(|| input.queue.map(str::to_owned))
            .unwrap_or_else(|| "default".into());
        let business_key = binding_string(&binding, &["business_key"]).or_else(|| input.business_key.map(str::to_owned));
        let body = crate::runtime::laravel_rules::normalize(&start_body(call, &binding, operation, &kind, &class, &queue, business_key));
        let request = match crate::runtime::standalone_activities::start_request(&body) {
            Ok(request) => request,
            Err(error) => {
                let (_, message, _) = super::handlers::refusal(error, "activity_binding_invalid")?;
                return Self::handler_failure(&mut **tx, call, "activity_binding_invalid", &message, attempt, max).await;
            }
        };
        let namespace = call.target_namespace.clone().unwrap_or_default();
        let target = self.in_namespace(&namespace);
        let arguments = input.blob.map(str::to_owned);
        let started = match target.start_standalone_in(tx, request, arguments, super::handlers::command_context(call)).await {
            Ok(started) => started,
            Err(error) => {
                let (reason, message, _) = super::handlers::refusal(error, "activity_start_rejected")?;
                return Self::handler_failure(&mut **tx, call, &reason, &message, attempt, max).await;
            }
        };
        let execution = string_from(&started["activity_execution_id"]).unwrap_or_default();
        let host_run = string_from(&started["workflow_run_id"]);
        // `stampBindingResolution`: the call stays accepted.
        let mut metadata = json!({"activity_execution_id": execution, "activity_class": class, "activity_type": kind,
            "service_call_idempotency_key": null, "queue": queue, "task_queue": queue, "activity_id": started["activity_id"],
            HOST_RUN: host_run});
        if let Some(connection) = binding_string(&binding, &["connection"]).or_else(|| input.connection.map(str::to_owned)) {
            metadata["connection"] = json!(connection);
        }
        call.binding_kind = Some("activity_execution".into());
        call.target_reference = Some(execution.clone());
        call.linked_instance = string_from(&started["activity_id"]);
        call.linked_run = host_run.clone();
        call.linked_update = None;
        call.metadata = merge_metadata(&call.metadata, &metadata);
        Self::save_service_call(&mut **tx, call).await?;
        Ok(json!({"accepted": true, "kind": "activity_execution", "activity_execution_id": execution, "activity_class": class,
            "activity_type": kind, "activity_id": started["activity_id"], "workflow_run_id": host_run, "task_queue": queue,
            "namespace": namespace}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_calls_name_their_host_run() {
        let call = Call { metadata: json!({HOST_RUN: "run-1"}), ..Call::default() };
        assert!(hosted_by(&call, "run-1") && !hosted_by(&call, "run-2"));
        assert!(!hosted_by(&Call::default(), "run-1"));
    }
}
