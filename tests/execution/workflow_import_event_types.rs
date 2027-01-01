//! Server #1908: an import writes every event type a native run can hold, so
//! a run that signalled another workflow, resolved a selection candidate or
//! requested a scope's cancellation moves between Servers and continues
//! there. Each portable test exports a live run, imports it into a fresh
//! Server and finishes it on that Server.
use super::*;
use super::workflow_import_fences::{CREATED_AT, bundle, fresh_id, refused};

const IMPORT: &str = "/api/workflows/import/history";
const PROTOCOL: &str = "1.24";

/// Registers a turn reader on `test` for `types`, with `capabilities`.
async fn reader(app: &Router, worker: &str, types: Value, capabilities: Value) {
    let descriptor = json!({"supported":true,"minimum_protocol_version":PROTOCOL});
    let (status, _, body) = admission::admission_http(app, "POST", "/api/worker/register", true, Some("test-token"),
        Some("1.20"), Some("default"), json!({"worker_id":worker,"task_queue":"test","runtime":"go",
            "supported_workflow_types":types,"supported_activity_types":[],"capabilities":capabilities,
            "workflow_command_contracts":{"echo":{"signals":["approve","finish"],"queries":[],"updates":[]}},
            "capability_manifest":{
                "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                "workflow_task_turns":descriptor,
                "command_outcome_turn_inputs":descriptor,
            }})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router, worker: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Claims `run`'s ready task, leaving any other claimed task leased.
async fn claim_run(app: &Router, worker: &str, run: &Value) -> Value {
    for _ in 0..4 {
        let task = claim(app, worker).await;
        assert!(!task.is_null(), "no task for {run}");
        if task["run_id"] == run["run_id"] {
            return task;
        }
    }
    panic!("no task for {run}");
}

/// A call on the task's own routes: `complete`, or a scope route, which
/// negotiates protocol 1.20.
async fn on_task(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let protocol = if route == "complete" { PROTOCOL } else { "1.20" };
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()),
        body, protocol).await
}

async fn finish(app: &Router, task: &Value, commands: Value) {
    let (status, body) = on_task(app, task, "complete", json!({"commands":commands})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn start_on(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

async fn exported(app: &Router, run: &Value) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/history/export?schema_version=3",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A fresh turn-recording Server.
async fn fresh() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    (database, runtime, app)
}

async fn import(app: &Router, bundle: &Value) {
    let (status, report) = request(app, "POST", IMPORT, json!({"bundle":bundle})).await;
    assert_eq!((status, report["status"].as_str()), (StatusCode::CREATED, Some("imported")), "{report}");
}

/// Imports `bundle` into a fresh Server and returns it.
async fn moved(bundle: &Value) -> (TestDatabase, Runtime, Router) {
    let (database, runtime, app) = fresh().await;
    import(&app, bundle).await;
    (database, runtime, app)
}

/// The bundle's events of the given types, as `(type, payload)`.
fn bundle_events(bundle: &Value, kinds: &[&str]) -> Vec<(String, Value)> {
    bundle["history_events"].as_array().unwrap().iter()
        .filter(|event| kinds.contains(&event["type"].as_str().unwrap()))
        .map(|event| (event["type"].as_str().unwrap().to_owned(), event["payload"].clone())).collect()
}

/// The claimed task's events of the given types, as `(type, payload)`.
fn task_events(task: &Value, kinds: &[&str]) -> Vec<(String, Value)> {
    task["history_events"].as_array().unwrap().iter()
        .filter(|event| kinds.contains(&event["event_type"].as_str().unwrap()))
        .map(|event| (event["event_type"].as_str().unwrap().to_owned(), event["payload"].clone())).collect()
}

async fn status_of(app: &Router, run: &Value) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{}/runs/{}",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["status"].clone()
}

fn complete() -> Value {
    json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])
}

async fn close(runtimes: [Runtime; 2], databases: [TestDatabase; 2]) {
    for runtime in runtimes {
        runtime.close().await;
    }
    for database in databases {
        database.remove().await;
    }
}

const EXTERNAL_SIGNAL: [&str; 3] = ["ExternalSignalRequested", "ExternalSignalDelivered", "ExternalSignalFailed"];

#[tokio::test]
async fn a_run_that_signalled_other_workflows_moves_and_continues() {
    let source_db = TestDatabase::new().await;
    let source_runtime = source_db.open().await.unwrap().with_workflow_turn_negotiation();
    let source = router(source_runtime.clone());
    reader(&source, "sender", json!(["echo"]), json!(["query_tasks"])).await;
    let receiver = start_on(&source, "receiver").await;
    let first = claim_run(&source, "sender", &receiver).await;
    finish(&source, &first, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;

    // One delivered signal, then one that fails: the receiver's message task
    // stays leased on the source.
    let sender = start_on(&source, "mover").await;
    for target in ["receiver", "missing"] {
        let task = claim_run(&source, "sender", &sender).await;
        finish(&source, &task, json!([{"type":"signal_external_workflow","workflow_id":target,
            "signal_name":"finish","arguments":envelope(Payload::Array(vec![Payload::Long(7)]))}])).await;
    }
    let bundle = exported(&source, &sender).await;
    let recorded = bundle_events(&bundle, &EXTERNAL_SIGNAL);
    let kinds: Vec<_> = recorded.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["ExternalSignalRequested", "ExternalSignalDelivered", "ExternalSignalRequested", "ExternalSignalFailed"]);
    let inputs = bundle["workflow_task_turn_inputs"].clone();
    assert_eq!(inputs.as_array().unwrap().len(), 1, "{inputs}");

    let (target_db, target_runtime, target) = moved(&bundle).await;
    reader(&target, "sender", json!(["echo"]), json!(["query_tasks"])).await;
    let resumed = claim(&target, "sender").await;
    assert_eq!(resumed["run_id"], sender["run_id"], "{resumed}");
    assert_eq!(task_events(&resumed, &EXTERNAL_SIGNAL), recorded);
    assert_eq!(resumed["workflow_task_turn"]["turn_sequence"], 3, "{resumed}");
    assert_eq!(resumed["workflow_task_turn_inputs"], inputs, "{resumed}");
    let failed = resumed["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "ExternalSignalFailed").unwrap();
    assert_eq!(resumed["workflow_task_pending_input"], json!({"history_sequence":failed["sequence"],"turn_sequence":3}));
    finish(&target, &resumed, complete()).await;
    assert_eq!(status_of(&target, &sender).await, "completed");
    close([target_runtime, source_runtime], [target_db, source_db]).await;
}

#[tokio::test]
async fn a_scope_cancellation_requested_before_the_move_is_delivered_after_it() {
    let source_db = TestDatabase::new().await;
    let source_runtime = source_db.open().await.unwrap().with_workflow_turn_negotiation();
    let source = router(source_runtime.clone());
    let capabilities = json!(["cooperative_cancellation"]);
    reader(&source, "scope-worker", json!(["echo"]), capabilities.clone()).await;
    let run = start_on(&source, "scoped-mover").await;
    let first = claim(&source, "scope-worker").await;
    let (status, opened) = on_task(&source, &first, "cancellation-scopes/open",
        json!({"sequence":1,"parent_scope_id":"root"})).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let scope = opened["scope_id"].as_str().unwrap().to_owned();
    finish(&source, &first, json!([
        {"type":"open_signal_wait","signal_name":"approve","cancellation_scope_id":scope},
        {"type":"request_scope_cancellation","scope_id":scope,"reason":"customer withdrew","cleanup_timeout_seconds":300},
    ])).await;
    let bundle = exported(&source, &run).await;
    let requested = bundle_events(&bundle, &["ScopeCancellationRequested"]);
    assert_eq!(requested.len(), 1, "{bundle}");
    let request_id = requested[0].1["request_id"].clone();
    // The resume task names the request, not a command, and only that one.
    let task = bundle["tasks"].as_array().unwrap().iter()
        .position(|task| task["payload"]["resume_source_kind"] == "cancellation_scope_request").unwrap();
    assert_eq!(bundle["tasks"][task]["payload"]["workflow_command_id"], request_id);
    let mut forged = bundle.clone();
    forged["tasks"][task]["payload"]["workflow_command_id"] = json!(fresh_id());
    workflow_import_fences::with_integrity(&mut forged);
    let (target_db, target_runtime, target) = fresh().await;
    let (status, report) = request(&target, "POST", IMPORT, json!({"bundle":forged})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
    refused(&report, "references.unresolved", "the cancellation scope request it resumes");

    // The scope is delivered on the new Server: the wait is cancelled there.
    import(&target, &bundle).await;
    reader(&target, "scope-worker", json!(["echo"]), capabilities).await;
    let resumed = claim(&target, "scope-worker").await;
    assert_eq!(resumed["run_id"], run["run_id"], "{resumed}");
    assert_eq!(task_events(&resumed, &["ScopeCancellationRequested"]), requested);
    let boundary = json!({"scope_id":scope,"request_id":request_id,"sequence":2,"call_kind":"signal"});
    let (status, prepared) = on_task(&target, &resumed, "cancellation-scopes/prepare", boundary.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = on_task(&target, &resumed, "cancellation-scopes/deliver", boundary).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["wait_cancellations"][0]["cancelled"], true, "{delivered}");
    finish(&target, &resumed, complete()).await;
    let history = run_history(&target, &run["workflow_id"], &run["run_id"]).await;
    let kinds: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect();
    let tail: Vec<_> = kinds.iter().skip_while(|kind| **kind != "ScopeCancellationRequested").copied().collect();
    assert!(tail.contains(&"SignalWaitCancelled") && tail.contains(&"CancellationScopeDelivered"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"WorkflowCompleted"), "{kinds:?}");
    close([target_runtime, source_runtime], [target_db, source_db]).await;
}

/// An embedded application's live run whose external signal request has no
/// outcome yet: native would never deliver it, so the import waits for the
/// outcome. A run still open after the outcome is refused too, until one is
/// shown to finish (Server #2037). A closed run imports with its events, and a
/// request's arguments must use a codec native replays.
#[tokio::test]
async fn an_embedded_run_imports_its_external_signals_once_each_has_an_outcome() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let with_events = |template: &str, instance: &str, outcome: bool, codec: &str| bundle(template, instance, &[], |document| {
        let events = document["history_events"].as_array_mut().unwrap();
        let mut sequence = events.len() as i64;
        let mut push = |kind: &str, payload: Value| {
            sequence += 1;
            events.push(json!({"id":fresh_id(),"sequence":sequence,"type":kind,"recorded_at":CREATED_AT,
                "workflow_task_id":null,"workflow_command_id":null,"payload":payload}));
        };
        push("ChildWorkflowAwaited", json!({"sequence":1}));
        let request = json!({"sequence":2,"target_workflow_instance_id":"receiver","target_workflow_run_id":null,
            "signal_name":"finish","arguments":envelope(Payload::Array(vec![])),"payload_codec":codec,"request_id":"key"});
        push("ExternalSignalRequested", request);
        if outcome {
            push("ExternalSignalFailed", json!({"sequence":2,"target_workflow_instance_id":"receiver",
                "target_workflow_run_id":null,"signal_name":"finish","request_id":"key","outcome":"target_not_found",
                "reason":"instance_not_found","message":"No workflow instance [receiver] exists in this namespace.",
                "target_command_id":null}));
        }
        document["workflow"]["last_history_sequence"] = json!(sequence);
    });
    for (instance, outcome, codec, rule, text) in [
        ("wi-external-pending", false, "avro", "history_events.external_signal_unresolved", "requests an external signal"),
        ("wi-external-json", true, "json", "payload_codec.unsupported", ".payload.payload_codec"),
        ("wi-external-resolved", true, "avro", "open_run.history_unproven", "\"ExternalSignalRequested\", \"ExternalSignalFailed\""),
    ] {
        let document = with_events("running", instance, outcome, codec);
        let (status, report) = workflow_import_fences::import(&app, "default", &document).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{report}");
        refused(&report, rule, text);
    }

    for (template, instance, outcome, kinds) in [
        ("terminated", "wi-external-closed-resolved", true, vec!["ChildWorkflowAwaited", "ExternalSignalRequested", "ExternalSignalFailed"]),
        ("terminated", "wi-external-closed", false, vec!["ChildWorkflowAwaited", "ExternalSignalRequested"]),
    ] {
        let document = with_events(template, instance, outcome, "avro");
        let (status, report) = workflow_import_fences::import(&app, "default", &document).await;
        assert_eq!(status, StatusCode::CREATED, "{report}");
        let history = run_history(&app, &json!(instance), &document["workflow"]["run_id"]).await;
        let found: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap())
            .filter(|kind| kind.starts_with("ExternalSignal") || *kind == "ChildWorkflowAwaited").collect();
        assert_eq!(found, kinds, "{history}");
    }
}

/// Server #2210: an import keeps an error's text as the source recorded it, so
/// its checksum holds and the run replays as it did there.
#[tokio::test]
async fn an_import_keeps_the_error_of_a_local_activity() {
    let (database, runtime, app) = fresh().await;
    let descriptor = json!({"supported":true,"minimum_protocol_version":PROTOCOL});
    let register = |app: Router| { let descriptor = descriptor.clone(); async move {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"local","task_queue":"test","runtime":"go",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["local_activities"],
            "workflow_command_contracts":{"echo":{"signals":["finish"],"queries":[],"updates":[]}},
            "capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                "workflow_task_turns":descriptor,"command_outcome_turn_inputs":descriptor}}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    } };
    register(app.clone()).await;
    for (index, text) in local_activity_errors::texts().into_iter().enumerate() {
        let id = format!("moved-{index}");
        let run = start_on(&app, &id).await;
        let task = claim_run(&app, "local", &run).await;
        finish(&app, &task, json!([local_activity_errors::local(&id, &text), {"type":"open_signal_wait","signal_name":"finish"}])).await;
        let (target_database, target_runtime, target) = moved(&exported(&app, &run).await).await;
        register(target.clone()).await;
        let history = run_history(&target, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(local_activity_errors::kept(&history), vec![(text.clone(), text); 2], "{index}");
        let (status, body) = request(&target, "POST", &format!("/api/workflows/{id}/signal/finish"), json!({"input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{index}: {body}");
        let task = claim_run(&target, "local", &run).await;
        finish(&target, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        target_runtime.close().await;
        target_database.remove().await;
    }
    runtime.close().await;
    database.remove().await;
}

// An open run takes along what its workflow knew when it last waited
// (docs/contracts/workflow-messages.md).
#[tokio::test]
async fn a_moved_run_keeps_what_its_workflow_knew() {
    let (database, runtime, source) = fresh().await;
    reader(&source, "knower", json!(["echo"]), json!([])).await;
    let run = start_on(&source, "knowing-mover").await;
    let task = claim(&source, "knower").await;
    let given = task["history_events"].as_array().unwrap().last().unwrap()["sequence"].as_i64().unwrap();
    finish(&source, &task, json!([{"type":"open_signal_wait","signal_name":"approve"}])).await;
    let bundle = exported(&source, &run).await;
    assert_eq!(bundle["workflow"]["seen_through"], given, "{}", bundle["workflow"]);
    let (target_database, target_runtime, target) = moved(&bundle).await;
    reader(&target, "next", json!(["echo"]), json!([])).await;
    let (status, body) = request(&target, "POST", "/api/workflows/knowing-mover/signal/approve", json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let applied = task_events(&claim(&target, "next").await, &["SignalApplied"]);
    assert_eq!(applied[0].1["seen_through"], given, "{applied:?}");
    for (database, runtime) in [(database, runtime), (target_database, target_runtime)] {
        runtime.close().await;
        database.remove().await;
    }
}
