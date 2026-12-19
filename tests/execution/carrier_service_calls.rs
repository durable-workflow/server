use super::*;
use durable_workflow_server::runtime::InvocableCarriers;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// Server #1746, slice 4: service calls whose handler is an invocable carrier
// (`invocable_http`). A binding that names a carrier the operator configured
// for the target namespace is sent after the caller's turn commits, as an
// `external-task-input` envelope, to a local HTTP server standing in for the
// carrier. The carrier's `external-task-result` envelope closes the call, and
// the caller receives `ServiceCallStarted` and then the terminal event at the
// same sequence, as for every other handler kind. A binding with no
// configured carrier keeps its typed refusal.

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/cards/operations";
const TOKEN: &str = "carrier-test-token-7f3a";

/// What the stand-in carrier answers to one connection.
#[derive(Clone)]
enum Reply {
    /// A `succeeded` result envelope for the request's task.
    Succeed,
    /// A `failed` result envelope with this failure type.
    Fail(&'static str),
    /// A bare status with no body.
    Status(u16),
    /// A `302 Found` to a same-origin path.
    Found,
    /// A `succeeded` envelope padded past 1 KiB.
    Huge,
    /// Nothing until the notify fires, then a `failed` envelope.
    Hold(Arc<tokio::sync::Notify>),
}

/// One request the carrier received: the head, lowercased, and the body.
#[derive(Clone, Debug)]
struct Seen {
    head: String,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|line| line.strip_prefix(&format!("{name}: ")).map(str::to_owned))
    }
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// A local HTTP/1.1 server on 127.0.0.1 that answers the i-th connection
/// with `replies[i]` (the last reply repeats) and records every request.
async fn carrier(replies: Vec<Reply>) -> (String, Log) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/run", listener.local_addr().unwrap());
    let log: Log = Arc::default();
    let seen = log.clone();
    tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let reply = replies[index.min(replies.len() - 1)].clone();
            index += 1;
            let seen = seen.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket).await else { return };
                seen.lock().unwrap().push(request.clone());
                let task = &request.body["task"];
                let result = |status: &str, extra: Value| {
                    let mut envelope = json!({"schema": "durable-workflow.v2.external-task-result", "version": 1,
                        "outcome": {"status": status, "recorded": true},
                        "task": {"id": task["id"], "kind": "activity_task", "attempt": task["attempt"], "idempotency_key": task["idempotency_key"]}});
                    for (key, value) in extra.as_object().cloned().unwrap_or_default() {
                        envelope[key] = value;
                    }
                    envelope.to_string()
                };
                let charged = || json!({"result": {"payload": envelope(Payload::String("charged".into()))}});
                let declined = || json!({"failure": {"type": "card_declined", "kind": "application", "message": "The card was declined."}});
                let (status, headers, body) = match reply {
                    Reply::Succeed => ("200 OK", String::new(), result("succeeded", charged())),
                    Reply::Fail(kind) => ("200 OK", String::new(), result("failed",
                        json!({"failure": {"type": kind, "kind": "application", "message": "The card was declined."}}))),
                    Reply::Status(code) => (if code == 503 { "503 Service Unavailable" } else { "500 Internal Server Error" }, String::new(), String::new()),
                    Reply::Found => ("302 Found", "Location: /elsewhere\r\n".to_owned(), String::new()),
                    Reply::Huge => ("200 OK", String::new(), result("succeeded",
                        json!({"result": {"payload": envelope(Payload::String("x".repeat(4096)))}}))),
                    Reply::Hold(release) => {
                        release.notified().await;
                        ("200 OK", String::new(), result("failed", declined()))
                    }
                };
                let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len());
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (url, log)
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let length: usize = head.lines().find_map(|line| line.strip_prefix("content-length: ")).and_then(|value| value.trim().parse().ok())
                .unwrap_or(0);
            while buffer.len() < end + 4 + length {
                let read = socket.read(&mut chunk).await.ok()?;
                if read == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body = serde_json::from_slice(&buffer[end + 4..end + 4 + length]).unwrap_or(Value::Null);
            return Some(Seen { head, body });
        }
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// The operator's carrier file, with `billing-http` at `url` for `billing`,
/// and `fields` merged into the carrier.
fn carriers(url: &str, fields: Value) -> InvocableCarriers {
    let mut carrier = json!({"type": "invocable_http", "url": url, "namespaces": [BILLING], "allow_private_targets": true,
        "auth_ref": "carrier-token", "timeout_seconds": 10});
    for (key, value) in fields.as_object().cloned().unwrap_or_default() {
        carrier[key] = value;
    }
    let document = json!({"schema": "durable-workflow.invocable-carriers.config", "version": 1,
        "auth_refs": {"carrier-token": {"type": "env", "env": "DW_TEST_CARRIER_TOKEN"}}, "carriers": {"billing-http": carrier}});
    InvocableCarriers::from_document(&document, &|name| (name == "DW_TEST_CARRIER_TOKEN").then(|| TOKEN.to_owned())).unwrap()
}

fn operation() -> Value {
    json!({"handler_binding_kind": "invocable_http", "handler_target_reference": "billing.charge",
        "handler_binding": {"carrier": "billing-http", "handler": "billing.charge", "task_queue": "payments"}})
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
}

fn request_payload() -> Value {
    envelope(Payload::String("order-7".into()))
}

fn call_command(operation: &str) -> Value {
    json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay", "service_name": "cards",
        "operation_name": operation, "request_payload": request_payload(), "idempotency_key": format!("caller-key-{operation}"),
        "mode_override": "sync", "wait_for": "completed", "metadata": {"caller_sdk_language": "sdk-php"}})
}

async fn caller(app: &Router, workflow: &str) -> (Value, Value) {
    register(app, "caller-worker", json!(["echo"]), json!([])).await;
    let started = start(app, workflow).await;
    let task = poll(app, "caller-worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    (started, task)
}

/// Polls the caller's worker until its run is offered a workflow task.
async fn caller_resumed(app: &Router, run: &Value) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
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

async fn requests(log: &Log, count: usize) -> Vec<Seen> {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let seen = log.lock().unwrap().clone();
            if seen.len() >= count {
                break seen;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the carrier receives its requests")
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall")))
        .cloned()
        .collect()
}

fn event_types(events: &[Value]) -> Vec<Value> {
    events.iter().map(|event| event["event_type"].clone()).collect()
}

async fn rows(database: &TestDatabase, sql: &str) -> Vec<(String, String)> {
    text_rows(database, sql, sql, sql).await
}

/// Runs the authored call `operation` against `fields` and `replies`, and
/// returns the caller's service events once it resumes, with the carrier's
/// requests.
async fn authored(fields: Value, replies: Vec<Reply>, workflow: &str) -> (Vec<Value>, Vec<Seen>, TestDatabase, Runtime) {
    let (url, log) = carrier(replies).await;
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_invocable_carriers(carriers(&url, fields));
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", operation())]).await;
    let (caller_run, task) = caller(&app, workflow).await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge")])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let seen = log.lock().unwrap().clone();
    (service_events(&history), seen, database, runtime)
}

fn failed_reason(events: &[Value]) -> (Vec<Value>, Value) {
    (event_types(events), events.last().map(|event| event["payload"]["exception_type"].clone()).unwrap_or_default())
}

#[tokio::test]
async fn a_configured_carrier_runs_an_authored_call_once_and_its_result_resumes_the_caller() {
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({})));
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", operation())]).await;
    let (caller_run, task) = caller(&app, "carrier-caller").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge")])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");

    let resumed = caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    let started = &events[0]["payload"];
    let call_id = started["service_call_id"].as_str().unwrap().to_owned();
    let request_id = started["resolved_target_reference"].clone();
    assert_eq!((started["status"].clone(), started["resolved_binding_kind"].clone()),
        (json!("accepted"), json!("invocable_carrier_request")), "{started}");
    let charged = envelope(Payload::String("charged".into()));
    let completed = &events[1]["payload"];
    assert_eq!((completed["sequence"].clone(), completed["status"].clone(), completed["outcome"].clone(),
        completed["response_payload"].clone(), completed["resolved_target_reference"].clone()),
        (json!(1), json!("completed"), json!("completed"), charged.clone(), request_id.clone()), "{completed}");

    // One request: the external-task-input envelope, authenticated, with the
    // carrier request id as its task id and idempotency key.
    let seen = requests(&log, 1).await;
    assert_eq!(seen.len(), 1, "{seen:?}");
    let sent = &seen[0];
    assert!(sent.head.starts_with("post /run http/1.1"), "{}", sent.head);
    assert_eq!(sent.header("authorization"), Some(format!("bearer {TOKEN}")));
    assert_eq!(sent.header("content-type").as_deref(), Some("application/vnd.durable-workflow.external-task-input+json"));
    assert_eq!(sent.header("idempotency-key"), request_id.as_str().map(str::to_ascii_lowercase));
    assert_eq!(sent.header("x-durable-workflow-service-call-id"), Some(call_id.to_ascii_lowercase()));
    assert_eq!(sent.header("x-durable-workflow-delivery-attempt").as_deref(), Some("1"));
    let body = &sent.body;
    assert_eq!((body["schema"].clone(), body["task"]["id"].clone(), body["task"]["idempotency_key"].clone(),
        body["task"]["kind"].clone(), body["task"]["handler"].clone(), body["task"]["task_queue"].clone(),
        body["payloads"]["arguments"].clone(), body["workflow"]["id"].clone(), body["service_call"]["id"].clone()),
        (json!("durable-workflow.v2.external-task-input"), request_id.clone(), request_id.clone(), json!("activity_task"),
            json!("billing.charge"), json!("payments"), request_payload(), caller_run["workflow_id"].clone(), json!(call_id)), "{body}");

    // The call records the delivery, without the URL or the credential.
    let (status, call) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/charge/service-calls/{call_id}"), Value::Null).await;
    assert_eq!((status, call["status"].clone(), call["result_envelope"].clone(), call["metadata"]["carrier"].clone(),
        call["metadata"]["carrier_delivery"]["deliveries"].clone(), call["metadata"]["carrier_delivery"]["http_status"].clone()),
        (StatusCode::OK, json!("completed"), charged, json!("billing-http"), json!(1), json!(200)), "{call}");
    assert!(call["metadata"].get("service_call_dispatch").is_none(), "{call}");
    let recorded = call.to_string();
    assert!(!recorded.contains(TOKEN) && !recorded.contains(&url), "{recorded}");

    let (status, finished) = finish_task(&app, &resumed, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, finished["run_status"].clone()), (StatusCode::OK, json!("completed")), "{finished}");

    // Cold replay: a fresh node reads the same history and sends nothing.
    let fresh = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({})));
    let cold = run_history(&router(fresh.clone()), &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(service_events(&cold), events);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(log.lock().unwrap().len(), 1, "replay does not re-send the request");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(call_id, "completed".to_owned())]);

    // The process-wide scrape counts the delivery by carrier.
    let (status, text) = metrics(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("dw_invocable_carrier_deliveries_total{carrier=\"billing-http\",result=\"succeeded\"} 1"), "{text}");
    assert!(!text.contains(&url) && !text.contains(TOKEN));
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

async fn metrics(app: &Router) -> (StatusCode, String) {
    let response = app.clone().oneshot(Request::builder().method("GET").uri("/metrics")
        .header("authorization", "Bearer test-token").header("x-namespace", "default")
        .body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn a_failed_result_envelope_fails_the_call_with_the_carriers_typed_failure() {
    let (events, seen, database, runtime) = authored(json!({}), vec![Reply::Fail("card_declined")], "carrier-declined").await;
    assert_eq!(failed_reason(&events), (vec![json!("ServiceCallStarted"), json!("ServiceCallFailed")], json!("card_declined")));
    let failed = &events[1]["payload"];
    assert_eq!((failed["outcome"].clone(), failed["message"].clone(), failed["service_call"]["service_error_type"].clone()),
        (json!("handler_failed"), json!("The card was declined."), json!("card_declined")), "{failed}");
    assert_eq!(seen.len(), 1, "a failed envelope is final: {seen:?}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_carrier_that_does_not_answer_in_time_fails_the_call_as_timed_out() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (events, seen, database, runtime) =
        authored(json!({"timeout_seconds": 1}), vec![Reply::Hold(release.clone())], "carrier-timeout").await;
    assert_eq!(failed_reason(&events), (vec![json!("ServiceCallStarted"), json!("ServiceCallFailed")], json!("invocable_carrier_timeout")));
    assert_eq!(seen.len(), 1, "{seen:?}");
    release.notify_waiters();
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_oversize_response_fails_the_call_without_reading_it_whole() {
    let (events, _, database, runtime) = authored(json!({"max_response_bytes": 1024}), vec![Reply::Huge], "carrier-oversize").await;
    assert_eq!(failed_reason(&events),
        (vec![json!("ServiceCallStarted"), json!("ServiceCallFailed")], json!("invocable_carrier_response_too_large")));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_redirect_is_refused_and_not_followed() {
    let (events, seen, database, runtime) = authored(json!({}), vec![Reply::Found, Reply::Succeed], "carrier-redirect").await;
    assert_eq!(failed_reason(&events),
        (vec![json!("ServiceCallStarted"), json!("ServiceCallFailed")], json!("invocable_carrier_redirect_refused")));
    assert_eq!(seen.len(), 1, "the redirect's target is never requested: {seen:?}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn retryable_answers_are_retried_within_the_deadline_with_one_idempotency_key() {
    let retry = json!({"retry_policy": {"max_attempts": 3, "backoff_seconds": [0, 0]}});
    let (events, seen, database, runtime) =
        authored(retry, vec![Reply::Status(503), Reply::Status(503), Reply::Succeed], "carrier-retry").await;
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{events:?}");
    assert_eq!(seen.len(), 3, "{seen:?}");
    let keys: Vec<_> = seen.iter().map(|seen| seen.header("idempotency-key")).collect();
    assert!(keys[0].is_some() && keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    assert_eq!(seen.iter().map(|seen| seen.header("x-durable-workflow-delivery-attempt").unwrap()).collect::<Vec<_>>(), ["1", "2", "3"]);
    assert_eq!(seen.iter().map(|seen| seen.body["task"]["attempt"].clone()).collect::<Vec<_>>(), [json!(1), json!(2), json!(3)]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_retried_caller_completion_sends_one_request() {
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({})));
    let app = router(runtime.clone());
    billing_catalog(&app, &[("charge", operation())]).await;
    let (caller_run, task) = caller(&app, "carrier-worker-retry").await;
    let command = call_command("charge");
    let (status, first) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!((status, first["recorded"].clone()), (StatusCode::OK, json!(true)), "{first}");
    // The worker restarts and completes the same task again.
    let (status, again) = finish_task(&app, &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone()), (StatusCode::OK, json!(false)), "{again}");
    caller_resumed(&app, &caller_run["run_id"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(log.lock().unwrap().len(), 1);
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    assert_eq!(event_types(&service_events(&history)), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_server_that_stops_mid_delivery_is_resumed_by_another_with_the_same_idempotency_key() {
    let release = Arc::new(tokio::sync::Notify::new());
    let (stalled, stalled_log) = carrier(vec![Reply::Hold(release.clone())]).await;
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap().with_invocable_carriers(carriers(&stalled, json!({})));
    let app = router(first.clone());
    billing_catalog(&app, &[("charge", operation())]).await;
    let (caller_run, task) = caller(&app, "carrier-restart").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = requests(&stalled_log, 1).await;
    // The first Server stops while its request is open.
    first.close().await;

    // Its dispatch lease lapses; the call is still accepted.
    let (id, metadata) = rows(&database, &metadata_sql(&database)).await.remove(0);
    let mut metadata: Value = serde_json::from_str(&metadata).unwrap();
    assert_eq!(metadata["service_call_dispatch"]["attempts"], 1, "{metadata}");
    metadata["service_call_dispatch"]["lease_expires_at"] = json!("2020-01-02T03:04:05.000000Z");
    let text = metadata.to_string().replace('\'', "''");
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_service_calls SET metadata='{text}' WHERE id='{id}'"))).await;

    // A restarted Server recovers the dispatch and sends it again, with the
    // same carrier request id, to the same carrier name.
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let second = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({})));
    let app = router(second.clone());
    let resent = requests(&log, 1).await;
    assert_eq!(resent[0].header("idempotency-key"), held[0].header("idempotency-key"));
    assert_eq!(resent[0].body["task"]["id"], held[0].body["task"]["id"]);
    caller_resumed(&app, &caller_run["run_id"]).await;

    // The first request's late answer changes nothing.
    release.notify_waiters();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(event_types(&events), [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{history}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(id, "completed".to_owned())]);
    assert_eq!(log.lock().unwrap().len(), 1);
    second.close().await;
    database.remove().await;
}

fn metadata_sql(database: &TestDatabase) -> String {
    match database {
        TestDatabase::Sqlite(_) => "SELECT id,metadata FROM workflow_service_calls",
        TestDatabase::Postgres { .. } => "SELECT id,metadata::text FROM workflow_service_calls",
        TestDatabase::MySql { .. } => "SELECT id,CAST(metadata AS CHAR) FROM workflow_service_calls",
    }.to_owned()
}

#[tokio::test]
async fn a_binding_without_a_configured_carrier_keeps_its_typed_refusal() {
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let database = TestDatabase::new().await;
    // `billing-http` serves only `elsewhere`, and `other` is not configured.
    let runtime = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({"namespaces": ["elsewhere"]})));
    let app = router(runtime.clone());
    let mut other = operation();
    other["handler_binding"]["carrier"] = json!("other");
    billing_catalog(&app, &[("charge", operation()), ("other", other)]).await;
    let (caller_run, task) = caller(&app, "carrier-unconfigured").await;
    let (status, body) = finish_task(&app, &task, json!([call_command("charge"), call_command("other")])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    caller_resumed(&app, &caller_run["run_id"]).await;
    let history = run_history(&app, &caller_run["workflow_id"], &caller_run["run_id"]).await;
    let events = service_events(&history);
    assert_eq!(events.iter().map(|event| (event["event_type"].clone(), event["payload"]["exception_type"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallFailed"), json!("invocable_carrier_unavailable")),
            (json!("ServiceCallFailed"), json!("invocable_carrier_unavailable"))], "{history}");
    assert!(events[0]["payload"]["message"].as_str().unwrap().contains("DW_INVOCABLE_CARRIERS_PATH"), "{history}");
    assert!(log.lock().unwrap().is_empty(), "nothing is sent");

    // The client path leaves an unconfigured call accepted, as before.
    let (status, call) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/other/execute"), json!({})).await;
    assert_eq!((status, call["status"].clone(), call["handler"]["kind"].clone()),
        (StatusCode::OK, json!("accepted"), json!("invocable_carrier_request")), "{call}");
    assert!(log.lock().unwrap().is_empty(), "nothing is sent");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_execute_route_runs_a_configured_carrier_inline_or_off_the_request() {
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_invocable_carriers(carriers(&url, json!({})));
    let app = router(runtime.clone());
    let mut asynchronous = operation();
    asynchronous["operation_mode"] = json!("async");
    // A fixed id in the binding is not reused: the id is the idempotency key.
    let mut fixed = operation();
    fixed["handler_binding"]["carrier_request_id"] = json!("FIXED-REQUEST");
    billing_catalog(&app, &[("charge", fixed), ("charge-async", asynchronous)]).await;
    let arguments = json!({"arguments": request_payload()});

    // A sync call waits for the carrier's result.
    let (status, call) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/charge/execute"), arguments.clone()).await;
    assert_eq!((status, call["status"].clone(), call["result_envelope"].clone(), call["resolved_binding_kind"].clone()),
        (StatusCode::OK, json!("completed"), envelope(Payload::String("charged".into())), json!("invocable_carrier_request")), "{call}");
    let seen = requests(&log, 1).await;
    assert_eq!(seen[0].body["payloads"]["arguments"], request_payload());
    assert_eq!(seen[0].body["task"]["id"], call["resolved_target_reference"]);
    assert_ne!(call["resolved_target_reference"], "FIXED-REQUEST", "{call}");

    // An async call answers at admission, and the request is sent after.
    let (status, call) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/charge-async/execute"), arguments).await;
    assert_eq!((status, call["status"].clone(), call["handler"]["carrier"].clone()),
        (StatusCode::OK, json!("accepted"), json!("billing-http")), "{call}");
    requests(&log, 2).await;
    let id = call["id"].as_str().unwrap();
    let shown = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let (_, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/charge-async/service-calls/{id}"), Value::Null).await;
            if shown["status"] == "completed" {
                break shown;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.expect("the async call completes");
    assert_eq!(shown["metadata"]["carrier_delivery"]["deliveries"], 1, "{shown}");
    runtime.close().await;
    database.remove().await;
}
