//! Server #1746 (slice 4): service calls whose handler is an invocable
//! carrier (`invocable_http`), on the authored and client paths.
//!
//! The engine's `dispatchInvocableCarrierRequest` only stamps a carrier
//! request id and leaves the call `accepted`. Native sends the request when
//! the binding names a carrier the operator configured
//! (`DW_INVOCABLE_CARRIERS_PATH`) for the call's target namespace:
//! - In the admitting transaction, the call is stamped as the engine stamps
//!   it, records its deferred handler (`service_call_dispatch`, kind
//!   `invocable_http`), and stays `accepted`. Nothing is sent while that
//!   transaction is open.
//! - After commit, a node re-checks the dispatch's carrier against the current
//!   configuration (`Carriers::sendable`), waits for the carrier's own
//!   delivery slot and then one of the node's (`Carriers::slots`), and only
//!   then takes the dispatch's lease (`handlers`) for the carrier's whole
//!   budget and sends the `external-task-input` envelope
//!   (`invocable_http::Carriers::dispatch`). A call that waits for a slot
//!   holds no lease and spends none of its claims. The carrier request id is
//!   the envelope's task id and idempotency key on every delivery, including
//!   a re-send after a node stopped mid-dispatch.
//! - A dispatch whose carrier is no longer configured, or no longer lists the
//!   call's target namespace, is left alone: nothing is sent and nothing is
//!   recorded, and the call's own deadline bounds it. A restart with the
//!   carrier configured again sends it.
//! - The carrier's `external-task-result` envelope closes the call: a
//!   `succeeded` result completes it with its payload, and a `failed` result
//!   or a typed transport failure fails it. The caller receives the terminal
//!   event, as for every other kind.
//!
//! A binding with no configured carrier keeps its earlier answers: the client
//! path stamps the call and leaves it `accepted`, and the authored path fails
//! it at admission with `invocable_carrier_unavailable`.
use super::*;
use crate::runtime::invocable_http::{self, Carrier, Outcome, Request};
use std::sync::Arc;

/// The deferred handler kind of a carrier delivery.
pub(crate) const KIND: &str = "invocable_http";

/// How many times one call's dispatch may be claimed. Each claim after the
/// first follows a node that stopped mid-dispatch; past this the call fails
/// with `invocable_carrier_delivery_abandoned` instead of being sent again.
pub(crate) const MAX_CLAIMS: i64 = 5;

/// The margin a dispatch's lease keeps over the carrier's budget.
const LEASE_MARGIN_SECONDS: i64 = 30;

/// An open call's carrier dispatch, read without a lock before it is
/// claimed: the carrier it names, the call's target namespace, and whether
/// the call's deadline has passed (the claim then expires it).
#[derive(Clone, Debug)]
pub(crate) struct CarrierTarget {
    pub(crate) carrier: String,
    pub(crate) namespace: String,
    pub(crate) expired: bool,
}

/// What a claimed carrier dispatch sends, read from its call.
#[derive(Clone, Debug)]
pub(crate) struct CarrierDispatch {
    pub(crate) request_id: String,
    pub(crate) handler: String,
    pub(crate) task_queue: String,
    pub(crate) connection: Option<String>,
    pub(crate) deadline: Option<DateTime<Utc>>,
    pub(crate) claims: i64,
    /// The envelope's `workflow`, `lease.heartbeat_endpoint` and
    /// `service_call` members.
    pub(crate) workflow: Value,
    pub(crate) show_route: String,
    pub(crate) service_call: Value,
}

/// The carrier a binding names and the endpoint string it gives, as
/// `dispatchInvocableCarrierRequest` reads them.
fn binding_names(operation: &Operation) -> (Option<String>, Option<String>) {
    let binding = array_value(operation.document("handler_binding"));
    let named = binding_string(&binding, &["carrier", "carrier_name"]);
    let endpoint = binding_string(&binding, &["carrier_endpoint", "endpoint", "url"])
        .or_else(|| operation.target().and_then(|target| string_from(&json!(target))));
    (named, endpoint)
}

/// The lease one dispatch to `carrier` holds: every delivery and backoff,
/// with a margin.
pub(crate) fn lease_seconds(carrier: &Carrier) -> i64 {
    i64::try_from(carrier.budget().as_secs()).unwrap_or(i64::MAX / 2) + LEASE_MARGIN_SECONDS
}

/// The claimed dispatch's carrier fields, from the call and its dispatch.
pub(crate) fn claimed(call: &Call, dispatch: &Value, claims: i64) -> CarrierDispatch {
    let request_id = call.target_reference.clone().unwrap_or_else(|| call.id.clone());
    let workflow = match (&call.caller_instance, &call.caller_run) {
        (Some(instance), Some(run)) => json!({"id": instance, "run_id": run}),
        _ => json!({"id": format!("service-call:{}", call.id), "run_id": call.id}),
    };
    CarrierDispatch {
        request_id,
        handler: string_from(at(dispatch, "handler")).unwrap_or_else(|| call.operation_name.clone()),
        task_queue: string_from(at(dispatch, "task_queue")).unwrap_or_else(|| "default".into()),
        connection: string_from(at(dispatch, "connection")),
        deadline: call.call_deadline_at,
        claims,
        workflow,
        show_route: format!("/api/service-endpoints/{}/services/{}/operations/{}/service-calls/{}", call.endpoint_name, call.service_name,
            call.operation_name, call.id),
        service_call: json!({"id": call.id, "namespace": call.target_namespace, "endpoint_name": call.endpoint_name,
            "service_name": call.service_name, "operation_name": call.operation_name, "caller_namespace": call.caller_namespace,
            "caller_workflow_instance_id": call.caller_instance, "caller_workflow_run_id": call.caller_run}),
    }
}

/// The `external-task-input` `activity_task` envelope of one delivery.
pub(crate) fn envelope(dispatch: &CarrierDispatch, blob: Option<&str>, attempt: u32, expiry: DateTime<Utc>, owner: &str) -> Value {
    let mut deadlines = json!({"start_to_close": micros(Some(expiry))});
    if let Some(deadline) = dispatch.deadline {
        deadlines["schedule_to_close"] = micros(Some(deadline));
    }
    json!({
        "schema": invocable_http::INPUT_SCHEMA,
        "version": 1,
        "task": {"id": dispatch.request_id, "kind": "activity_task", "attempt": attempt, "activity_attempt_id": dispatch.request_id,
            "task_queue": dispatch.task_queue, "handler": dispatch.handler, "connection": dispatch.connection,
            "idempotency_key": dispatch.request_id},
        "workflow": dispatch.workflow,
        "lease": {"owner": owner, "expires_at": micros(Some(expiry)), "heartbeat_endpoint": dispatch.show_route},
        "payloads": {"arguments": blob.map(|blob| json!({"codec": "avro", "blob": blob}))},
        "deadlines": deadlines,
        "headers": {},
        "service_call": dispatch.service_call,
    })
}

store_methods! {
    /// The configured carrier an invocable binding names, for a call in
    /// `namespace`, or none.
    pub(crate) fn configured_carrier(&self, operation: &Operation, namespace: &str) -> Option<Arc<Carrier>> {
        let (named, endpoint) = binding_names(operation);
        self.carriers().resolve(named.as_deref(), endpoint.as_deref(), namespace)
    }

    /// The carrier dispatch `call_id` holds, if it is open and holds one.
    pub(crate) async fn carrier_dispatch_target(&self, call_id: &str) -> Result<Option<CarrierTarget>> {
        let Some(row) = Self::query(handlers::CALL_SQL).bind(call_id).fetch_optional(&self.pool).await? else {
            return Ok(None);
        };
        let call = Self::service_call_row(&row)?;
        let dispatch = at(&call.metadata, handlers::DISPATCH);
        if !call.is_open() || string_from(at(dispatch, "kind")).as_deref() != Some(KIND) {
            return Ok(None);
        }
        Ok(Some(CarrierTarget {
            carrier: string_from(at(dispatch, "carrier")).unwrap_or_default(),
            namespace: call.target_namespace.clone().unwrap_or_default(),
            expired: call.call_deadline_at.is_some_and(|deadline| deadline <= crate::runtime::store::now()),
        }))
    }

    /// `dispatchInvocableCarrierRequest`'s stamp for a configured carrier,
    /// with its delivery deferred until after commit. The call stays
    /// `accepted`. The dispatch replaces any `service_call_dispatch` the
    /// call's metadata already holds outright, so no key of it survives from
    /// elsewhere.
    pub(crate) async fn defer_carrier(
        connection: &mut DB::Connection,
        call: &mut Call,
        operation: &Operation,
        carrier: &Carrier,
        input: &handlers::HandlerInput<'_>,
    ) -> Result<Value> {
        let binding = array_value(operation.document("handler_binding"));
        let (_, endpoint) = binding_names(operation);
        let endpoint = endpoint.unwrap_or_else(|| carrier.name.clone());
        let handler = binding_string(&binding, &["carrier_handler", "handler", "handler_name"])
            .or_else(|| operation.target().and_then(|target| string_from(&json!(target))))
            .unwrap_or_else(|| operation.row.name.clone());
        // Always a fresh id: it is the delivery's idempotency key, so a
        // binding's fixed `carrier_request_id` would make a carrier answer
        // every call with the first one's result.
        let id = upper_ulid();
        let queue = binding_string(&binding, &["task_queue", "queue"]).unwrap_or_else(|| "default".into());
        call.binding_kind = Some("invocable_carrier_request".into());
        call.target_reference = Some(id.clone());
        call.linked_instance = binding_string(&binding, &["workflow_instance_id", "bound_workflow_instance_id"]);
        call.linked_run = None;
        call.linked_update = None;
        call.metadata = handlers::deferred_metadata(&call.metadata, &json!({"carrier_request_id": id, "carrier_endpoint": endpoint,
            "carrier_handler": handler, "carrier": carrier.name, "service_call_idempotency_key": null,
            handlers::DISPATCH: {"kind": KIND, "carrier": carrier.name, "handler": handler, "task_queue": queue,
                "connection": input.connection, "request_payload": input.blob, "attempts": 0}}));
        Self::save_service_call(connection, call).await?;
        Ok(json!({"accepted": true, "kind": "invocable_carrier_request", "carrier_request_id": id, "carrier_endpoint": endpoint,
            "carrier_handler": handler, "carrier": carrier.name, "dispatch": "after_commit"}))
    }
}

impl crate::runtime::Runtime {
    /// Before a carrier dispatch is claimed: the carrier it may send to,
    /// re-checked against the current configuration, and the delivery slots
    /// it holds while it runs. None leaves the call alone: its carrier is not
    /// configured for its namespace on this node (nothing is sent or
    /// recorded), or this node is already waiting for or sending it. The
    /// wait for a slot holds no lease, so a recovery pass meanwhile neither
    /// takes the call over nor spends one of its claims.
    pub(crate) async fn carrier_before_claim(&self, call_id: &str, target: &CarrierTarget) -> Option<(Arc<Carrier>, invocable_http::Slots)> {
        let carriers = self.invocable_carriers();
        let carrier = carriers.sendable(&target.carrier, &target.namespace, call_id)?;
        let slots = carriers.slots(&carrier, call_id).await?;
        Some((carrier, slots))
    }

    /// Sends a claimed carrier dispatch, with the slots it holds, and returns
    /// what to record.
    pub(crate) async fn send_carrier_dispatch(&self, dispatch: &handlers::Dispatch, carrier_dispatch: &CarrierDispatch, carrier: &Carrier)
        -> Result<handlers::Dispatched>
    {
        let carriers = self.invocable_carriers();
        if carrier_dispatch.claims > MAX_CLAIMS {
            return Ok(handlers::Dispatched::Carrier(invocable_http::Dispatched {
                outcome: Outcome::Failed { reason: invocable_http::reasons::ABANDONED.to_owned(),
                    message: format!("The carrier dispatch was claimed {MAX_CLAIMS} times without finishing; it is not sent again."),
                    details: Value::Null },
                deliveries: 0,
                http_status: None,
                duration_ms: 0,
            }, carrier_dispatch.claims));
        }
        let owner = super::super::payload_discovery::server_id();
        let blob = dispatch.blob.clone();
        let build = |attempt: u32, expiry: DateTime<Utc>| envelope(carrier_dispatch, blob.as_deref(), attempt, expiry, &owner);
        let request = Request { task_id: &carrier_dispatch.request_id, call_id: &dispatch.call_id, deadline: carrier_dispatch.deadline,
            envelope: &build };
        let mut sent = carriers.dispatch(carrier, &request).await;
        // A success without a payload completes with the codec's null.
        if sent.outcome == Outcome::Succeeded(None) {
            let blob = crate::runtime::queries::encode_arguments(self.transition_codec.clone(), crate::codec::Value::Null).await?;
            sent.outcome = Outcome::Succeeded(Some(json!({"codec": "avro", "blob": blob})));
        }
        eprintln!("{}", json!({"event": "invocable_carrier_dispatch", "carrier": carrier.name, "service_call_id": dispatch.call_id,
            "namespace": dispatch.namespace, "result": sent.result(), "http_status": sent.http_status, "deliveries": sent.deliveries,
            "duration_ms": sent.duration_ms, "claims": carrier_dispatch.claims}));
        Ok(handlers::Dispatched::Carrier(sent, carrier_dispatch.claims))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_envelope_carries_one_idempotency_key_and_no_credential() {
        let call = Call { id: "01call".into(), endpoint_name: "pay".into(), service_name: "cards".into(), operation_name: "charge".into(),
            target_namespace: Some("billing".into()), caller_namespace: Some("default".into()), caller_instance: Some("caller-1".into()),
            caller_run: Some("run-1".into()), target_reference: Some("01REQUEST".into()), ..Call::default() };
        let dispatch = claimed(&call, &json!({"carrier": "billing", "handler": "billing.charge", "task_queue": "payments"}), 1);
        let expiry = DateTime::parse_from_rfc3339("2026-12-19T01:00:00Z").unwrap().with_timezone(&Utc);
        let envelope = envelope(&dispatch, Some("AA=="), 2, expiry, "node-1");
        assert_eq!(envelope["task"], json!({"id": "01REQUEST", "kind": "activity_task", "attempt": 2, "activity_attempt_id": "01REQUEST",
            "task_queue": "payments", "handler": "billing.charge", "connection": null, "idempotency_key": "01REQUEST"}));
        assert_eq!(envelope["workflow"], json!({"id": "caller-1", "run_id": "run-1"}));
        assert_eq!(envelope["payloads"]["arguments"], json!({"codec": "avro", "blob": "AA=="}));
        assert_eq!(envelope["lease"]["heartbeat_endpoint"], "/api/service-endpoints/pay/services/cards/operations/charge/service-calls/01call");
        assert_eq!(envelope["deadlines"], json!({"start_to_close": "2026-12-19T01:00:00.000000Z"}));
        assert_eq!(envelope["service_call"]["id"], "01call");
        let client = Call { id: "01call".into(), ..Call::default() };
        assert_eq!(claimed(&client, &json!({}), 1).workflow, json!({"id": "service-call:01call", "run_id": "01call"}));
    }
}
