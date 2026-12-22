//! Server #2056: the steps a workflow can take before the wait at which it
//! sees its cancellation. The worker sends them like any other, then delivers
//! the cancellation at that wait. The same steps also work during cleanup.
use super::*;

const PROTOCOL: &str = "1.20";

async fn worker(app: &Router) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
            "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation","typed_search_attributes","memo_upserts"],
            "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}}), PROTOCOL).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, run: &Value) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(&task["run_id"], run, "{task}");
    task
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/request-cancellation"),
        json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    requested.1["cancellation_request"]["request_id"].clone()
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

async fn completes(app: &Router, task: &Value, commands: Value) -> Value {
    let (status, body) = call(app, task, "complete", json!({"commands":commands})).await;
    assert_eq!(status, StatusCode::OK, "{commands}: {body}");
    body
}

async fn delivers(app: &Router, task: &Value, request_id: &Value, sequence: i64) {
    let (status, body) = call(app, task, "deliver-cancellation",
        json!({"request_id":request_id,"sequence":sequence,"call_kind":"timer"})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
}

fn clean() -> Value {
    json!({"type":"schedule_activity","activity_type":"clean","arguments":envelope(Payload::Array(vec![]))})
}

async fn finish_clean(app: &Router) {
    let activity = cooperative_poll(app, "activity").await;
    assert_eq!(activity["activity_type"], "clean", "{activity}");
    redrive::complete_activity(app, &activity).await;
}

async fn closes_cancelled(app: &Router, task: &Value) {
    let closed = completes(app, task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
}

fn payloads(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
}

#[tokio::test]
async fn a_step_before_the_first_wait_is_recorded_and_the_cancellation_delivered_after_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    // On a queue nobody polls, so its own tasks stay out of the way.
    let signalled = request(&app, "POST", "/api/workflows",
        json!({"workflow_id":"signalled","workflow_type":"echo","task_queue":"unpolled","input":[]})).await;
    assert_eq!(signalled.0, StatusCode::CREATED, "{}", signalled.1);
    let steps = [
        ("marker", "VersionMarkerRecorded", json!({"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1})),
        ("memo", "MemoUpserted", json!({"type":"upsert_memo","entries":envelope(Payload::Map(std::collections::BTreeMap::from([("k".into(), Payload::Long(1))])))})),
        ("attributes", "SearchAttributesUpserted", json!({"type":"upsert_search_attributes","attributes":{"K":"v"}})),
        ("signal", "ExternalSignalRequested", json!({"type":"signal_external_workflow","workflow_id":"signalled","signal_name":"go",
            "arguments":envelope(Payload::Array(vec![]))})),
        ("effect", "SideEffectRecorded", json!({"type":"record_side_effect","result":envelope(Payload::Long(1))})),
    ];
    for (name, event, step) in steps {
        for started in [false, true] {
            let workflow = format!("before-{name}-{started}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut next = 1;
            if started {
                completes(&app, &claim(&app, &run).await, json!([clean()])).await;
                finish_clean(&app).await;
                next = 2;
            }
            let request_id = cancel(&app, &workflow).await;
            completes(&app, &claim(&app, &run).await, json!([step])).await;
            // The next task still carries the request, for the wait.
            let task = claim(&app, &run).await;
            assert_eq!((&task["cancellation_request"]["request_id"], &task["cancellation_request"]["delivered_at"]),
                (&request_id, &Value::Null), "{workflow}: {task}");
            delivers(&app, &task, &request_id, next + 1).await;
            // Cleanup can take the same step again.
            let mut again = step.clone();
            if name == "marker" {
                again["change_id"] = json!("cleanup");
            }
            completes(&app, &task, json!([again, clean()])).await;
            finish_clean(&app).await;
            let task = claim(&app, &run).await;
            closes_cancelled(&app, &task).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            let sequences: Vec<_> = payloads(&history, event).iter().map(|payload| payload["sequence"].as_i64().unwrap()).collect();
            assert_eq!(sequences, [next, next + 2], "{workflow}: {history}");
            assert_eq!(payloads(&history, "ActivityScheduled").last().unwrap()["sequence"], next + 3, "{workflow}: {history}");
            assert!(payloads(&history, "CooperativeCancellationDelivered").len() == 1, "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

async fn opens(app: &Router, task: &Value, sequence: i64, parent: &str, shield: bool) -> String {
    let (status, body) = call(app, task, "cancellation-scopes/open",
        json!({"sequence":sequence,"parent_scope_id":parent,"shield_parent":shield})).await;
    assert_eq!((status, &body["opened"]), (StatusCode::OK, &json!(true)), "{body}");
    body["scope_id"].as_str().unwrap().to_owned()
}

// A scope that opens under a requested cancellation takes the request at
// once, through every unshielded parent, and the cancellation is delivered at
// the first wait inside it. The cleanup in the scope runs, then the run's own.
#[tokio::test]
async fn a_scope_opened_after_the_request_takes_it_and_delivers_inside() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "scope-after-request").await["run_id"].clone();
    let request_id = cancel(&app, "scope-after-request").await;
    let task = claim(&app, &run).await;
    let outer = opens(&app, &task, 1, "root", false).await;
    assert_eq!(opens(&app, &task, 1, "root", false).await, outer, "a retry returns the recorded scope");
    let inner = opens(&app, &task, 2, &outer, false).await;
    let shielded = opens(&app, &task, 3, &inner, true).await;
    let under_shield = opens(&app, &task, 4, &shielded, false).await;
    let history = run_history(&app, &json!("scope-after-request"), &run).await;
    let requests = payloads(&history, "CancellationScopeRequested");
    let scopes: Vec<_> = requests.iter().map(|payload| payload["scope_id"].as_str().unwrap()).collect();
    assert_eq!(scopes, [&outer, &inner], "{under_shield}: {history}");
    for payload in &requests {
        assert_eq!(payload["cancellation"]["root_context"]["root_request_id"], request_id, "{payload}");
    }
    // The outer scope's delivery covers the inner one.
    let boundary = json!({"scope_id":outer,"request_id":requests[0]["request_id"],"sequence":5,"call_kind":"timer"});
    let (status, prepared) = call(&app, &task, "cancellation-scopes/prepare", boundary.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &task, "cancellation-scopes/deliver", boundary).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    delivers(&app, &task, &request_id, 7).await;
    // Once the run's cancellation is delivered, cleanup opens no scope.
    let (status, refused) = call(&app, &task, "cancellation-scopes/open", json!({"sequence":8,"parent_scope_id":"root"})).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("cancellation_scope_run_not_active")), "{refused}");
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    closes_cancelled(&app, &task).await;
    runtime.close().await;
    database.remove().await;
}
