use super::*;

// Server #1746, slice 3: service calls whose handler is an activity
// (`activity_execution`), from workflow code (`start_service_operation`) and
// from the client execute route. The activity is scheduled in the target
// namespace (`billing`) as a standalone activity, on its own host run, and any
// activity worker there runs it. Its terminal outcome closes the call: a
// result completes it, and a failure after the retries, or a timeout, fails
// it with a typed error. The caller receives the engine's history,
// `ServiceCallStarted` and then the terminal event at the same sequence.

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/cards/operations";
const QUEUE: &str = "payments";

fn charge() -> Value {
    json!({"handler_binding_kind": "activity_execution", "handler_target_reference": "App\\Activities\\Charge",
        "handler_binding": {"activity_type": "charge", "task_queue": QUEUE, "start_to_close_timeout_seconds": 60}})
}

async fn billing_catalog(app: &Router, operations: &[(&str, Value)]) {
    namespaces::create(app, BILLING).await;
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "cards"})),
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
    let (status, body) = namespaces::scoped(app, BILLING, "POST", "/api/worker/register", json!({"worker_id": "card-worker",
        "task_queue": QUEUE, "runtime": "php", "supported_workflow_types": [], "supported_activity_types": ["charge"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn request_payload() -> Value {
    envelope(Payload::String("order-7".into()))
}

fn call_command(operation: &str, options: Value) -> Value {
    let mut command = json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay",
        "service_name": "cards", "operation_name": operation, "request_payload": request_payload(),
        "idempotency_key": format!("caller-key-{operation}"), "mode_override": "sync", "wait_for": "completed",
        "metadata": {"caller_sdk_language": "sdk-php"}});
    for (key, value) in options.as_object().cloned().unwrap_or_default() {
        command[key] = value;
    }
    command
}

async fn caller(app: &Router, workflow: &str) -> (Value, Value) {
    register(app, "caller-worker", json!(["echo"]), json!([])).await;
    let started = start(app, workflow).await;
    let task = poll(app, "caller-worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    (started, task)
}

async fn activity_poll(app: &Router) -> Value {
    let (status, body) = namespaces::scoped(app, BILLING, "POST", "/api/worker/activity-tasks/poll",
        json!({"worker_id": "card-worker", "task_queue": QUEUE, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Polls the billing activity worker until it is offered a task.
async fn activity_task(app: &Router) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = activity_poll(app).await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("an activity task is offered")
}

async fn answer_activity(app: &Router, task: &Value, verb: &str, body: Value) -> Value {
    let mut body = body;
    body["lease_owner"] = task["lease_owner"].clone();
    body["activity_attempt_id"] = task["activity_attempt_id"].clone();
    let path = format!("/api/worker/activity-tasks/{}/{verb}", task["task_id"].as_str().unwrap());
    let (status, answer) = namespaces::scoped(app, BILLING, "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer
}

/// Polls the caller's worker until its run is offered a workflow task.
async fn caller_resumed(app: &Router, run: &Value) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let task = poll(app, "caller-worker", "workflow").await;
            if !task.is_null() {
                assert_eq!(&task["run_id"], run, "{task}");
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }).await.expect("the caller resumes")
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall") || kind.starts_with("ServiceOperation")))
        .cloned()
        .collect()
}

fn event_types(events: &[Value]) -> Vec<Value> {
    events.iter().map(|event| event["event_type"].clone()).collect()
}

async fn rows(database: &TestDatabase, sql: &str) -> Vec<(String, String)> {
    text_rows(database, sql, sql, sql).await
}

const HOST_RUNS: &str = "SELECT id,status FROM workflow_runs WHERE namespace='billing' ORDER BY id";
const ACTIVITIES: &str = "SELECT a.id,a.status FROM activity_executions a JOIN workflow_runs r ON r.id=a.workflow_run_id WHERE r.namespace='billing' ORDER BY a.id";

#[tokio::test]
async fn an_authored_activity_call_runs_in_the_target_namespace_and_resumes_the_caller_with_its_result() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", charge())]).await;
    let (caller_run, task) = caller(&app, "activity-caller").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge", json!({}))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");

    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted")], "{history}");
    let payload = &events[0]["payload"];
    let call_id = payload["service_call_id"].as_str().unwrap().to_owned();
    // The engine's control plane leaves an issued activity's call accepted,
    // with the activity execution as its target reference.
    assert_eq!((payload["sequence"].clone(), payload["status"].clone(), payload["outcome"].clone(),
        payload["resolved_binding_kind"].clone(), payload["operation_mode"].clone(), payload["wait_for"].clone()),
        (json!(1), json!("accepted"), json!("accepted"), json!("activity_execution"), json!("sync"), json!("completed")), "{payload}");
    let execution = payload["resolved_target_reference"].clone();
    let host_run = payload["linked_workflow_run_id"].clone();
    let host = payload["linked_workflow_instance_id"].clone();
    assert!(execution.is_string() && host_run.is_string(), "{payload}");
    assert_eq!(host, json!(format!("service-call:{call_id}")), "the standalone activity id names the call");
    let handler = &payload["service_call"]["handler"];
    assert_eq!((handler["kind"].clone(), handler["activity_execution_id"].clone(), handler["activity_type"].clone(),
        handler["activity_class"].clone(), handler["task_queue"].clone(), handler["workflow_run_id"].clone()),
        (json!("activity_execution"), execution.clone(), json!("charge"), json!("App\\Activities\\Charge"), json!(QUEUE),
            host_run.clone()), "{payload}");
    assert!(poll(&app, "caller-worker", "workflow").await.is_null(), "a caller waiting for completion has no task yet");

    // Any activity worker in `billing` runs it, with the request as its
    // arguments.
    let activity = activity_task(&app).await;
    assert_eq!((activity["activity_execution_id"].clone(), activity["activity_type"].clone(), activity["arguments"].clone()),
        (execution.clone(), json!("charge"), request_payload()), "{activity}");
    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("/api/activities/{}", host.as_str().unwrap()), Value::Null).await;
    assert_eq!((status, shown["workflow_run_id"].clone()), (StatusCode::OK, host_run.clone()), "{shown}");
    let result = envelope(Payload::String("charged".into()));
    answer_activity(&app, &activity, "complete", json!({"result": result})).await;

    let resumed = caller_resumed(&app, &caller_run["run_id"]).await;
    assert_eq!(resumed["run_id"], caller_run["run_id"]);
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    let completed = &events[1]["payload"];
    assert_eq!((completed["sequence"].clone(), completed["service_call_id"].clone(), completed["status"].clone(),
        completed["outcome"].clone(), completed["response_payload"].clone(), completed["service_call"]["result_envelope"].clone(),
        completed["resolved_target_reference"].clone()),
        (json!(1), json!(call_id), json!("completed"), json!("completed"), result.clone(), result.clone(), execution.clone()),
        "{completed}");
    assert!(completed.get("exception_type").is_none(), "{completed}");

    let (status, call) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/charge/service-calls/{call_id}"), Value::Null).await;
    assert_eq!((status, call["status"].clone(), call["outcome"].clone(), call["result_envelope"].clone(), call["retry_attempt_count"].clone(),
        call["metadata"]["activity_execution_id"].clone()),
        (StatusCode::OK, json!("completed"), json!("completed"), result.clone(), json!(1), execution.clone()), "{call}");

    let (status, finished) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, finished["run_status"].clone()), (StatusCode::OK, json!("completed")), "{finished}");

    // Cold replay: a fresh node reads the same history; one call ran one
    // activity on one host run.
    let fresh = database.open().await.unwrap();
    let cold = run_history(&router(fresh.clone()), &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(service_events(&cold), events);
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(call_id, "completed".to_owned())]);
    assert_eq!(rows(&database, HOST_RUNS).await, [(host_run.as_str().unwrap().to_owned(), "completed".to_owned())]);
    assert_eq!(rows(&database, ACTIVITIES).await, [(execution.as_str().unwrap().to_owned(), "completed".to_owned())]);
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_activity_that_fails_after_its_retries_fails_the_call_with_a_typed_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut retried = charge();
    retried["handler_binding"]["retry_policy"] = json!({"max_attempts": 2, "backoff_seconds": [0]});
    billing_catalog(&app, &[("charge", retried)]).await;
    let (caller_run, task) = caller(&app, "activity-failure").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let failure = json!({"failure": {"class": "App\\CardDeclined", "type": "card_declined", "message": "The card was declined."}});
    let first = activity_task(&app).await;
    assert_eq!(first["retry_policy"]["max_attempts"], 2, "{first}");
    answer_activity(&app, &first, "fail", failure.clone()).await;
    // A retryable failure retries the activity; the call stays open.
    assert!(poll(&app, "caller-worker", "workflow").await.is_null(), "the caller waits through a retry");
    let second = activity_task(&app).await;
    assert_eq!((second["activity_execution_id"].clone(), second["attempt_number"].clone()),
        (first["activity_execution_id"].clone(), json!(2)), "{second}");
    answer_activity(&app, &second, "fail", failure).await;

    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    let failed = &events[1]["payload"];
    assert_eq!((failed["sequence"].clone(), failed["status"].clone(), failed["outcome"].clone(), failed["exception_type"].clone(),
        failed["exception_class"].clone(), failed["message"].clone()),
        (json!(1), json!("failed"), json!("handler_failed"), json!("card_declined"), json!("RuntimeException"),
            json!("The card was declined.")), "{failed}");
    let surface = &failed["service_call"];
    assert_eq!((surface["service_error_type"].clone(), surface["caller_observed_error_type"].clone(),
        surface["typed_error_message"].clone()),
        (json!("card_declined"), json!("card_declined"), json!("The card was declined.")), "{surface}");
    assert!(failed["response_payload"].is_null(), "{failed}");
    assert_eq!(rows(&database, ACTIVITIES).await, [(first["activity_execution_id"].as_str().unwrap().to_owned(), "failed".to_owned())]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_activity_timeout_fails_the_call_with_a_typed_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    // No worker polls this queue, so the activity is never started.
    let timed = json!({"handler_binding_kind": "activity_execution", "handler_binding": {"activity_type": "charge",
        "task_queue": "nobody", "schedule_to_start_timeout_seconds": 1}});
    billing_catalog(&app, &[("timed", timed)]).await;
    let (caller_run, task) = caller(&app, "activity-timeout").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("timed", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    let failed = &events[1]["payload"];
    assert_eq!((failed["outcome"].clone(), failed["exception_type"].clone(), failed["service_call"]["status"].clone()),
        (json!("handler_failed"), json!("Workflow\\V2\\Exceptions\\ActivityTimeoutException"), json!("failed")), "{failed}");
    assert!(failed["message"].as_str().is_some_and(|message| !message.is_empty()), "{failed}");
    assert_eq!(rows(&database, HOST_RUNS).await.iter().map(|(_, status)| status.clone()).collect::<Vec<_>>(), ["failed"]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_retried_caller_completion_schedules_one_activity() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", charge())]).await;
    let (caller_run, task) = caller(&app, "activity-retry").await;
    let command = call_command("charge", json!({}));
    let (status, first) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, first["recorded"].clone()), (StatusCode::OK, json!(true)), "{first}");
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone(), again["reason"].clone()),
        (StatusCode::OK, json!(false), json!("already_completed")), "{again}");

    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(service_events(&history).len(), 1, "{history}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await.len(), 1);
    assert_eq!(rows(&database, HOST_RUNS).await.len(), 1);
    assert_eq!(rows(&database, ACTIVITIES).await.len(), 1);
    let activity = activity_task(&app).await;
    assert!(activity_poll(&app).await.is_null(), "one activity task");
    answer_activity(&app, &activity, "complete", json!({"result": envelope(Payload::Long(1))})).await;
    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(event_types(&service_events(&history)), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_accepted_wait_resumes_at_admission_and_the_activity_still_runs() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", charge())]).await;
    let (caller_run, task) = caller(&app, "activity-accepted").await;
    let (status, body) = finish_task(&app, &task,
        json!([call_command("charge", json!({"mode_override": "async", "wait_for": "accepted"}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "the caller resumes at admission: {resumed}");
    let activity = activity_task(&app).await;
    answer_activity(&app, &activity, "complete", json!({"result": envelope(Payload::Null)})).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(event_types(&service_events(&history)), [json!("ServiceCallStarted")], "{history}");
    assert_eq!(rows(&database, "SELECT status,outcome FROM workflow_service_calls").await,
        [("completed".to_owned(), "completed".to_owned())]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn terminating_the_host_run_fails_the_call_for_its_caller() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", charge())]).await;
    let (caller_run, task) = caller(&app, "activity-terminated").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge", json!({}))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let host = service_events(&history)[0]["payload"]["linked_workflow_instance_id"].as_str().unwrap().to_owned();
    let (status, terminated) = namespaces::scoped(&app, BILLING, "POST", &format!("/api/workflows/{host}/terminate"),
        json!({"reason": "operator stop"})).await;
    assert_eq!(status, StatusCode::OK, "{terminated}");

    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallFailed")], "{history}");
    assert_eq!((events[1]["payload"]["outcome"].clone(), events[1]["payload"]["service_call"]["status"].clone()),
        (json!("handler_failed"), json!("failed")), "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_client_activity_call_is_scheduled_and_closes_with_its_activity() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut missing = charge();
    missing["handler_binding"] = json!({"task_queue": QUEUE});
    missing["handler_target_reference"] = Value::Null;
    let mut invalid = charge();
    invalid["handler_binding"]["start_to_close_timeout_seconds"] = json!(0);
    billing_catalog(&app, &[("charge", charge()), ("missing", missing), ("invalid", invalid)]).await;
    let arguments = envelope(Payload::Array(vec![Payload::String("order-9".into())]));
    let (status, call) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/charge/execute"),
        json!({"arguments": arguments, "mode_override": "async", "idempotency_key": "client-1"})).await;
    assert_eq!(status, StatusCode::OK, "{call}");
    assert_eq!((call["status"].clone(), call["outcome"].clone(), call["resolved_binding_kind"].clone(), call["accepted"].clone()),
        (json!("accepted"), json!("accepted"), json!("activity_execution"), json!(true)), "{call}");
    let execution = call["resolved_target_reference"].clone();
    assert_eq!((call["handler"]["activity_execution_id"].clone(), call["handler"]["workflow_run_id"].clone(),
        call["handler"]["task_queue"].clone()), (execution.clone(), call["linked_workflow_run_id"].clone(), json!(QUEUE)), "{call}");
    let id = call["id"].as_str().unwrap().to_owned();

    // A repeated key replays the call without scheduling another activity.
    let (status, replay) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/charge/execute"),
        json!({"arguments": arguments, "mode_override": "async", "idempotency_key": "client-1"})).await;
    assert_eq!((status, replay["idempotent_replay"].clone(), replay["service_call_id"].clone()), (StatusCode::OK, json!(true), json!(id)));
    assert_eq!(rows(&database, ACTIVITIES).await.len(), 1);

    let activity = activity_task(&app).await;
    assert_eq!((activity["activity_execution_id"].clone(), activity["arguments"].clone()), (execution.clone(), arguments), "{activity}");
    let result = envelope(Payload::String("charged".into()));
    answer_activity(&app, &activity, "complete", json!({"result": result})).await;
    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/charge/service-calls/{id}"), Value::Null).await;
    assert_eq!((status, shown["status"].clone(), shown["outcome"].clone(), shown["result_envelope"].clone()),
        (StatusCode::OK, json!("completed"), json!("completed"), result), "{shown}");

    // A binding with nothing to run, or that the activity start refuses,
    // fails the call as a handler failure.
    let (status, missing) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/missing/execute"), json!({})).await;
    assert_eq!((status, missing["reason"].clone()), (StatusCode::CONFLICT, json!("handler_target_missing")), "{missing}");
    let (status, invalid) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invalid/execute"), json!({})).await;
    assert_eq!((status, invalid["reason"].clone()), (StatusCode::CONFLICT, json!("activity_binding_invalid")), "{invalid}");
    assert!(invalid["message"].as_str().is_some_and(|message| message.contains("start to close timeout")), "{invalid}");
    assert_eq!(rows(&database, ACTIVITIES).await.len(), 1, "a refused binding schedules nothing");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn bindings_native_does_not_run_fail_the_authored_call_with_a_typed_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[
        ("notify", json!({"handler_binding_kind": "invocable_http", "handler_target_reference": "https://carrier.example/notify"})),
        ("owned", json!({"handler_binding_kind": "activity_execution", "handler_binding": {"activity_type": "charge",
            "owning_workflow_instance_id": "wf-own-1"}})),
        ("issued", json!({"handler_binding_kind": "activity_execution", "handler_binding": {"activity_type": "charge",
            "activity_execution_id": "act-fixed-1"}})),
    ]).await;
    let (caller_run, task) = caller(&app, "activity-unsupported").await;
    // Each call is admitted at its boundary and fails with a typed reason,
    // so workflow code catches it instead of the completion being refused.
    let commands: Vec<Value> = ["notify", "owned", "issued"].iter().map(|operation| call_command(operation, json!({}))).collect();
    let (status, body) = finish_task(&app, &task, json!(commands)).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let resumed = poll(&app, "caller-worker", "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "a typed failure resumes the caller: {resumed}");
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| (event["event_type"].clone(), event["payload"]["sequence"].clone(),
        event["payload"]["outcome"].clone(), event["payload"]["exception_type"].clone(),
        event["payload"]["resolved_binding_kind"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallFailed"), json!(1), json!("handler_failed"), json!("invocable_carrier_unavailable"),
            json!("invocable_carrier_request")),
            (json!("ServiceCallFailed"), json!(2), json!("handler_failed"), json!("issued_activity_unavailable"), json!("activity_execution")),
            (json!("ServiceCallFailed"), json!(3), json!("handler_failed"), json!("issued_activity_unavailable"), json!("activity_execution"))],
        "{history}");
    for event in &events {
        let message = event["payload"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("Native "), "{event}");
        assert_eq!(event["payload"]["service_call"]["outcome_reason"], event["payload"]["exception_type"], "{event}");
    }
    let calls = rows(&database, "SELECT id,status FROM workflow_service_calls").await;
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls.iter().all(|(_, status)| status == "failed"), "{calls:?}");
    assert!(rows(&database, HOST_RUNS).await.is_empty(), "nothing is scheduled");
    runtime.close().await;
    database.remove().await;
}
