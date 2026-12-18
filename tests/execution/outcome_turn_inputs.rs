//! Server #1906: with logical workflow turns, the outcome of a service call
//! made from workflow code and the outcome of `signal_external_workflow` are
//! recorded as the input of the turn they resume, in the same
//! `{history_sequence, turn_sequence}` shape as an activity, timer, child or
//! signal input. Only a worker that negotiates `command_outcome_turn_inputs`
//! authors or reads them. Any other reader keeps the 3.64.0 shape, with no
//! input, and infers the applying turn as before.
use super::*;
use super::authored_service_calls::{BILLING, OPERATIONS, billing_catalog, call_command, service_events, start_invoice};

const CAPABILITY: &str = "command_outcome_turn_inputs";

fn descriptor() -> Value {
    json!({"supported":true,"minimum_protocol_version":"1.24"})
}

/// Registers a turn reader, with the outcome input capability when `outcomes`.
async fn reader(app: &Router, namespace: &str, worker: &str, queue: &str, types: Value, outcomes: bool) {
    let mut body = json!({"worker_id":worker,"task_queue":queue,"runtime":"go","supported_workflow_types":types,
        "supported_activity_types":[],"capabilities":["query_tasks"],
        "capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":descriptor()
        }});
    if outcomes {
        body["capability_manifest"][CAPABILITY] = descriptor();
    }
    let (status, _, body) = admission::admission_http(app, "POST", "/api/worker/register", true, Some("test-token"),
        Some("1.20"), Some(namespace), body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["server_capabilities"]["workflow_task_turns"]["supported"], true, "{body}");
    assert_eq!(body["server_capabilities"][CAPABILITY]["supported"] == true, outcomes, "{body}");
}

async fn claim(app: &Router, namespace: &str, worker: &str, queue: &str) -> Value {
    let (status, _, body) = admission::admission_http(app, "POST", "/api/worker/workflow-tasks/poll", true,
        Some("test-token"), Some("1.24"), Some(namespace),
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Claims `run`'s ready task, leaving any other claimed task leased.
async fn claim_run(app: &Router, worker: &str, queue: &str, run: &Value) -> Value {
    for _ in 0..4 {
        let task = claim(app, "default", worker, queue).await;
        assert!(!task.is_null(), "no task for {run}");
        if task["run_id"] == run["run_id"] {
            return task;
        }
    }
    panic!("no task for {run}");
}

async fn finish(app: &Router, namespace: &str, task: &Value, commands: Value) -> Value {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let (status, _, body) = admission::admission_http(app, "POST", &path, true, Some("test-token"), Some("1.24"),
        Some(namespace), completion(task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn start_on(app: &Router, workflow: &str, queue: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

fn export_route(run: &Value) -> String {
    format!("/api/workflows/{}/runs/{}/history/export?schema_version=3",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap())
}

async fn exported(app: &Router, run: &Value) -> Value {
    let (status, body) = request(app, "GET", &export_route(run), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The sequence of the run's only `kind` event.
async fn sequence_of(app: &Router, run: &Value, kind: &str) -> i64 {
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let found: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect();
    assert_eq!(found.len(), 1, "{kind}: {history}");
    found[0]["sequence"].as_i64().unwrap()
}

fn complete() -> Value {
    json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])
}

#[derive(Clone, Copy)]
enum Close {
    Complete,
    Fail,
    Cancel,
}

impl Close {
    fn event(self) -> &'static str {
        match self {
            Self::Complete => "ServiceCallCompleted",
            Self::Fail => "ServiceCallFailed",
            Self::Cancel => "ServiceCallCancelled",
        }
    }
}

/// Closes the caller's only service call: its target run completes or
/// fails, or an operator cancels the call.
async fn close_call(app: &Router, caller: &Value, close: Close) {
    let commands = match close {
        Close::Complete => json!([{"type":"complete_workflow","result":envelope(Payload::String("paid".into()))}]),
        Close::Fail => json!([{"type":"fail_workflow","message":"The invoice approval was denied.",
            "exception_type":"invoice_declined","exception_class":"App\\InvoiceDeclined"}]),
        Close::Cancel => {
            let history = run_history(app, &caller["workflow_id"], &caller["run_id"]).await;
            let call = service_events(&history)[0]["payload"]["service_call_id"].as_str().unwrap().to_owned();
            let (status, cancelled) = namespaces::scoped(app, BILLING, "POST",
                &format!("{OPERATIONS}/invoice/service-calls/{call}/cancel"), json!({"reason":"customer withdrew"})).await;
            assert_eq!((status, cancelled["status"].clone()), (StatusCode::OK, json!("cancelled")), "{cancelled}");
            return;
        }
    };
    let target = claim(app, BILLING, "invoice-reader", "invoices").await;
    assert!(!target.is_null(), "the call's target run");
    finish(app, BILLING, &target, commands).await;
}

/// A caller on `queue` whose first turn makes one service call that waits
/// for `wait_for`, read by `worker`: its run and first task.
async fn call_from(app: &Router, workflow: &str, worker: &str, queue: &str, wait_for: &str) -> Value {
    let caller = start_on(app, workflow, queue).await;
    let first = claim(app, "default", worker, queue).await;
    assert_eq!(first["run_id"], caller["run_id"], "{first}");
    assert!(first["workflow_task_pending_input"].is_null(), "{first}");
    let mut options = json!({"idempotency_key": format!("key-{workflow}")});
    if wait_for == "accepted" {
        options["mode_override"] = json!("async");
        options["wait_for"] = json!("accepted");
    }
    finish(app, "default", &first, json!([call_command("invoice", options)])).await;
    caller
}

async fn billing(app: &Router) {
    billing_catalog(app, &[("invoice", start_invoice())]).await;
    reader(app, BILLING, "invoice-reader", "invoices", json!(["invoice"]), true).await;
}

#[tokio::test]
async fn a_service_call_outcome_is_the_input_of_the_turn_it_resumes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    billing(&app).await;
    reader(&app, "default", "caller", "test", json!(["echo"]), true).await;
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["worker_protocol"]["server_capabilities"][CAPABILITY], descriptor(), "{info}");

    for close in [Close::Complete, Close::Fail, Close::Cancel] {
        let caller = call_from(&app, &format!("caller-{}", close.event()), "caller", "test", "completed").await;
        assert!(claim(&app, "default", "caller", "test").await.is_null(), "the caller waits for the call");
        close_call(&app, &caller, close).await;

        let resumed = claim(&app, "default", "caller", "test").await;
        assert_eq!(resumed["run_id"], caller["run_id"], "{resumed}");
        assert_eq!(resumed["workflow_task_turn"]["turn_sequence"], 2, "{resumed}");
        let expected = json!({"history_sequence":sequence_of(&app, &caller, close.event()).await,"turn_sequence":2});
        assert_eq!(resumed["workflow_task_pending_input"], expected, "{resumed}");
        assert_eq!(resumed["workflow_task_turn_inputs"], json!([]), "{resumed}");
        assert_eq!(finish(&app, "default", &resumed, complete()).await["recorded"], true);
        // An exact retry records nothing more.
        assert_eq!(finish(&app, "default", &resumed, complete()).await["recorded"], false);
        let bundle = exported(&app, &caller).await;
        assert_eq!(bundle["workflow_task_turn_inputs"], json!([expected]), "{}", close.event());
    }

    // A call that resumes its caller at admission: the outcome is recorded
    // with the command, and the next turn applies it.
    let caller = call_from(&app, "caller-accepted", "caller", "test", "accepted").await;
    let resumed = claim(&app, "default", "caller", "test").await;
    assert_eq!(resumed["run_id"], caller["run_id"], "{resumed}");
    let expected = json!({"history_sequence":sequence_of(&app, &caller, "ServiceCallStarted").await,"turn_sequence":2});
    assert_eq!(resumed["workflow_task_pending_input"], expected, "{resumed}");
    finish(&app, "default", &resumed, complete()).await;
    assert_eq!(exported(&app, &caller).await["workflow_task_turn_inputs"], json!([expected]));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_external_signal_outcome_is_the_input_of_the_senders_next_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    reader(&app, "default", "sender", "test", json!(["echo"]), true).await;
    let receiver = start_on(&app, "receiver", "test").await;
    let first = claim(&app, "default", "sender", "test").await;
    assert_eq!(first["run_id"], receiver["run_id"], "{first}");
    finish(&app, "default", &first, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;

    for (target, outcome) in [("receiver", "ExternalSignalDelivered"), ("missing", "ExternalSignalFailed")] {
        let sender = start_on(&app, &format!("sender-to-{target}"), "test").await;
        // The receiver's message task can be ready too; it stays leased.
        let first = claim_run(&app, "sender", "test", &sender).await;
        finish(&app, "default", &first, json!([{"type":"signal_external_workflow","workflow_id":target,
            "signal_name":"finish","arguments":envelope(Payload::Array(vec![Payload::Long(7)]))}])).await;
        let resumed = claim_run(&app, "sender", "test", &sender).await;
        assert_eq!(resumed["workflow_task_turn"]["turn_sequence"], 2, "{resumed}");
        let expected = json!({"history_sequence":sequence_of(&app, &sender, outcome).await,"turn_sequence":2});
        assert_eq!(resumed["workflow_task_pending_input"], expected, "{resumed}");
        finish(&app, "default", &resumed, complete()).await;
        assert_eq!(exported(&app, &sender).await["workflow_task_turn_inputs"], json!([expected]), "{outcome}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_reader_without_the_capability_keeps_the_inferred_shape() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    billing(&app).await;
    reader(&app, "default", "older-reader", "legacy", json!(["echo"]), false).await;
    reader(&app, "default", "caller", "test", json!(["echo"]), true).await;

    // A 3.64.0 reader authors no outcome input: no pending input and none
    // recorded, for a service call and for an external signal.
    let caller = call_from(&app, "legacy-caller", "older-reader", "legacy", "completed").await;
    close_call(&app, &caller, Close::Complete).await;
    let resumed = claim(&app, "default", "older-reader", "legacy").await;
    assert_eq!(resumed["run_id"], caller["run_id"], "{resumed}");
    assert!(resumed["workflow_task_pending_input"].is_null(), "{resumed}");
    finish(&app, "default", &resumed, complete()).await;
    assert_eq!(exported(&app, &caller).await["workflow_task_turn_inputs"], json!([]));
    let sender = start_on(&app, "legacy-sender", "legacy").await;
    let first = claim(&app, "default", "older-reader", "legacy").await;
    finish(&app, "default", &first, json!([{"type":"signal_external_workflow","workflow_id":"missing",
        "signal_name":"finish","arguments":envelope(Payload::Array(vec![]))}])).await;
    let resumed = claim(&app, "default", "older-reader", "legacy").await;
    assert_eq!(resumed["run_id"], sender["run_id"], "{resumed}");
    assert!(resumed["workflow_task_pending_input"].is_null(), "{resumed}");
    finish(&app, "default", &resumed, complete()).await;
    assert_eq!(exported(&app, &sender).await["workflow_task_turn_inputs"], json!([]));

    // Once a capable reader records an outcome input, only capable readers
    // replay that run: its later turns and its queries.
    reader(&app, "default", "older-reader", "test", json!(["echo"]), false).await;
    let caller = call_from(&app, "recorded-caller", "caller", "test", "completed").await;
    close_call(&app, &caller, Close::Complete).await;
    let resumed = claim(&app, "default", "caller", "test").await;
    let expected = json!({"history_sequence":sequence_of(&app, &caller, "ServiceCallCompleted").await,"turn_sequence":2});
    assert_eq!(resumed["workflow_task_pending_input"], expected, "{resumed}");
    finish(&app, "default", &resumed, json!([{"type":"start_timer","delay_seconds":0}])).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while !run_history(&app, &caller["workflow_id"], &caller["run_id"]).await.as_array().unwrap().iter()
        .any(|event| event["event_type"] == "TimerFired")
    {
        assert!(tokio::time::Instant::now() < deadline, "the timer never fired");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(claim(&app, "default", "older-reader", "test").await.is_null());
    let after_timer = claim(&app, "default", "caller", "test").await;
    assert_eq!(after_timer["run_id"], caller["run_id"], "{after_timer}");
    assert_eq!(after_timer["workflow_task_turn_inputs"][0], expected, "{after_timer}");
    finish(&app, "default", &after_timer, complete()).await;

    let query_app = app.clone();
    let workflow = caller["workflow_id"].as_str().unwrap().to_owned();
    let waiting_query = tokio::spawn(async move {
        request(&query_app, "POST", &format!("/api/workflows/{workflow}/query/state"), json!({"input":[1]})).await
    });
    let poll_query = async |worker: &str| {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/query-tasks/poll",
            json!({"worker_id":worker,"task_queue":"test","timeout_seconds":1}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    assert!(poll_query("older-reader").await.is_null());
    let query = poll_query("caller").await;
    assert_eq!(query["run_id"], caller["run_id"], "{query}");
    assert_eq!(query["workflow_task_turn_inputs"][0], expected, "{query}");
    let (status, answered) = request_protocol(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(7))}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let (status, answer) = waiting_query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_portable_import_keeps_a_recorded_outcome_input_on_its_applying_turn() {
    let source_db = TestDatabase::new().await;
    let target_db = TestDatabase::new().await;
    let source_runtime = source_db.open().await.unwrap().with_workflow_turn_negotiation();
    let source = router(source_runtime.clone());
    billing(&source).await;
    reader(&source, "default", "caller", "test", json!(["echo"]), true).await;
    // A service call that resumes its caller at admission. An external
    // signal's outcome input moves in `workflow_import_event_types`.
    let caller = call_from(&source, "portable-caller", "caller", "test", "accepted").await;
    let resumed = claim(&source, "default", "caller", "test").await;
    let expected = json!({"history_sequence":sequence_of(&source, &caller, "ServiceCallStarted").await,"turn_sequence":2});
    assert_eq!(resumed["workflow_task_pending_input"], expected, "{resumed}");
    finish(&source, "default", &resumed, complete()).await;
    let bundle = exported(&source, &caller).await;
    assert_eq!(bundle["workflow_task_turn_inputs"], json!([expected]));

    let target_runtime = target_db.open().await.unwrap().with_workflow_turn_negotiation();
    let target = router(target_runtime.clone());
    let import_path = "/api/workflows/import/history";
    // The outcome was recorded by turn 1, so turn 1 cannot apply it.
    let mut moved = bundle.clone();
    moved["workflow_task_turn_inputs"][0]["turn_sequence"] = json!(1);
    moved["integrity"]["checksum"] = json!(super::history_export::checksum(&moved));
    let (status, rejected) = request(&target, "POST", import_path, json!({"bundle":moved})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    workflow_import_fences::refused(&rejected, "turns.invalid_input_reference", "Each committed input");
    let (status, imported) = request(&target, "POST", import_path, json!({"bundle":bundle})).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_eq!(exported(&target, &caller).await["workflow_task_turn_inputs"], json!([expected]));
    drop(target);
    drop(source);
    target_runtime.close().await;
    source_runtime.close().await;
    target_db.remove().await;
    source_db.remove().await;
}
