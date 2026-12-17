use super::*;

// Server #1746, slice 2: service calls whose handler signals, updates or
// queries a workflow in the target namespace (`billing`), from workflow code
// (`start_service_operation`) and from the client execute route. The engine
// completes a signal's call when the signal is accepted, an update's with the
// update's outcome, and a query's with its answer.

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/ledger/operations";
const TARGET_QUEUE: &str = "ledgers";

fn parameter(name: &str, kind: &str) -> Value {
    json!({"name": name, "type": kind, "required": true, "variadic": false, "default_available": false, "allows_null": false})
}

async fn billing_catalog(app: &Router) {
    namespaces::create(app, BILLING).await;
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "ledger"})),
    ] {
        let (status, body) = namespaces::scoped(app, BILLING, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (name, definition) in [
        ("approve", json!({"handler_binding_kind": "signal_workflow", "handler_binding": {"signal_name": "approve"}})),
        ("set", json!({"handler_binding_kind": "update_workflow", "handler_binding": {"update_name": "set"}})),
        ("unknown-update", json!({"handler_binding_kind": "update_workflow", "handler_binding": {"update_name": "missing"}})),
        ("guarded", json!({"handler_binding_kind": "update_workflow", "handler_binding": {"update_name": "guarded"}})),
        ("status", json!({"handler_binding_kind": "query_workflow", "handler_binding": {"query_name": "status"}})),
        ("invoice", json!({"handler_binding_kind": "start_workflow", "handler_binding": {"workflow_type": "ledger",
            "queue": TARGET_QUEUE}})),
    ] {
        let mut definition = definition;
        definition["operation_name"] = json!(name);
        definition["operation_mode"] = json!("sync");
        let (status, body) = namespaces::scoped(app, BILLING, "POST", OPERATIONS, definition).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
    let (status, body) = namespaces::scoped(app, BILLING, "POST", "/api/worker/register", json!({"worker_id": "ledger-worker",
        "task_queue": TARGET_QUEUE, "runtime": "php", "supported_workflow_types": ["ledger"], "supported_activity_types": [],
        "capabilities": ["query_tasks", "workflow_updates", "update_validation_tasks"], "workflow_command_contracts": {"ledger": {
            "signals": ["approve"], "signal_contracts": [{"name": "approve", "parameters": [parameter("note", "string")]}],
            "updates": ["set", "guarded"], "update_validators": ["guarded"], "update_contracts": [
                {"name": "set", "parameters": [parameter("value", "int")]}, {"name": "guarded", "parameters": [parameter("value", "int")]}],
            "queries": ["status"], "query_contracts": [{"name": "status", "parameters": []}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn target(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    namespaces::scoped(app, BILLING, "POST", path, body).await
}

async fn target_poll(app: &Router, kind: &str) -> Value {
    let (status, body) = target(app, &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": "ledger-worker", "task_queue": TARGET_QUEUE, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Polls the target worker until a task of `kind` is offered.
async fn target_task(app: &Router, kind: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = target_poll(app, kind).await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.unwrap_or_else(|_| panic!("a {kind} task is offered"))
}

async fn finish_target(app: &Router, task: &Value, commands: Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let (status, body) = target(app, &path, completion(task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A ledger run in `billing`, waiting for its `approve` signal.
async fn ledger(app: &Router, id: &str) -> Value {
    let (status, started) = target(app, "/api/workflows", json!({"workflow_id": id, "workflow_type": "ledger",
        "task_queue": TARGET_QUEUE})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = target_task(app, "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    finish_target(app, &task, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    started
}

fn arguments(values: Vec<Payload>) -> Value {
    envelope(Payload::Array(values))
}

fn call_command(operation: &str, instance: &str, request: Value) -> Value {
    json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay", "service_name": "ledger",
        "operation_name": operation, "request_payload": request, "idempotency_key": format!("caller-key-{operation}-{instance}"),
        "mode_override": "sync", "wait_for": "completed", "target_workflow_instance_id": instance,
        "metadata": {"caller_sdk_language": "sdk-php"}})
}

/// The caller's run in `default`, and its first leased task.
async fn caller(app: &Router, workflow: &str) -> (Value, Value) {
    register(app, "caller-worker", json!(["echo"]), json!([])).await;
    let started = start(app, workflow).await;
    let task = poll(app, "caller-worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    (started, task)
}

/// Polls the caller's worker until its run is resumed.
async fn resumed(app: &Router, run: &Value) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = poll(app, "caller-worker", "workflow").await;
            if !task.is_null() {
                assert_eq!(task["run_id"], *run, "{task}");
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the caller resumes")
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall") || kind.starts_with("ServiceOperation")))
        .cloned()
        .collect()
}

fn kinds(events: &[Value]) -> Vec<Value> {
    events.iter().map(|event| event["event_type"].clone()).collect()
}

async fn target_history(app: &Router, started: &Value) -> Value {
    let path = format!("/api/workflows/{}/runs/{}/history", started["workflow_id"].as_str().unwrap(),
        started["run_id"].as_str().unwrap());
    let (status, body) = namespaces::scoped(app, BILLING, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].clone()
}

fn events_of(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).cloned().collect()
}

async fn rows(database: &TestDatabase, sql: &str) -> Vec<(String, String)> {
    text_rows(database, sql, sql, sql).await
}

async fn show(app: &Router, operation: &str, call: &str) -> Value {
    let (status, shown) = namespaces::scoped(app, BILLING, "GET", &format!("{OPERATIONS}/{operation}/service-calls/{call}"),
        Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    shown
}

/// Cold replay: a fresh node reads the caller's history unchanged.
async fn cold_history(database: &TestDatabase, caller: &Value) -> Vec<Value> {
    let fresh = database.open().await.unwrap();
    let history = run_history(&router(fresh.clone()), &caller["workflow_id"], &caller["run_id"]).await;
    fresh.close().await;
    service_events(&history)
}

#[tokio::test]
async fn an_authored_signal_call_completes_when_the_signal_is_accepted() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let target_run = ledger(&app, "ledger-signal").await;
    let (caller_run, task) = caller(&app, "signal-caller").await;
    let command = call_command("approve", "ledger-signal", arguments(vec![Payload::String("ok".into())]));
    let (status, body) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    // A retried completion replays its receipt: no second call or signal.
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone()), (StatusCode::OK, json!(false)), "{again}");

    // The call completed in the caller's turn: one terminal event, and the
    // caller resumes at once with a null result.
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallCompleted")], "{history}");
    let payload = &events[0]["payload"];
    let call = payload["service_call_id"].as_str().unwrap().to_owned();
    assert_eq!((payload["sequence"].clone(), payload["status"].clone(), payload["outcome"].clone(),
        payload["resolved_binding_kind"].clone(), payload["response_payload"].clone(), payload["linked_workflow_instance_id"].clone(),
        payload["linked_workflow_run_id"].clone()),
        (json!(1), json!("completed"), json!("completed"), json!("workflow_signal"), envelope(Payload::Null), json!("ledger-signal"),
            target_run["run_id"].clone()), "{payload}");
    assert_eq!(payload["service_call"]["result_envelope"], envelope(Payload::Null), "{payload}");
    assert!(payload.get("exception_type").is_none(), "{payload}");
    resumed(&app, &caller_run["run_id"]).await;

    // The target received the signal with the request as its arguments,
    // recorded under the call.
    let received = events_of(&target_history(&app, &target_run).await, "SignalReceived");
    assert_eq!(received.len(), 1, "{received:?}");
    assert_eq!(received[0]["payload"]["signal_name"], "approve");
    let shown = show(&app, "approve", &call).await;
    assert_eq!((shown["status"].clone(), shown["resolved_target_reference"].clone(), shown["metadata"]["signal_name"].clone(),
        shown["retry_attempt_count"].clone(), shown["caller_workflow_run_id"].clone()),
        (json!("completed"), received[0]["payload"]["workflow_command_id"].clone(), json!("approve"), json!(1),
            caller_run["run_id"].clone()), "{shown}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(call.clone(), "completed".to_owned())]);
    assert_eq!(rows(&database, "SELECT id,command_type FROM workflow_commands WHERE command_type='signal'").await.len(), 1);
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_authored_update_call_closes_with_the_update_outcome() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let target_run = ledger(&app, "ledger-update").await;
    let (caller_run, task) = caller(&app, "update-caller").await;
    let command = call_command("set", "ledger-update", arguments(vec![Payload::Long(5)]));
    let (status, body) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone()), (StatusCode::OK, json!(false)), "{again}");

    // Admitted and accepted on the target: the call starts, linked to the
    // update, and the caller waits for the outcome.
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted")], "{history}");
    let payload = &events[0]["payload"];
    let call = payload["service_call_id"].as_str().unwrap().to_owned();
    let update = payload["linked_workflow_update_id"].clone();
    assert!(update.is_string(), "{payload}");
    assert_eq!((payload["status"].clone(), payload["resolved_binding_kind"].clone(), payload["resolved_target_reference"].clone(),
        payload["linked_workflow_run_id"].clone()),
        (json!("started"), json!("workflow_update"), update.clone(), target_run["run_id"].clone()), "{payload}");
    assert!(poll(&app, "caller-worker", "workflow").await.is_null());
    let accepted = events_of(&target_history(&app, &target_run).await, "UpdateAccepted");
    assert_eq!((accepted.len(), accepted[0]["payload"]["update_id"].clone(), accepted[0]["payload"]["update_name"].clone()),
        (1, update.clone(), json!("set")), "{accepted:?}");

    // The target applies the update; its result completes the call.
    let applied = target_task(&app, "workflow").await;
    assert_eq!(applied["workflow_update_id"], update, "{applied}");
    finish_target(&app, &applied, json!([{"type": "complete_update", "update_id": update, "result": envelope(Payload::Long(6))}])).await;
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    let completed = &events[1]["payload"];
    assert_eq!((completed["sequence"].clone(), completed["status"].clone(), completed["response_payload"].clone(),
        completed["service_call"]["result_envelope"].clone(), completed["linked_workflow_update_id"].clone()),
        (json!(1), json!("completed"), envelope(Payload::Long(6)), envelope(Payload::Long(6)), update.clone()), "{completed}");
    let shown = show(&app, "set", &call).await;
    assert_eq!((shown["status"].clone(), shown["linked_workflow_update_id"].clone(), shown["retry_attempt_count"].clone()),
        (json!("completed"), update.clone(), json!(1)), "{shown}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_updates").await.len(), 1);
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_authored_query_call_completes_with_the_answer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let target_run = ledger(&app, "ledger-query").await;
    let (caller_run, task) = caller(&app, "query-caller").await;
    let command = call_command("status", "ledger-query", arguments(vec![]));
    let (status, body) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone()), (StatusCode::OK, json!(false)), "{again}");

    // The query runs after the caller's turn commits: one query task.
    let query = target_task(&app, "query").await;
    assert_eq!((query["workflow_id"].clone(), query["query_name"].clone(), query["query_arguments"].clone()),
        (json!("ledger-query"), json!("status"), arguments(vec![])), "{query}");
    assert_eq!(query["command_context"]["caller"]["type"], "service_call", "{query}");
    let path = format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": query["query_task_attempt"],
        "result_envelope": envelope(Payload::String("balanced".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    assert!(target_poll(&app, "query").await.is_null(), "one query");

    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    assert_eq!((events[0]["payload"]["status"].clone(), events[0]["payload"]["resolved_binding_kind"].clone()),
        (json!("accepted"), json!("workflow_query")), "{history}");
    let completed = &events[1]["payload"];
    let call = completed["service_call_id"].as_str().unwrap().to_owned();
    assert_eq!((completed["status"].clone(), completed["response_payload"].clone(), completed["linked_workflow_run_id"].clone()),
        (json!("completed"), envelope(Payload::String("balanced".into())), target_run["run_id"].clone()), "{completed}");
    let shown = show(&app, "status", &call).await;
    assert_eq!((shown["status"].clone(), shown["metadata"]["query_name"].clone(), shown["retry_attempt_count"].clone(),
        shown["metadata"].get("service_call_dispatch").is_none()), (json!("completed"), json!("status"), json!(1), true), "{shown}");
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn authored_calls_to_a_missing_or_refusing_target_fail_with_typed_failures() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let closed = ledger(&app, "ledger-closed").await;
    let (status, body) = target(&app, &format!("/api/workflows/{}/terminate", closed["workflow_id"].as_str().unwrap()),
        json!({"reason": "closed for the test"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let open = ledger(&app, "ledger-open").await;
    let (caller_run, task) = caller(&app, "refused-caller").await;
    let (status, body) = finish_task(&app, &task, json!([
        call_command("approve", "ghost", arguments(vec![Payload::String("ok".into())])),
        call_command("set", "ghost", arguments(vec![Payload::Long(1)])),
        call_command("status", "ghost", arguments(vec![])),
        call_command("approve", "ledger-closed", arguments(vec![Payload::String("ok".into())])),
        call_command("set", "ledger-closed", arguments(vec![Payload::Long(1)])),
        call_command("unknown-update", "ledger-open", arguments(vec![Payload::Long(1)])),
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| (event["event_type"].clone(), event["payload"]["sequence"].clone(),
        event["payload"]["outcome"].clone(), event["payload"]["exception_type"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallFailed"), json!(1), json!("handler_failed"), json!("instance_not_found")),
            (json!("ServiceCallFailed"), json!(2), json!("handler_failed"), json!("instance_not_found")),
            (json!("ServiceCallFailed"), json!(3), json!("handler_failed"), json!("instance_not_found")),
            (json!("ServiceCallFailed"), json!(4), json!("handler_failed"), json!("run_not_active")),
            (json!("ServiceCallFailed"), json!(5), json!("handler_failed"), json!("run_not_active")),
            (json!("ServiceCallFailed"), json!(6), json!("handler_failed"), json!("unknown_update"))], "{history}");
    for event in &events {
        let payload = &event["payload"];
        assert_eq!((payload["status"].clone(), payload["exception_class"].clone(), payload["code"].clone()),
            (json!("failed"), json!("RuntimeException"), json!(0)), "{payload}");
        assert!(payload["message"].as_str().is_some_and(|message| !message.is_empty()), "{payload}");
        assert_eq!(payload["exception"]["type"], payload["exception_type"], "{payload}");
    }
    // The open target records the rejected update, the closed one the
    // rejected signal and update, as their routes would.
    assert_eq!(events_of(&target_history(&app, &open).await, "UpdateRejected").len(), 1);
    assert!(target_poll(&app, "query").await.is_null(), "no query ran");
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_update_fails_its_call_and_a_query_failure_reaches_the_caller() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    ledger(&app, "ledger-fail").await;
    let (caller_run, task) = caller(&app, "failure-caller").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("set", "ledger-fail", arguments(vec![Payload::Long(5)]))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let applied = target_task(&app, "workflow").await;
    finish_target(&app, &applied, json!([{"type": "fail_update", "update_id": applied["workflow_update_id"],
        "message": "The ledger is locked.", "exception_type": "ledger_locked", "exception_class": "App\\LedgerLocked"}])).await;
    let task = resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    let failed = &events[1]["payload"];
    assert_eq!((failed["sequence"].clone(), failed["outcome"].clone(), failed["exception_type"].clone(), failed["message"].clone(),
        failed["service_call"]["caller_observed_error_type"].clone()),
        (json!(1), json!("handler_failed"), json!("ledger_locked"), json!("The ledger is locked."), json!("ledger_locked")), "{failed}");

    // A query the worker fails fails the call with the worker's reason.
    let (status, body) = finish_task(&app, &task, json!([call_command("status", "ledger-fail", arguments(vec![]))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let query = target_task(&app, "query").await;
    let path = format!("/api/worker/query-tasks/{}/fail", query["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": query["query_task_attempt"],
        "failure": {"reason": "query_rejected", "message": "The ledger is sealed.", "type": "LedgerSealed"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallFailed"), json!("ServiceCallStarted"),
        json!("ServiceCallFailed")], "{history}");
    assert_eq!((events[3]["payload"]["sequence"].clone(), events[3]["payload"]["exception_type"].clone(),
        events[3]["payload"]["message"].clone()), (json!(2), json!("query_rejected"), json!("The ledger is sealed.")), "{history}");

    // A target that closes before applying the update fails it, and the call.
    let task = poll(&app, "caller-worker", "workflow").await;
    assert!(task.is_null(), "{task}");
    let closing = ledger(&app, "ledger-closing").await;
    let task = {
        // The caller's last resume was consumed above; take a fresh caller.
        let started = start(&app, "closing-caller").await;
        let task = poll(&app, "caller-worker", "workflow").await;
        assert_eq!(task["run_id"], started["run_id"], "{task}");
        (started, task)
    };
    let (status, body) = finish_task(&app, &task.1, json!([call_command("set", "ledger-closing", arguments(vec![Payload::Long(5)]))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = target(&app, &format!("/api/workflows/{}/terminate", closing["workflow_id"].as_str().unwrap()),
        json!({"reason": "ledger retired"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &task.0["run_id"]).await;
    let history = run_history(&app, &task.0["workflow_id"], &task.0["run_id"]).await;
    let closed = service_events(&history);
    assert_eq!(kinds(&closed), [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    assert_eq!(closed[1]["payload"]["exception_type"], "RuntimeException", "{history}");
    assert!(closed[1]["payload"]["message"].as_str().is_some_and(|message| message.contains("closed as terminated")), "{history}");
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

async fn execute(app: &Router, operation: &str, body: Value) -> (StatusCode, Value) {
    namespaces::scoped(app, BILLING, "POST", &format!("{OPERATIONS}/{operation}/execute"), body).await
}

#[tokio::test]
async fn the_client_path_runs_each_workflow_bound_handler() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    let target_run = ledger(&app, "ledger-client").await;

    // A start: the target run starts with the arguments.
    let (status, started) = execute(&app, "invoice", json!({"arguments": arguments(vec![Payload::String("order-1".into())])})).await;
    assert_eq!((status, started["status"].clone(), started["resolved_binding_kind"].clone(), started["handler"]["kind"].clone()),
        (StatusCode::OK, json!("started"), json!("workflow_run"), json!("workflow_run")), "{started}");
    assert!(started["linked_workflow_run_id"].is_string(), "{started}");
    let invoice = target_task(&app, "workflow").await;
    assert_eq!(invoice["run_id"], started["linked_workflow_run_id"], "{invoice}");

    // A signal completes once, and its idempotent replay signals nothing.
    let request = json!({"target_workflow_instance_id": "ledger-client", "idempotency_key": "signal-once",
        "arguments": arguments(vec![Payload::String("ok".into())])});
    let (status, signalled) = execute(&app, "approve", request.clone()).await;
    assert_eq!((status, signalled["status"].clone(), signalled["result_envelope"].clone(), signalled["linked_workflow_instance_id"].clone(),
        signalled["handler"]["kind"].clone()),
        (StatusCode::OK, json!("completed"), envelope(Payload::Null), json!("ledger-client"), json!("workflow_signal")), "{signalled}");
    let (status, replayed) = execute(&app, "approve", request).await;
    assert_eq!((status, replayed["idempotent_replay"].clone(), replayed["service_call_id"].clone()),
        (StatusCode::OK, json!(true), signalled["id"].clone()), "{replayed}");
    assert_eq!(events_of(&target_history(&app, &target_run).await, "SignalReceived").len(), 1);
    let signal_task = target_task(&app, "workflow").await;
    finish_target(&app, &signal_task, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;

    // A sync update waits for its outcome, which the response carries.
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move {
            execute(&app, "set", json!({"target_workflow_instance_id": "ledger-client", "arguments": arguments(vec![Payload::Long(5)]),
                "wait_timeout_seconds": 10})).await
        })
    };
    let applied = target_task(&app, "workflow").await;
    finish_target(&app, &applied, json!([{"type": "complete_update", "update_id": applied["workflow_update_id"],
        "result": envelope(Payload::Long(6))}])).await;
    let (status, updated) = waiting.await.unwrap();
    assert_eq!((status, updated["status"].clone(), updated["result_envelope"].clone(), updated["linked_workflow_update_id"].clone(),
        updated["handler"]["update_status"].clone()),
        (StatusCode::OK, json!("completed"), envelope(Payload::Long(6)), applied["workflow_update_id"].clone(), json!("accepted")), "{updated}");
    // An async update answers at acceptance; its outcome closes it later.
    let (status, pending) = execute(&app, "set", json!({"target_workflow_instance_id": "ledger-client", "mode_override": "async",
        "arguments": arguments(vec![Payload::Long(7)])})).await;
    assert_eq!((status, pending["status"].clone()), (StatusCode::OK, json!("started")), "{pending}");
    let applied = target_task(&app, "workflow").await;
    finish_target(&app, &applied, json!([{"type": "complete_update", "update_id": applied["workflow_update_id"],
        "result": envelope(Payload::Long(8))}])).await;
    let shown = show(&app, "set", pending["id"].as_str().unwrap()).await;
    assert_eq!((shown["status"].clone(), shown["result_envelope"].clone()), (json!("completed"), envelope(Payload::Long(8))), "{shown}");

    // A query runs in the request and answers with the result.
    let waiting = {
        let app = app.clone();
        tokio::spawn(async move { execute(&app, "status", json!({"target_workflow_instance_id": "ledger-client"})).await })
    };
    let query = target_task(&app, "query").await;
    let path = format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": query["query_task_attempt"],
        "result_envelope": envelope(Payload::String("balanced".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answered) = waiting.await.unwrap();
    assert_eq!((status, answered["status"].clone(), answered["result_envelope"].clone(), answered["handler"]["kind"].clone(),
        answered["retry_attempt_count"].clone()),
        (StatusCode::OK, json!("completed"), envelope(Payload::String("balanced".into())), json!("workflow_query"), json!(1)), "{answered}");

    // Typed failures: a missing instance, an unknown update.
    for (operation, request, reason) in [
        ("approve", json!({"target_workflow_instance_id": "ghost", "arguments": arguments(vec![Payload::String("ok".into())])}), "instance_not_found"),
        ("set", json!({"target_workflow_instance_id": "ghost", "arguments": arguments(vec![Payload::Long(1)])}), "instance_not_found"),
        ("status", json!({"target_workflow_instance_id": "ghost"}), "instance_not_found"),
        ("unknown-update", json!({"target_workflow_instance_id": "ledger-client", "arguments": arguments(vec![Payload::Long(1)])}), "unknown_update"),
        ("approve", json!({"arguments": arguments(vec![Payload::String("ok".into())])}), "handler_target_missing"),
    ] {
        let (status, failed) = execute(&app, operation, request).await;
        assert_eq!((status, failed["status"].clone(), failed["outcome"].clone(), failed["reason"].clone(), failed["error_type"].clone()),
            (StatusCode::CONFLICT, json!("failed"), json!("handler_failed"), json!(reason), json!(reason)), "{operation}: {failed}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_deferred_query_left_by_a_stopped_node_is_recovered_by_the_next() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    ledger(&app, "ledger-recovered").await;
    let (caller_run, task) = caller(&app, "recovered-caller").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("status", "ledger-recovered", arguments(vec![]))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The first node stops before any worker answers its query: its lease
    // lapses with the query task.
    let query = target_task(&app, "query").await;
    runtime.close().await;
    let stopped = rows(&database, "SELECT id,status FROM workflow_service_calls").await;
    assert_eq!(stopped[0].1, "accepted", "{stopped:?}");
    match &database {
        TestDatabase::Sqlite(_) => database.execute("UPDATE workflow_service_calls SET metadata=json_set(metadata,'$.service_call_dispatch.lease_expires_at','2000-01-01T00:00:00.000000Z')").await,
        TestDatabase::Postgres { .. } => database.execute("UPDATE workflow_service_calls SET metadata=jsonb_set(metadata::jsonb,'{service_call_dispatch,lease_expires_at}','\"2000-01-01T00:00:00.000000Z\"')::json").await,
        TestDatabase::MySql { .. } => database.execute("UPDATE workflow_service_calls SET metadata=JSON_SET(metadata,'$.service_call_dispatch.lease_expires_at','2000-01-01T00:00:00.000000Z')").await,
    }
    let next = database.open().await.unwrap();
    let app = router(next.clone());
    let retried = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = target_poll(&app, "query").await;
            if !task.is_null() && task["query_task_id"] != query["query_task_id"] {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the next node runs the query again");
    let path = format!("/api/worker/query-tasks/{}/complete", retried["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": retried["query_task_attempt"],
        "result_envelope": envelope(Payload::String("recovered".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    assert_eq!(events[1]["payload"]["response_payload"], envelope(Payload::String("recovered".into())), "{history}");
    next.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_update_with_a_validator_is_validated_after_the_callers_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    ledger(&app, "ledger-guarded").await;
    let (caller_run, task) = caller(&app, "guarded-caller").await;
    let (status, body) = finish_task(&app, &task, json!([
        call_command("guarded", "ledger-guarded", arguments(vec![Payload::Long(5)])),
        call_command("guarded", "ledger-guarded", arguments(vec![Payload::Long(-1)])),
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    // The second command reuses the first's idempotency key.
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallStarted")], "{history}");
    assert_eq!(events[0]["payload"]["status"], "accepted", "{history}");

    // The validator approves after the turn commits; the update applies.
    let validation = target_task(&app, "update-validation").await;
    assert_eq!(validation["update_name"], "guarded", "{validation}");
    let path = format!("/api/worker/update-validation-tasks/{}/approve", validation["update_validation_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker",
        "update_validation_attempt": validation["update_validation_attempt"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let applied = target_task(&app, "workflow").await;
    assert!(applied["workflow_update_id"].is_string(), "{applied}");
    finish_target(&app, &applied, json!([{"type": "complete_update", "update_id": applied["workflow_update_id"],
        "result": envelope(Payload::Long(6))}])).await;
    let task = resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallStarted"), json!("ServiceCallCompleted"),
        json!("ServiceCallCompleted")], "{history}");
    assert_eq!((events[2]["payload"]["response_payload"].clone(), events[2]["payload"]["service_call"]["linked_workflow_update_id"].clone()),
        (envelope(Payload::Long(6)), applied["workflow_update_id"].clone()), "{history}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_updates").await.len(), 1);

    // A validator's rejection fails the call with the validator's reason.
    let mut rejected = call_command("guarded", "ledger-guarded", arguments(vec![Payload::Long(-1)]));
    rejected["idempotency_key"] = json!("caller-key-rejected");
    let (status, body) = finish_task(&app, &task, json!([rejected])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let validation = target_task(&app, "update-validation").await;
    let path = format!("/api/worker/update-validation-tasks/{}/reject", validation["update_validation_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker",
        "update_validation_attempt": validation["update_validation_attempt"], "failure": {"message": "too small"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    let failed = events.last().unwrap();
    assert_eq!((failed["event_type"].clone(), failed["payload"]["sequence"].clone(), failed["payload"]["exception_type"].clone()),
        (json!("ServiceCallFailed"), json!(3), json!("update_validator_rejected")), "{history}");
    assert_eq!(cold_history(&database, &caller_run).await, events);
    runtime.close().await;
    database.remove().await;
}

/// Fails, on storage, any write that completes a service call.
async fn refuse_call_completion(database: &TestDatabase) {
    match database {
        TestDatabase::Sqlite(_) => database.execute("CREATE TRIGGER refuse_call_completion BEFORE UPDATE ON workflow_service_calls WHEN NEW.status='completed' BEGIN SELECT RAISE(ABORT,'service call completion fault'); END").await,
        TestDatabase::MySql { .. } => database.execute("CREATE TRIGGER refuse_call_completion BEFORE UPDATE ON workflow_service_calls FOR EACH ROW BEGIN IF NEW.status='completed' THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='service call completion fault'; END IF; END").await,
        TestDatabase::Postgres { .. } => {
            database.execute("CREATE FUNCTION refuse_call_completion() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.status='completed' THEN RAISE EXCEPTION 'service call completion fault'; END IF; RETURN NEW; END $$").await;
            database.execute("CREATE TRIGGER refuse_call_completion BEFORE UPDATE ON workflow_service_calls FOR EACH ROW EXECUTE FUNCTION refuse_call_completion()").await;
        }
    }
}

async fn allow_call_completion(database: &TestDatabase) {
    match database {
        TestDatabase::Postgres { .. } => database.execute("DROP TRIGGER refuse_call_completion ON workflow_service_calls").await,
        _ => database.execute("DROP TRIGGER refuse_call_completion").await,
    }
}

#[tokio::test]
async fn a_dispatch_that_fails_on_storage_is_recovered_on_schedule_without_a_restart() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app).await;
    ledger(&app, "ledger-fault").await;
    let (caller_run, task) = caller(&app, "fault-caller").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("status", "ledger-fault", arguments(vec![]))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The dispatch takes its lease and gets the answer, but recording it
    // fails on storage: the call stays open under the lease.
    let query = target_task(&app, "query").await;
    refuse_call_completion(&database).await;
    let path = format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": query["query_task_attempt"],
        "result_envelope": envelope(Payload::String("lost".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let leased = rows(&database, "SELECT id,status FROM workflow_service_calls").await;
    assert_eq!(leased.len(), 1);
    assert_eq!(leased[0].1, "accepted", "{leased:?}");
    assert!(poll(&app, "caller-worker", "workflow").await.is_null(), "the caller still waits");
    let call = leased[0].0.clone();
    let shown = show(&app, "status", &call).await;
    assert!(shown["metadata"]["service_call_dispatch"]["lease_expires_at"].is_string(), "{shown}");

    // Storage recovers and the lease lapses: the node's periodic recovery
    // runs the query again, with no restart.
    allow_call_completion(&database).await;
    match &database {
        TestDatabase::Sqlite(_) => database.execute("UPDATE workflow_service_calls SET metadata=json_set(metadata,'$.service_call_dispatch.lease_expires_at','2000-01-01T00:00:00.000000Z')").await,
        TestDatabase::Postgres { .. } => database.execute("UPDATE workflow_service_calls SET metadata=jsonb_set(metadata::jsonb,'{service_call_dispatch,lease_expires_at}','\"2000-01-01T00:00:00.000000Z\"')::json").await,
        TestDatabase::MySql { .. } => database.execute("UPDATE workflow_service_calls SET metadata=JSON_SET(metadata,'$.service_call_dispatch.lease_expires_at','2000-01-01T00:00:00.000000Z')").await,
    }
    let retried = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let task = target_poll(&app, "query").await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }).await.expect("the periodic recovery runs the query again");
    assert_ne!(retried["query_task_id"], query["query_task_id"]);
    let path = format!("/api/worker/query-tasks/{}/complete", retried["query_task_id"].as_str().unwrap());
    let (status, body) = target(&app, &path, json!({"lease_owner": "ledger-worker", "query_task_attempt": retried["query_task_attempt"],
        "result_envelope": envelope(Payload::String("recovered".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(kinds(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    assert_eq!(events[1]["payload"]["response_payload"], envelope(Payload::String("recovered".into())), "{history}");
    let shown = show(&app, "status", &call).await;
    assert_eq!((shown["status"].clone(), shown["retry_attempt_count"].clone(), shown["metadata"].get("service_call_dispatch").is_none()),
        (json!("completed"), json!(1), true), "{shown}");
    runtime.close().await;
    database.remove().await;
}
