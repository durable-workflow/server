use super::*;

// Server #1746, slice 5: cancellation and continuation of a service call
// whose `start_workflow` binding started a run in the target namespace
// (`billing`). As the published engine does:
// - an operator's cancel of a call whose policy propagates to its linked
//   workflow cancels that workflow (`DefaultServiceControlPlane::cancelCall`);
// - an open call follows its target's continue-as-new to the successor run
//   (`LinkedServiceCallCloser::advanceForContinuation`);
// - a cooperative cancellation of a caller waiting on such a call reaches the
//   target under the caller's root request, and the caller's delivery waits
//   for the target to close (`ServiceOperationCancellation`), while a call it
//   cannot reach refuses the request (`nexus_cooperative_cancellation_not_supported`).

pub(super) const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/invoices/operations";

fn start_invoice(propagates: bool) -> Value {
    let mut operation = json!({"handler_binding_kind": "start_workflow", "handler_target_reference": "invoice",
        "handler_binding": {"workflow_type": "invoice", "queue": "invoices"}, "operation_mode": "sync"});
    if propagates {
        operation["cancellation_policy"] = json!({"allow_cancel": true, "propagate_to_linked_workflow": true});
    }
    operation
}

pub(super) async fn billing_catalog(app: &Router) {
    namespaces::create(app, BILLING).await;
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "invoices"})),
    ] {
        let (status, body) = namespaces::scoped(app, BILLING, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (name, definition) in [("invoice", start_invoice(true)), ("plain", start_invoice(false))] {
        let mut definition = definition;
        definition["operation_name"] = json!(name);
        let (status, body) = namespaces::scoped(app, BILLING, "POST", OPERATIONS, definition).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
}

pub(super) fn call_command(operation: &str, key: &str) -> Value {
    json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay",
        "service_name": "invoices", "operation_name": operation, "request_payload": envelope(Payload::String("order-7".into())),
        "idempotency_key": key, "mode_override": "sync", "wait_for": "completed",
        "metadata": {"caller_sdk_language": "sdk-php"}})
}

/// Registers a worker on `queue` in `namespace` at protocol 1.20.
pub(super) async fn register_worker(app: &Router, namespace: &str, worker: &str, queue: &str, kind: &str, capabilities: Value) {
    let body = json!({"worker_id": worker, "task_queue": queue, "runtime": "php", "supported_workflow_types": [kind],
        "supported_activity_types": [], "capabilities": capabilities});
    let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

pub(super) fn nexus_capable() -> Value {
    json!(["cooperative_cancellation", "nexus_cooperative_cancellation"])
}

/// Polls `worker` on `queue` until it claims a workflow task.
pub(super) async fn claim(app: &Router, namespace: &str, worker: &str, queue: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if !body["task"].is_null() {
                break body["task"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.unwrap_or_else(|_| panic!("{worker} claims a task"))
}

async fn poll_once(app: &Router, namespace: &str, worker: &str, queue: &str) -> Value {
    let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

pub(super) async fn complete(app: &Router, namespace: &str, task: &Value, commands: Value) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    namespaces::scoped(app, namespace, "POST", &path, completion(task, commands)).await
}

async fn deliver(app: &Router, namespace: &str, task: &Value, request_id: &Value, sequence: i64, kind: &str) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap());
    namespaces::scoped(app, namespace, "POST", &path, json!({"lease_owner": task["lease_owner"],
        "workflow_task_attempt": task["workflow_task_attempt"], "request_id": request_id, "sequence": sequence, "call_kind": kind})).await
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall")))
        .cloned()
        .collect()
}

fn kinds(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

async fn scoped_history(app: &Router, namespace: &str, workflow: &Value, run: &Value) -> Value {
    let (status, body) = namespaces::scoped(app, namespace, "GET",
        &format!("/api/workflows/{}/runs/{}/history", workflow.as_str().unwrap(), run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].clone()
}

async fn shown(app: &Router, operation: &str, call: &str) -> Value {
    let (status, body) = namespaces::scoped(app, BILLING, "GET", &format!("{OPERATIONS}/{operation}/service-calls/{call}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A caller in `default` that made one authored call at sequence 1, and the
/// call's id and target.
struct Authored {
    caller: Value,
    call: String,
    target_instance: Value,
    target_run: Value,
}

async fn authored(app: &Router, workflow: &str, operation: &str, worker: &str) -> Authored {
    let (status, caller) = request(app, "POST", "/api/workflows", json!({"workflow_id": workflow, "workflow_type": "echo",
        "task_queue": "test", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{caller}");
    let task = claim(app, "default", worker, "test").await;
    let (status, body) = complete(app, "default", &task, json!([call_command(operation, &format!("{workflow}-key"))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let history = scoped_history(app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let started = &service_events(&history)[0]["payload"];
    assert_eq!(started["status"], "started", "{started}");
    Authored { caller, call: started["service_call_id"].as_str().unwrap().to_owned(),
        target_instance: started["linked_workflow_instance_id"].clone(), target_run: started["linked_workflow_run_id"].clone() }
}

#[tokio::test]
async fn an_operator_cancel_that_propagates_asks_the_linked_target_and_resumes_the_caller_once() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", json!([])).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", json!([])).await;
    let call = authored(&app, "propagated-cancel", "invoice", "caller-worker").await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    assert_eq!(target["run_id"], call.target_run, "{target}");
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The call is cancelled at once. The target is asked and can clean up.
    let (status, cancelled) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/service-calls/{}/cancel", call.call),
        json!({"reason": "customer withdrew"})).await;
    assert_eq!((status, cancelled["accepted"].clone(), cancelled["status"].clone(), cancelled["reason"].clone()),
        (StatusCode::OK, json!(true), json!("cancelled"), Value::Null), "{cancelled}");
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    let asked = events(&target_history, "CooperativeCancellationRequested");
    assert_eq!(asked.len(), 1, "{target_history}");
    assert_eq!(asked[0]["payload"]["cancellation"]["reason"], "customer withdrew", "{target_history}");
    let (status, described) = namespaces::scoped(&app, BILLING, "GET",
        &format!("/api/workflows/{}", call.target_instance.as_str().unwrap()), Value::Null).await;
    assert_eq!((status, described["is_terminal"].clone(), described["cancellation_request"]["request_id"].clone()),
        (StatusCode::OK, json!(false), asked[0]["payload"]["workflow_command_id"].clone()), "{described}");
    let row = shown(&app, "invoice", &call.call).await;
    let linked = &row["metadata"]["linked_cancel"];
    assert_eq!((linked["accepted"].clone(), linked["workflow_instance_id"].clone(), linked["run_id"].clone(),
        linked["status"].clone(), linked["reason"].clone(), linked["workflow_command_id"].clone()),
        (json!(true), call.target_instance.clone(), call.target_run.clone(), json!(202), Value::Null,
            asked[0]["payload"]["workflow_command_id"].clone()), "{row}");
    assert!(linked.get("payload").is_none(), "{linked}");
    assert_eq!(row["status"], "cancelled", "{row}");

    // The caller receives one ServiceCallCancelled and one task.
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    assert_eq!(resumed["run_id"], call.caller["run_id"], "{resumed}");
    assert!(poll_once(&app, "default", "caller-worker", "test").await.is_null(), "one resume");
    let history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    let service = service_events(&history);
    assert_eq!(service.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCancelled")], "{history}");
    assert_eq!((service[1]["payload"]["sequence"].clone(), service[1]["payload"]["exception_type"].clone(),
        service[1]["payload"]["service_call"]["status"].clone()),
        (json!(1), json!("service_call_cancelled"), json!("cancelled")), "{history}");

    // A repeated cancel finds the call closed and cancels nothing more.
    let (status, again) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/service-calls/{}/cancel", call.call),
        json!({"reason": "again"})).await;
    assert_eq!((status, again["accepted"].clone(), again["reason"].clone()),
        (StatusCode::CONFLICT, json!(false), json!("service_call_terminal")), "{again}");
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    assert_eq!(events(&target_history, "CooperativeCancellationRequested").len(), 1, "{target_history}");

    // A call whose policy does not propagate leaves its target running.
    let plain = authored(&app, "plain-cancel", "plain", "caller-worker").await;
    let (status, cancelled) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/plain/service-calls/{}/cancel", plain.call),
        json!({})).await;
    assert_eq!((status, cancelled["status"].clone()), (StatusCode::OK, json!("cancelled")), "{cancelled}");
    let (_, described) = namespaces::scoped(&app, BILLING, "GET",
        &format!("/api/workflows/{}", plain.target_instance.as_str().unwrap()), Value::Null).await;
    assert_ne!(described["status"], "cancelled", "{described}");
    assert!(shown(&app, "plain", &plain.call).await["metadata"].get("linked_cancel").is_none());

    // Cold replay reads the same caller history.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert_eq!(service_events(&cold), service);
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_operator_cancel_of_a_client_call_reaches_its_target() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let (status, executed) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/execute"),
        json!({"arguments": [], "mode_override": "async"})).await;
    assert_eq!((status, executed["status"].clone()), (StatusCode::OK, json!("started")), "{executed}");
    let call = executed["service_call_id"].as_str().unwrap().to_owned();
    let (status, cancelled) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/service-calls/{call}/cancel"),
        json!({})).await;
    assert_eq!((status, cancelled["status"].clone()), (StatusCode::OK, json!("cancelled")), "{cancelled}");
    let (_, described) = namespaces::scoped(&app, BILLING, "GET",
        &format!("/api/workflows/{}", executed["linked_workflow_instance_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(described["status"], "cancelled", "{described}");
    let row = shown(&app, "invoice", &call).await;
    assert_eq!((row["metadata"]["linked_cancel"]["accepted"].clone(), row["metadata"]["linked_cancel"]["reason"].clone()),
        (json!(true), Value::Null), "{row}");
    let target_history = scoped_history(&app, BILLING, &executed["linked_workflow_instance_id"], &executed["linked_workflow_run_id"]).await;
    assert_eq!(events(&target_history, "WorkflowCancelled")[0]["payload"]["reason"], "service_call_cancelled", "{target_history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_open_call_follows_its_target_through_continue_as_new() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", json!([])).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", json!([])).await;
    let call = authored(&app, "continued-target", "plain", "caller-worker").await;
    let first = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &first, json!([{"type": "continue_as_new"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The call is linked to the successor, which `advanceForContinuation`
    // stamps with the first run and the continuation event.
    let successor = claim(&app, BILLING, "invoice-worker", "invoices").await;
    assert_ne!(successor["run_id"], call.target_run, "{successor}");
    let row = shown(&app, "plain", &call.call).await;
    assert_eq!((row["status"].clone(), row["linked_workflow_run_id"].clone(), row["resolved_target_reference"].clone(),
        row["linked_workflow_instance_id"].clone(), row["metadata"]["linked_initial_workflow_run_id"].clone()),
        (json!("started"), successor["run_id"].clone(), successor["run_id"].clone(), call.target_instance.clone(), call.target_run.clone()),
        "{row}");
    assert!(row["metadata"]["linked_continuation_event_id"].is_string(), "{row}");
    // The caller still waits.
    assert!(poll_once(&app, "default", "caller-worker", "test").await.is_null());

    // The successor's close closes the call for its caller.
    let (status, body) = complete(&app, BILLING, &successor,
        json!([{"type": "complete_workflow", "result": envelope(Payload::String("paid".into()))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    assert_eq!(resumed["run_id"], call.caller["run_id"], "{resumed}");
    let history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    let service = service_events(&history);
    assert_eq!(service.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    let completed = &service[1]["payload"];
    assert_eq!((completed["response_payload"].clone(), completed["service_call"]["linked_workflow_run_id"].clone()),
        (envelope(Payload::String("paid".into())), successor["run_id"].clone()), "{completed}");

    // A propagating cancel after a continuation asks the current run.
    let moved = authored(&app, "continued-cancel", "invoice", "caller-worker").await;
    let first = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &first, json!([{"type": "continue_as_new"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let successor = shown(&app, "invoice", &moved.call).await["linked_workflow_run_id"].clone();
    assert_ne!(successor, moved.target_run);
    let (status, cancelled) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/service-calls/{}/cancel", moved.call),
        json!({})).await;
    assert_eq!((status, cancelled["status"].clone()), (StatusCode::OK, json!("cancelled")), "{cancelled}");
    let successor_history = scoped_history(&app, BILLING, &moved.target_instance, &successor).await;
    assert_eq!(events(&successor_history, "CooperativeCancellationRequested").len(), 1, "{successor_history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cooperative_cancellation_reaches_the_target_and_the_caller_waits_for_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;
    let call = authored(&app, "cooperative-caller", "invoice", "caller-worker").await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, requested) = request(&app, "POST", "/api/workflows/cooperative-caller/cancel",
        json!({"reason": "shutting down", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let root = requested["cancellation_request"]["request_id"].clone();

    // The caller's delivery at the call asks the target to cancel and waits
    // with its claim released.
    let caller_task = claim(&app, "default", "caller-worker", "test").await;
    let (status, waiting) = deliver(&app, "default", &caller_task, &root, 1, "service_operation").await;
    assert_eq!((status, waiting["delivered"].clone(), waiting["reason"].clone(), waiting["claim_released"].clone()),
        (StatusCode::OK, json!(false), json!("cancellation_waiting_for_service_operation"), json!(true)), "{waiting}");
    let caller_history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert!(events(&caller_history, "CooperativeCancellationDelivered").is_empty(), "{caller_history}");
    let root_context = events(&caller_history, "CooperativeCancellationRequested")[0]["payload"]["cancellation"].clone();
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    let target_request = events(&target_history, "CooperativeCancellationRequested");
    assert_eq!(target_request.len(), 1, "{target_history}");
    let context = &target_request[0]["payload"]["cancellation"];
    assert_eq!((context["root_request_id"].clone(), context["parent_request_id"].clone(), context["cleanup_deadline_at"].clone(),
        context["reason"].clone()), (root.clone(), root.clone(), root_context["cleanup_deadline_at"].clone(), json!("shutting down")), "{context}");
    assert_eq!(context["lineage"].as_array().unwrap().len(), 2, "{context}");
    assert_eq!(context["lineage"][1]["workflow_run_id"], call.target_run, "{context}");
    // The caller has no task until the call closes.
    assert!(poll_once(&app, "default", "caller-worker", "test").await.is_null());

    // The target takes the request at its wait and closes cancelled; the
    // call closes cancelled for the caller.
    let target_task = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, delivered) = deliver(&app, BILLING, &target_task, &context["request_id"], 1, "signal").await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    let (status, body) = complete(&app, BILLING, &target_task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(shown(&app, "invoice", &call.call).await["status"], "cancelled");

    // The caller resumes, and its repeated delivery at the call goes through.
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    let (status, delivered) = deliver(&app, "default", &resumed, &root, 1, "service_operation").await;
    assert_eq!((status, delivered["delivered"].clone(), delivered["sequence"].clone(), delivered["call_kind"].clone()),
        (StatusCode::OK, json!(true), json!(1), json!("service_operation")), "{delivered}");
    // A retried delivery replays the recorded one.
    let (status, again) = deliver(&app, "default", &resumed, &root, 1, "service_operation").await;
    assert_eq!((status, again["delivered"].clone()), (StatusCode::OK, json!(true)), "{again}");
    let (status, body) = complete(&app, "default", &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let caller_history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    let order = ["CooperativeCancellationRequested", "ServiceCallCancelled", "CooperativeCancellationDelivered", "WorkflowCancelled"];
    let seen = kinds(&caller_history);
    let positions: Vec<_> = order.iter().map(|kind| seen.iter().position(|event| event == kind).unwrap_or_else(|| panic!("{kind} in {seen:?}"))).collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{seen:?}");
    assert_eq!(events(&caller_history, "CooperativeCancellationDelivered").len(), 1);
    assert_eq!(events(&caller_history, "ServiceCallCancelled").len(), 1);
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    assert_eq!(events(&target_history, "CooperativeCancellationRequested").len(), 1, "one request reaches the target");

    // Cold replay reads the same caller history.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert_eq!(kinds(&cold), seen);
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cooperative_cancellation_the_call_cannot_carry_is_refused_before_anything_is_written() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;

    // A call whose policy does not propagate to its target.
    let plain = authored(&app, "plain-caller", "plain", "caller-worker").await;
    let (status, refused) = request(&app, "POST", "/api/workflows/plain-caller/cancel", json!({})).await;
    assert_eq!((status, refused["reason"].clone(), refused["call_kind"].clone(), refused["service_call"]["sequence"].clone(),
        refused["service_call"]["service_call_id"].clone(), refused["required_capabilities"].clone()),
        (StatusCode::CONFLICT, json!("nexus_cooperative_cancellation_not_supported"), json!("service_operation"), json!(1),
            json!(plain.call), nexus_capable()), "{refused}");
    assert_eq!(refused["unavailable"], json!(["nexus_cancellation_binding_or_policy_not_supported"]), "{refused}");
    assert!(refused["message"].is_string(), "{refused}");
    let history = scoped_history(&app, "default", &plain.caller["workflow_id"], &plain.caller["run_id"]).await;
    assert!(events(&history, "CooperativeCancellationRequested").is_empty(), "{history}");

    // A target with no worker that could take the request: retryable.
    let unattended = authored(&app, "unattended-caller", "invoice", "caller-worker").await;
    let (status, refused) = request(&app, "POST", "/api/workflows/unattended-caller/cancel", json!({})).await;
    assert_eq!((status, refused["reason"].clone(), refused["retryable"].clone(), refused["unavailable"].clone(),
        refused["target"]["run_id"].clone(), refused["call_kind"].clone()),
        (StatusCode::SERVICE_UNAVAILABLE, json!("nexus_cooperative_cancellation_temporarily_unavailable"), json!(true),
            json!(["target_matching_worker_unavailable"]), unattended.target_run.clone(), json!("service_operation")), "{refused}");
    // Target workers without cooperative cancellation: not retryable.
    register_worker(&app, BILLING, "plain-invoice-worker", "invoices", "invoice", json!([])).await;
    let (status, refused) = request(&app, "POST", "/api/workflows/unattended-caller/cancel", json!({})).await;
    assert_eq!((status, refused["reason"].clone(), refused["retryable"].clone(), refused["unavailable"].clone()),
        (StatusCode::CONFLICT, json!("nexus_cooperative_cancellation_not_supported"), json!(false),
            json!(["target_worker_cancellation_not_supported"])), "{refused}");

    // A caller whose workers lack the Nexus capability.
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", json!(["cooperative_cancellation"])).await;
    let (status, refused) = request(&app, "POST", "/api/workflows/unattended-caller/cancel", json!({})).await;
    assert_eq!((status, refused["reason"].clone(), refused["unavailable"].clone()),
        (StatusCode::CONFLICT, json!("nexus_cooperative_cancellation_not_supported"), json!(["capable_workflow_worker_unavailable"])),
        "{refused}");
    let history = scoped_history(&app, "default", &unattended.caller["workflow_id"], &unattended.caller["run_id"]).await;
    assert!(events(&history, "CooperativeCancellationRequested").is_empty(), "{history}");
    let target_history = scoped_history(&app, BILLING, &unattended.target_instance, &unattended.target_run).await;
    assert!(events(&target_history, "CooperativeCancellationRequested").is_empty(), "{target_history}");

    // Once a capable worker is back the request is accepted. A worker
    // without the Nexus capability is never offered the caller's task
    // (`WorkflowReplayEligibility`, slice 6), so only a capable claim can
    // deliver it at the call.
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    let (status, requested) = request(&app, "POST", "/api/workflows/unattended-caller/cancel", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    register_worker(&app, "default", "cooperative-only", "test", "echo", json!(["cooperative_cancellation"])).await;
    assert!(poll_once(&app, "default", "cooperative-only", "test").await.is_null(), "the older worker claims nothing");
    let task = claim(&app, "default", "caller-worker", "test").await;
    assert_eq!(task["run_id"], unattended.caller["run_id"], "{task}");
    let (status, waiting) = deliver(&app, "default", &task, &requested["cancellation_request"]["request_id"], 1, "service_operation").await;
    assert_eq!((status, waiting["reason"].clone()), (StatusCode::OK, json!("cancellation_waiting_for_service_operation")), "{waiting}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_authored_call_cannot_join_a_cancellation_scope() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    let (status, caller) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "scoped-caller", "workflow_type": "echo",
        "task_queue": "test", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{caller}");
    let task = claim(&app, "default", "caller-worker", "test").await;
    let mut command = call_command("invoice", "scoped-key");
    command["cancellation_scope_id"] = json!("scope-1");
    // The Server's scope guard refuses a scope on any command but the five
    // member kinds, as the engine's normalizer does, before anything is written.
    let (status, body) = complete(&app, "default", &task, json!([command])).await;
    assert_eq!((status, body["reason"].clone(), body["recorded"].clone()),
        (StatusCode::CONFLICT, json!("invalid_cancellation_scope_command"), json!(false)), "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    assert!(service_events(&history).is_empty(), "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cascaded_request_to_a_child_waiting_on_a_call_it_cannot_carry_is_rejected() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "parent-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, "default", "child-worker", "child-queue", "child", nexus_capable()).await;
    let (status, parent) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "cascade-parent", "workflow_type": "echo",
        "task_queue": "test", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");
    let task = claim(&app, "default", "parent-worker", "test").await;
    let mut child = child_command(1);
    child["queue"] = json!("child-queue");
    child["cancellation_policy"] = json!("try_cancel");
    let (status, body) = complete(&app, "default", &task, json!([child])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let child_task = claim(&app, "default", "child-worker", "child-queue").await;
    let (status, body) = complete(&app, "default", &child_task, json!([call_command("plain", "child-key")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // `recordCancellationRequest` runs `unsupportedReason` for a cascaded
    // request too: the child's call does not propagate, so its request is
    // recorded as rejected and the child is not asked to cancel.
    let (status, requested) = request(&app, "POST", "/api/workflows/cascade-parent/cancel", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let parent_task = claim(&app, "default", "parent-worker", "test").await;
    let (status, delivered) = deliver(&app, "default", &parent_task, &requested["cancellation_request"]["request_id"], 1, "child").await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    let history = scoped_history(&app, "default", &parent["workflow_id"], &parent["run_id"]).await;
    let marker = &events(&history, "ChildCancellationRequested")[0]["payload"];
    assert_eq!((marker["request_outcome"].clone(), marker["rejection_reason"].clone()),
        (json!("rejected"), json!("nexus_cooperative_cancellation_not_supported")), "{marker}");
    let child_history = scoped_history(&app, "default", &child_task["workflow_id"], &child_task["run_id"]).await;
    assert!(events(&child_history, "CooperativeCancellationRequested").is_empty(), "{child_history}");
    runtime.close().await;
    database.remove().await;
}

// Slice 8: a selection handle awaited at `sequence` over the operation range
// that starts at `operation`.
async fn deliver_handle(app: &Router, task: &Value, request_id: &Value, sequence: i64, operation: i64, span: i64) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap());
    namespaces::scoped(app, "default", "POST", &path, json!({"lease_owner": task["lease_owner"],
        "workflow_task_attempt": task["workflow_task_attempt"], "request_id": request_id, "sequence": sequence,
        "call_kind": "selection_handle", "operation_sequence": operation, "operation_sequence_span": span})).await
}

/// The caller events a delivery writes, in order.
fn delivery_kinds(history: &Value) -> Vec<String> {
    kinds(history).into_iter()
        .filter(|kind| kind.starts_with("ServiceCall") || kind.starts_with("Cooperative") || kind.starts_with("Workflow"))
        .collect()
}

#[tokio::test]
async fn a_selection_handle_over_a_call_waits_for_the_target_and_takes_the_delivery_at_the_handle() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;
    let call = authored(&app, "handle-caller", "invoice", "caller-worker").await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, requested) = request(&app, "POST", "/api/workflows/handle-caller/cancel",
        json!({"reason": "shutting down", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let root = requested["cancellation_request"]["request_id"].clone();

    // `callKindAt` names the call at the handle's operation sequence, so the
    // delivery asks the target to cancel and waits with its claim released,
    // as a delivery at the call does.
    let caller_task = claim(&app, "default", "caller-worker", "test").await;
    let (status, waiting) = deliver_handle(&app, &caller_task, &root, 2, 1, 1).await;
    assert_eq!((status, waiting["delivered"].clone(), waiting["reason"].clone(), waiting["claim_released"].clone()),
        (StatusCode::OK, json!(false), json!("cancellation_waiting_for_service_operation"), json!(true)), "{waiting}");
    let caller_history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert!(events(&caller_history, "CooperativeCancellationDelivered").is_empty(), "{caller_history}");
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    let target_request = events(&target_history, "CooperativeCancellationRequested");
    assert_eq!(target_request.len(), 1, "{target_history}");
    let context = target_request[0]["payload"]["cancellation"].clone();
    assert_eq!(context["root_request_id"], root, "{context}");
    assert!(poll_once(&app, "default", "caller-worker", "test").await.is_null(), "the caller waits for the call");

    // The target takes the request and closes; the call closes cancelled.
    let target_task = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, delivered) = deliver(&app, BILLING, &target_task, &context["request_id"], 1, "signal").await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    let (status, body) = complete(&app, BILLING, &target_task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(shown(&app, "invoice", &call.call).await["status"], "cancelled");

    // The wait holds the handle: a delivery at the call itself, or at
    // another handle, is refused, and the same handle takes the delivery.
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    let (status, elsewhere) = deliver(&app, "default", &resumed, &root, 1, "service_operation").await;
    assert_eq!((status, elsewhere["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_wait_boundary_mismatch")), "{elsewhere}");
    let (status, wider) = deliver_handle(&app, &resumed, &root, 2, 1, 2).await;
    assert_eq!(status, StatusCode::CONFLICT, "{wider}");
    let (status, delivered) = deliver_handle(&app, &resumed, &root, 2, 1, 1).await;
    assert_eq!((status, delivered["delivered"].clone(), delivered["sequence"].clone(), delivered["call_kind"].clone(),
        delivered["operation_sequence"].clone(), delivered["operation_sequence_span"].clone()),
        (StatusCode::OK, json!(true), json!(2), json!("selection_handle"), json!(1), json!(1)), "{delivered}");
    // A retried delivery replays the recorded one.
    let (status, again) = deliver_handle(&app, &resumed, &root, 2, 1, 1).await;
    assert_eq!((status, again), (StatusCode::OK, delivered.clone()));
    let (status, body) = complete(&app, "default", &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("cancelled")), "{body}");

    let caller_history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    let seen = delivery_kinds(&caller_history);
    assert_eq!(seen, ["WorkflowStarted", "ServiceCallStarted", "CooperativeCancellationRequested", "ServiceCallCancelled",
        "CooperativeCancellationDelivered", "WorkflowCancelled"]);
    let delivery = &events(&caller_history, "CooperativeCancellationDelivered")[0]["payload"];
    assert_eq!((delivery["sequence"].clone(), delivery["call_kind"].clone(), delivery["operation_sequence"].clone(),
        delivery.get("operation_sequence_span").cloned()), (json!(2), json!("selection_handle"), json!(1), None), "{delivery}");
    // One call, one target and one request reached it.
    assert_eq!(events(&caller_history, "ServiceCallStarted").len(), 1);
    let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
    assert_eq!(events(&target_history, "CooperativeCancellationRequested").len(), 1, "one request reaches the target");
    assert_eq!(events(&target_history, "WorkflowStarted").len(), 1, "{target_history}");

    // Cold replay reads the same caller history.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert_eq!(kinds(&cold), kinds(&caller_history));
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_selection_handle_over_a_closed_call_is_delivered_at_once_and_a_call_is_never_a_group_member() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;

    // The engine's normalizer takes group and selection metadata only on the
    // five member kinds, so a call is never a group or selection member.
    let (status, caller) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "grouped-caller", "workflow_type": "echo",
        "task_queue": "test", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{caller}");
    let task = claim(&app, "default", "caller-worker", "test").await;
    let group = json!({"parallel_group_id": "select-calls:1:2", "parallel_group_kind": "mixed", "parallel_group_mode": "select",
        "parallel_group_base_sequence": 1, "parallel_group_size": 2, "parallel_group_index": 0, "selection_member_key": "call",
        "selection_member_index": 0, "selection_member_base_sequence": 1, "selection_member_size": 1, "selection_member_kind": "timer"});
    let mut grouped = call_command("invoice", "grouped-key");
    for (field, value) in group.as_object().unwrap() {
        grouped[field] = value.clone();
    }
    grouped["parallel_group_path"] = json!([group]);
    let (status, body) = complete(&app, "default", &task, json!([grouped])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    assert!(service_events(&history).is_empty(), "{history}");

    // A call that closed after the request takes a handle's delivery at once,
    // and the target is never asked to cancel.
    let (status, body) = complete(&app, "default", &task, json!([call_command("invoice", "grouped-key")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let started = service_events(&history)[0]["payload"].clone();
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    assert_eq!(target["run_id"], started["linked_workflow_run_id"], "{target}");
    let (status, requested) = request(&app, "POST", "/api/workflows/grouped-caller/cancel", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let root = requested["cancellation_request"]["request_id"].clone();
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    // A span over the call is a group the call cannot belong to.
    let (status, span) = deliver_handle(&app, &resumed, &root, 2, 1, 2).await;
    assert_eq!(status, StatusCode::CONFLICT, "{span}");
    let (status, delivered) = deliver_handle(&app, &resumed, &root, 2, 1, 1).await;
    assert_eq!((status, delivered["delivered"].clone(), delivered["call_kind"].clone(), delivered["operation_sequence"].clone()),
        (StatusCode::OK, json!(true), json!("selection_handle"), json!(1)), "{delivered}");
    let (status, body) = complete(&app, "default", &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("cancelled")), "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    assert_eq!(delivery_kinds(&history), ["WorkflowStarted", "ServiceCallStarted", "CooperativeCancellationRequested",
        "ServiceCallCompleted", "CooperativeCancellationDelivered", "WorkflowCancelled"]);
    let target_history = scoped_history(&app, BILLING, &started["linked_workflow_instance_id"], &started["linked_workflow_run_id"]).await;
    assert!(events(&target_history, "CooperativeCancellationRequested").is_empty(), "{target_history}");

    // A call that resolved before the request is not eligible at a handle.
    let call = authored(&app, "resolved-caller", "invoice", "caller-worker").await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    let (status, body) = complete(&app, "default", &resumed, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, requested) = request(&app, "POST", "/api/workflows/resolved-caller/cancel", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let cleanup = claim(&app, "default", "caller-worker", "test").await;
    let (status, refused) = deliver_handle(&app, &cleanup, &requested["cancellation_request"]["request_id"], 3, 1, 1).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_not_eligible")), "{refused}");
    let history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
    assert!(events(&history, "CooperativeCancellationDelivered").is_empty(), "{history}");

    // Cold replay reads the same caller history.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &caller["workflow_id"], &caller["run_id"]).await;
    assert_eq!(delivery_kinds(&cold), ["WorkflowStarted", "ServiceCallStarted", "CooperativeCancellationRequested",
        "ServiceCallCompleted", "CooperativeCancellationDelivered", "WorkflowCancelled"]);
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

/// Server #2095: a target that doesn't end holds the caller's cancellation for
/// half of a cleanup time of 10 seconds, and not until its own end.
#[tokio::test]
async fn a_silent_target_holds_the_callers_cancellation_only_for_a_while() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;
    for (workflow, at_handle) in [("silent-call", false), ("silent-handle", true)] {
        let call = authored(&app, workflow, "invoice", "caller-worker").await;
        let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
        let (status, body) = complete(&app, BILLING, &target, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, requested) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"),
            json!({"reason": "stop", "cleanup_timeout_seconds": 10})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
        let root = requested["cancellation_request"]["request_id"].clone();
        let begun = std::time::Instant::now();
        let mut answers = Vec::new();
        let mut described = String::new();
        for _ in 0..2 {
            let task = claim(&app, "default", "caller-worker", "test").await;
            let (status, answer) = if at_handle {
                deliver_handle(&app, &task, &root, 2, 1, 1).await
            } else {
                deliver(&app, "default", &task, &root, 1, "service_operation").await
            };
            assert_eq!(status, StatusCode::OK, "{workflow}: {answer}");
            answers.push((answer["delivered"].clone(), answer["reason"].clone(), task));
            if answers.len() == 1 {
                let (_, run) = request(&app, "GET", &format!("/api/workflows/{workflow}/runs/{}/debug", call.caller["run_id"].as_str().unwrap()), Value::Null).await;
                described = run["execution"]["liveness_reason"].to_string();
            }
        }
        assert!(begun.elapsed() >= std::time::Duration::from_millis(4500), "{workflow}: {:?}", begun.elapsed());
        assert_eq!((&answers[0].0, &answers[0].1), (&json!(false), &json!("cancellation_waiting_for_service_operation")), "{workflow}");
        assert_eq!((&answers[1].0, &answers[1].1), (&json!(true), &Value::Null), "{workflow}");
        assert!(described.contains("The Server waits until service call invoice has closed, at the latest until "), "{workflow}: {described}");

        // The cleanup has its time, and the call is still open behind it.
        let (status, body) = complete(&app, "default", &answers[1].2, json!([
            {"type": "record_side_effect", "result": envelope(Payload::Long(1))},
            {"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{workflow}: {body}");
        assert_eq!(shown(&app, "invoice", &call.call).await["status"], "started", "{workflow}");
        let history = scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await;
        assert_eq!(delivery_kinds(&history), ["WorkflowStarted", "ServiceCallStarted", "CooperativeCancellationRequested",
            "CooperativeCancellationDelivered", "WorkflowCancelled"], "{workflow}");

        // The target's late end changes nothing for the caller.
        let target_history = scoped_history(&app, BILLING, &call.target_instance, &call.target_run).await;
        let asked = events(&target_history, "CooperativeCancellationRequested")[0]["payload"]["cancellation"]["request_id"].clone();
        let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
        let (status, body) = deliver(&app, BILLING, &target, &asked, 1, "signal").await;
        assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {body}");
        let (status, body) = complete(&app, BILLING, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        assert_eq!(shown(&app, "invoice", &call.call).await["status"], "cancelled", "{workflow}");
        assert_eq!(scoped_history(&app, "default", &call.caller["workflow_id"], &call.caller["run_id"]).await, history, "{workflow}");
    }
    runtime.close().await;
    database.remove().await;
}

/// A target that continues as a new run takes the request along, and its end
/// is still the end of the caller's wait.
#[tokio::test]
async fn a_target_that_continues_as_new_ends_the_callers_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", nexus_capable()).await;
    let call = authored(&app, "continued-wait", "invoice", "caller-worker").await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (_, requested) = request(&app, "POST", "/api/workflows/continued-wait/cancel", json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
    let root = requested["cancellation_request"]["request_id"].clone();
    let task = claim(&app, "default", "caller-worker", "test").await;
    let (status, waiting) = deliver(&app, "default", &task, &root, 1, "service_operation").await;
    assert_eq!((status, &waiting["delivered"]), (StatusCode::OK, &json!(false)), "{waiting}");
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "continue_as_new"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = claim(&app, BILLING, "invoice-worker", "invoices").await;
    assert_ne!(next["run_id"], call.target_run, "{next}");
    let (status, body) = complete(&app, BILLING, &next, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    let (status, delivered) = deliver(&app, "default", &resumed, &root, 1, "service_operation").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_call_that_was_over_before_the_request_takes_no_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", nexus_capable()).await;
    let mut accepted = call_command("invoice", "accepted-key");
    accepted["mode_override"] = json!("async");
    accepted["wait_for"] = json!("accepted");
    for (workflow, command, over) in [("accepted-caller", accepted, "ServiceCallStarted"),
        ("failed-caller", call_command("missing", "failed-key"), "ServiceCallFailed")]
    {
        let (status, caller) = request(&app, "POST", "/api/workflows", json!({"workflow_id": workflow, "workflow_type": "echo",
            "task_queue": "test", "input": envelope(Payload::Null)})).await;
        assert_eq!(status, StatusCode::CREATED, "{caller}");
        let task = claim(&app, "default", "caller-worker", "test").await;
        let (status, body) = complete(&app, "default", &task, json!([command])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
        assert_eq!(service_events(&history)[0]["event_type"], over, "{history}");
        let task = claim(&app, "default", "caller-worker", "test").await;
        let (status, body) = complete(&app, "default", &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, requested) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
        let root = &requested["cancellation_request"]["request_id"];

        // The workflow waits for the timer behind the call.
        let task = claim(&app, "default", "caller-worker", "test").await;
        let (status, refused) = deliver(&app, "default", &task, root, 1, "service_operation").await;
        assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_not_eligible")), "{refused}");
        let (status, delivered) = deliver(&app, "default", &task, root, 2, "timer").await;
        assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
        let (status, body) = complete(&app, "default", &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("cancelled")), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}
