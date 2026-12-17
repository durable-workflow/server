use super::*;

// Server #1746: a service call written in workflow code. The caller in
// `default` sends `start_service_operation` for an operation registered in
// `billing` with a `start_workflow` binding. Native records the published
// engine's history: `ServiceCallStarted` with the caller's turn, then one
// terminal `ServiceCallCompleted`, `ServiceCallFailed` or
// `ServiceCallCancelled` at the same sequence when the target run closes,
// with a workflow task that resumes the caller.

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/invoices/operations";

async fn billing_catalog(app: &Router, operations: &[(&str, Value)]) {
    namespaces::create(app, BILLING).await;
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "invoices"})),
    ] {
        let (status, body) = namespaces::scoped(app, BILLING, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (name, definition) in operations {
        let mut definition = definition.clone();
        definition["operation_name"] = json!(name);
        if definition.get("operation_mode").is_none() {
            definition["operation_mode"] = json!("sync");
        }
        let (status, body) = namespaces::scoped(app, BILLING, "POST", OPERATIONS, definition).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
}

fn start_invoice() -> Value {
    json!({"handler_binding_kind": "start_workflow", "handler_target_reference": "invoice",
        "handler_binding": {"workflow_type": "invoice", "queue": "invoices"}})
}

fn request_payload() -> Value {
    envelope(Payload::String("order-7".into()))
}

fn call_command(operation: &str, options: Value) -> Value {
    let mut command = json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay",
        "service_name": "invoices", "operation_name": operation, "request_payload": request_payload(),
        "idempotency_key": format!("caller-key-{operation}"), "mode_override": "sync", "wait_for": "completed",
        "metadata": {"caller_sdk_language": "sdk-php"}});
    for (key, value) in options.as_object().cloned().unwrap_or_default() {
        command[key] = value;
    }
    command
}

/// The caller's run, started in `default`, and its first leased task.
async fn caller(app: &Router, workflow: &str) -> (Value, Value) {
    register(app, "caller-worker", json!(["echo"]), json!([])).await;
    let started = start(app, workflow).await;
    let task = poll(app, "caller-worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    (started, task)
}

async fn target_task(app: &Router) -> Value {
    let (status, body) = namespaces::scoped(app, BILLING, "POST", "/api/worker/register", json!({"worker_id": "invoice-worker",
        "task_queue": "invoices", "runtime": "php", "supported_workflow_types": ["invoice"], "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = namespaces::scoped(app, BILLING, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "invoice-worker", "task_queue": "invoices", "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn finish_target(app: &Router, task: &Value, commands: Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let (status, body) = namespaces::scoped(app, BILLING, "POST", &path, completion(task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall") || kind.starts_with("ServiceOperation")))
        .cloned()
        .collect()
}

async fn rows(database: &TestDatabase, sql: &str) -> Vec<(String, String)> {
    text_rows(database, sql, sql, sql).await
}

#[tokio::test]
async fn an_authored_start_workflow_call_runs_its_target_and_resumes_the_caller_with_the_result() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice())]).await;
    let (caller_run, task) = caller(&app, "authored-caller").await;
    // Native does not advertise the command until every handler kind runs.
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    let commands = &info["worker_protocol"]["server_capabilities"]["supported_workflow_task_commands"];
    assert!(status == StatusCode::OK && commands.as_array().is_some_and(|commands| !commands.is_empty()), "{info}");
    assert!(!commands.as_array().unwrap().contains(&json!("start_service_operation")), "{commands}");
    assert_eq!(info["capabilities"]["nexus"], false, "{info}");

    let (status, body) = finish_task(&app, &task, json!([call_command("invoice", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");

    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.len(), 1, "{history}");
    let started = &events[0];
    assert_eq!(started["event_type"], "ServiceCallStarted", "{started}");
    let payload = &started["payload"];
    let call_id = payload["service_call_id"].as_str().unwrap().to_owned();
    assert_eq!((payload["sequence"].clone(), payload["endpoint_name"].clone(), payload["service_name"].clone(),
        payload["operation_name"].clone(), payload["operation_mode"].clone(), payload["wait_for"].clone(),
        payload["status"].clone(), payload["outcome"].clone(), payload["resolved_binding_kind"].clone(),
        payload["caller_sdk_language"].clone(), payload["payload_codec"].clone(), payload["request_payload"].clone()),
        (json!(1), json!("pay"), json!("invoices"), json!("invoice"), json!("sync"), json!("completed"), json!("started"),
            json!("accepted"), json!("workflow_run"), json!("sdk-php"), json!("avro"), request_payload()["blob"].clone()), "{payload}");
    assert_eq!((payload["caller_workflow_run_id"].clone(), payload["workflow_run_id"].clone()),
        (caller_run["run_id"].clone(), caller_run["run_id"].clone()));
    assert_eq!((payload["service_call"]["service_call_id"].clone(), payload["service_call"]["status"].clone(),
        payload["service_call"]["target_namespace"].clone(), payload["service_call"]["caller_namespace"].clone()),
        (json!(call_id), json!("started"), json!(BILLING), json!("default")), "{payload}");
    assert_eq!(payload["service_call"], payload["response_or_failure_surface"]);
    let target_run = payload["linked_workflow_run_id"].clone();
    assert!(target_run.is_string() && payload["linked_workflow_instance_id"].is_string(), "{payload}");
    assert!(payload.get("exception_type").is_none() && payload.get("response_payload").is_none(), "{payload}");
    // A caller that waits for completion gets no task until the call closes.
    assert!(poll(&app, "caller-worker", "workflow").await.is_null());

    // The target runs in `billing` with the request as its arguments.
    let target = target_task(&app).await;
    assert_eq!(target["run_id"], target_run, "{target}");
    let (status, described) = namespaces::scoped(&app, BILLING, "GET",
        &format!("/api/workflows/{}", payload["linked_workflow_instance_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!((status, described["workflow_type"].clone()), (StatusCode::OK, json!("invoice")), "{described}");
    finish_target(&app, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::String("paid".into()))}])).await;

    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "{resumed}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    let completed = &events[1]["payload"];
    assert_eq!((completed["sequence"].clone(), completed["service_call_id"].clone(), completed["status"].clone(),
        completed["outcome"].clone(), completed["response_payload"].clone(), completed["service_call"]["status"].clone(),
        completed["service_call"]["result_envelope"].clone(), completed["request_payload"].clone()),
        (json!(1), json!(call_id), json!("completed"), json!("completed"), envelope(Payload::String("paid".into())),
            json!("completed"), envelope(Payload::String("paid".into())), request_payload()["blob"].clone()), "{completed}");
    assert!(completed.get("exception_type").is_none(), "{completed}");

    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/invoice/service-calls/{call_id}"), Value::Null).await;
    assert_eq!((status, shown["status"].clone(), shown["outcome"].clone(), shown["linked_workflow_run_id"].clone(),
        shown["caller_workflow_run_id"].clone(), shown["retry_attempt_count"].clone()),
        (StatusCode::OK, json!("completed"), json!("completed"), target_run.clone(), caller_run["run_id"].clone(), json!(1)), "{shown}");
    let (status, calls) = request(&app, "GET", "/api/workflows/authored-caller/nexus-operations", Value::Null).await;
    assert_eq!((status, calls["count"].clone(), calls["nexus_operations"][0]["service_call_id"].clone()),
        (StatusCode::OK, json!(1), json!(call_id)), "{calls}");

    let (status, body) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::String("done".into()))}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("completed")), "{body}");

    // Cold replay: a fresh node reads the same history, and one call ran
    // exactly one target.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(service_events(&cold), events);
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(call_id.clone(), "completed".to_owned())]);
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE namespace='billing'").await,
        [(target_run.as_str().unwrap().to_owned(), BILLING.to_owned())]);
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_target_resumes_the_caller_with_a_typed_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice())]).await;
    let (caller_run, task) = caller(&app, "authored-failure").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("invoice", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let target = target_task(&app).await;
    finish_target(&app, &target, json!([{"type": "fail_workflow", "message": "The invoice approval was denied.",
        "exception_type": "invoice_declined", "exception_class": "App\\InvoiceDeclined"}])).await;

    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "{resumed}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    let failed = &events[1]["payload"];
    assert_eq!((failed["sequence"].clone(), failed["status"].clone(), failed["outcome"].clone(), failed["exception_type"].clone(),
        failed["exception_class"].clone(), failed["message"].clone(), failed["code"].clone()),
        (json!(1), json!("failed"), json!("handler_failed"), json!("invoice_declined"), json!("RuntimeException"),
            json!("The invoice approval was denied."), json!(0)), "{failed}");
    assert_eq!(failed["exception"], json!({"class": "RuntimeException", "type": "invoice_declined",
        "message": "The invoice approval was denied.", "code": 0}));
    let surface = &failed["service_call"];
    assert_eq!((surface["status"].clone(), surface["service_error_type"].clone(), surface["caller_observed_error_type"].clone(),
        surface["typed_error_message"].clone(), surface["failure_message"].clone()),
        (json!("failed"), json!("invoice_declined"), json!("invoice_declined"), json!("The invoice approval was denied."),
            json!("The invoice approval was denied.")), "{surface}");
    assert!(failed["response_payload"].is_null(), "{failed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_retried_caller_completion_admits_one_call_and_one_target() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice())]).await;
    let (caller_run, task) = caller(&app, "authored-retry").await;
    let command = call_command("invoice", json!({}));
    let (status, first) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, first["recorded"].clone()), (StatusCode::OK, json!(true)), "{first}");
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone(), again["reason"].clone()),
        (StatusCode::OK, json!(false), json!("already_completed")), "{again}");

    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(service_events(&history).len(), 1, "{history}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await.len(), 1);
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE namespace='billing'").await.len(), 1);
    // The call's key is the command's, so a later admission under it, from
    // this caller, reuses the call instead of starting another target.
    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/invoice/service-calls/{}",
        service_events(&history)[0]["payload"]["service_call_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!((status, shown["idempotency_key"].clone()), (StatusCode::OK, json!("caller-key-invoice")), "{shown}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_accepted_wait_resumes_at_admission_and_records_no_terminal_event() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice())]).await;
    let (caller_run, task) = caller(&app, "authored-accepted").await;
    let (status, body) = finish_task(&app, &task,
        json!([call_command("invoice", json!({"mode_override": "async", "wait_for": "accepted"}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "the caller resumes at admission: {resumed}");
    let target = target_task(&app).await;
    finish_target(&app, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::String("paid".into()))}])).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(), [json!("ServiceCallStarted")], "{history}");
    assert_eq!((events[0]["payload"]["wait_for"].clone(), events[0]["payload"]["operation_mode"].clone()),
        (json!("accepted"), json!("async")));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn boundary_refusals_fail_the_call_in_the_callers_history() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut guarded = start_invoice();
    guarded["boundary_policy"] = json!({"required_roles": ["nexus-caller"]});
    billing_catalog(&app, &[("guarded", guarded)]).await;
    let (caller_run, task) = caller(&app, "authored-refused").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("guarded", json!({})), call_command("missing", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "a failed admission resumes the caller: {resumed}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| (event["event_type"].clone(), event["payload"]["sequence"].clone(),
        event["payload"]["outcome"].clone(), event["payload"]["exception_type"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallFailed"), json!(1), json!("rejected_forbidden"), json!("missing_required_role")),
            (json!("ServiceCallFailed"), json!(2), json!("rejected_not_found"), json!("unknown_target"))], "{history}");
    assert!(events.iter().all(|event| event["payload"]["linked_workflow_run_id"].is_null()));
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE namespace='billing'").await.len(), 0);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn unsupported_authored_calls_are_refused_before_anything_is_written() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("notify", json!({"handler_binding_kind": "invocable_http",
        "handler_target_reference": "https://carrier.example/notify"})), ("invoice", start_invoice())]).await;
    let (caller_run, task) = caller(&app, "authored-unsupported").await;
    for (command, status, field) in [
        // Later slices: the invocable carrier kind, and these options.
        (call_command("notify", json!({})), StatusCode::NOT_IMPLEMENTED, None),
        (call_command("invoice", json!({"memo": {"a": "b"}})), StatusCode::NOT_IMPLEMENTED, None),
        // The engine's command rules.
        (call_command("invoice", json!({"wait_for": "forever"})), StatusCode::UNPROCESSABLE_ENTITY, Some("wait_for")),
        (call_command("invoice", json!({"mode_override": "parallel"})), StatusCode::UNPROCESSABLE_ENTITY, Some("mode_override")),
        (call_command("invoice", json!({"endpoint_name": ""})), StatusCode::UNPROCESSABLE_ENTITY, Some("endpoint_name")),
        (call_command("invoice", json!({"wait_timeout_seconds": -1})), StatusCode::UNPROCESSABLE_ENTITY, Some("wait_timeout_seconds")),
        (call_command("invoice", json!({"principal_subject": "admin"})), StatusCode::UNPROCESSABLE_ENTITY, Some("principal_subject")),
        (call_command("invoice", json!({"caller_namespace": "other"})), StatusCode::UNPROCESSABLE_ENTITY, Some("caller_namespace")),
    ] {
        let (answer, body) = finish_task(&app, &task, json!([command])).await;
        assert_eq!(answer, status, "{command}: {body}");
        if let Some(field) = field {
            assert!(body["errors"].get(format!("commands.0.{field}")).is_some(), "{field}: {body}");
        }
    }
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert!(service_events(&history).is_empty(), "{history}");
    assert!(rows(&database, "SELECT id,status FROM workflow_service_calls").await.is_empty());
    // The task is still the worker's to complete.
    let (status, body) = finish_task(&app, &task, json!([call_command("invoice", json!({}))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn deadline_expiry_and_cancellation_close_the_call_for_its_caller_once() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut timed = start_invoice();
    timed["deadline_policy"] = json!({"timeout_seconds": 1});
    billing_catalog(&app, &[("timed", timed), ("invoice", start_invoice())]).await;
    register(&app, "caller-worker", json!(["echo"]), json!([])).await;

    // A deadline the target outlives fails the call when a read finds it
    // due; the target's later close changes nothing.
    let timed_caller = start(&app, "authored-deadline").await;
    let task = poll(&app, "caller-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("timed", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &timed_caller["workflow_id"], &timed_caller["run_id"]).await;
    let timed_call = service_events(&history)[0]["payload"]["service_call_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/timed/service-calls/{timed_call}"), Value::Null).await;
    assert_eq!((status, shown["outcome"].clone()), (StatusCode::OK, json!("timed_out")), "{shown}");
    let target = target_task(&app).await;
    finish_target(&app, &target, json!([{"type": "complete_workflow", "result": envelope(Payload::String("late".into()))}])).await;
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], timed_caller["run_id"], "{resumed}");
    assert!(poll(&app, "caller-worker", "workflow").await.is_null(), "one resume");
    let history = run_history(&app, &timed_caller["workflow_id"], &timed_caller["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    assert_eq!((events[1]["payload"]["exception_type"].clone(), events[1]["payload"]["message"].clone(),
        events[1]["payload"]["service_call"]["outcome"].clone()),
        (json!("ServiceCallTimedOut"), json!("Service call deadline expired."), json!("timed_out")), "{history}");
    let (_, finished) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(finished["run_status"], "completed", "{finished}");

    // An operator's cancellation of the call reaches its caller.
    let cancelled_caller = start(&app, "authored-cancelled").await;
    let task = poll(&app, "caller-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("invoice", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &cancelled_caller["workflow_id"], &cancelled_caller["run_id"]).await;
    let call = service_events(&history)[0]["payload"]["service_call_id"].as_str().unwrap().to_owned();
    let (status, cancelled) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/service-calls/{call}/cancel"),
        json!({"reason": "customer withdrew"})).await;
    assert_eq!((status, cancelled["status"].clone()), (StatusCode::OK, json!("cancelled")), "{cancelled}");
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], cancelled_caller["run_id"], "{resumed}");
    let history = run_history(&app, &cancelled_caller["workflow_id"], &cancelled_caller["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCancelled")], "{history}");
    assert_eq!((events[1]["payload"]["exception_type"].clone(), events[1]["payload"]["message"].clone(),
        events[1]["payload"]["service_call"]["status"].clone()),
        (json!("service_call_cancelled"), json!("customer withdrew"), json!("cancelled")), "{history}");
    runtime.close().await;
    database.remove().await;
}
