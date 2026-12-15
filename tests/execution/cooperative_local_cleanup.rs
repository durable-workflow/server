use super::*;

// Server #1821: cooperative cancellation cleanup may record a local activity,
// as it may schedule an activity or start a timer. PHP workflows clean up
// with `cancellationShield(fn () => localActivity(...))`, and before this
// Native refused that completion with 422
// `cancellation_cleanup_command_not_available`.

const PROTOCOL: &str = "1.20";
const EMPTY: &str = "wwHioz3/VYAiNwwA";
const DONE: &str = "wwHioz3/VYAiNwoIZG9uZQ==";

async fn register(app: &Router, worker: &str) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation", "local_activities"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router, worker: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": worker, "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn task_call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    task_call(app, task, "complete", json!({"commands": commands})).await
}

/// A shielded cleanup call the worker ran inside its claim.
fn cleanup(activity_type: &str) -> Value {
    json!({"type": "record_local_activity", "activity_type": activity_type,
        "arguments": {"codec": "avro", "blob": EMPTY}, "result": {"codec": "avro", "blob": DONE}, "outcome": "completed",
        "attempts": [{"attempt_id": format!("{activity_type}-1"), "attempt_number": 1, "outcome": "completed", "duration_ms": 5}]})
}

fn timer(delay: i64) -> Value {
    json!({"type": "start_timer", "delay_seconds": delay})
}

fn done() -> Value {
    json!({"type": "complete_workflow", "result": envelope(Payload::String("cleaned".into()))})
}

async fn request_cancellation(app: &Router, run: &Value, cleanup_timeout_seconds: i64) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{}/runs/{}/request-cancellation",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()),
        json!({"reason": "customer withdrew", "cleanup_timeout_seconds": cleanup_timeout_seconds})).await;
    assert!(status.is_success(), "{status} {body}");
    body["cancellation_request"].clone()
}

fn types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

fn local_events(history: &Value) -> Vec<&Value> {
    history.as_array().unwrap().iter().filter(|event| event["payload"]["local_activity"] == true).collect()
}

/// Run cancellation, then a local-activity cleanup, then completion: the run
/// closes cancelled, the cleanup is recorded after the delivery boundary, and
/// a fresh runtime reads the same history.
#[tokio::test]
async fn run_cancellation_cleanup_records_a_local_activity_and_closes_cancelled() {
    let database = TestDatabase::new().await;
    let original = database.open().await.unwrap();
    let app = router(original.clone());
    register(&app, "local-cleanup").await;
    let run = start(&app, "local-cleanup-root").await;
    let first = claim(&app, "local-cleanup").await;
    let (status, body) = complete(&app, &first, json!([timer(3600)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let pending = request_cancellation(&app, &run, 300).await;
    let resumed = claim(&app, "local-cleanup").await;
    assert_eq!(resumed["cancellation_request"]["request_id"], pending["request_id"], "{resumed}");
    let (status, delivered) = task_call(&app, &resumed, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");

    // Nothing else is widened: a wait is still refused in cleanup, alongside
    // the local activity, and the refusal writes nothing.
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let (status, body) = complete(&app, &resumed,
        json!([cleanup("cleanup.release"), {"type": "open_signal_wait", "signal_name": "resume"}])).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::UNPROCESSABLE_ENTITY, Some("cancellation_cleanup_command_not_available")), "{body}");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);

    let (status, body) = complete(&app, &resumed, json!([cleanup("cleanup.release"), done()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run_status"], "cancelled", "{body}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(types(&history), ["StartAccepted", "WorkflowStarted", "TimerScheduled", "CooperativeCancellationRequested",
        "TimerCancelled", "CooperativeCancellationDelivered", "ActivityScheduled", "ActivityStarted", "ActivityCompleted",
        "WorkflowCancelled"], "{history}");
    // The cleanup takes the next authored sequence after the delivery.
    let local = local_events(&history);
    assert_eq!(local.len(), 3, "{history}");
    for event in &local {
        assert_eq!(event["payload"]["sequence"], 2, "{event}");
        assert_eq!(event["payload"]["workflow_task_id"], resumed["task_id"], "{event}");
    }
    assert_eq!(local[0]["payload"]["activity_type"], "cleanup.release", "{history}");
    let cancelled = history.as_array().unwrap().last().unwrap();
    assert_eq!(cancelled["payload"]["cancellation_cleanup"]["request_id"], pending["request_id"]);
    assert_eq!(cancelled["payload"]["cancellation_cleanup"]["outcome"], "completed");
    let (status, described) = request(&app, "GET", "/api/workflows/local-cleanup-root", Value::Null).await;
    assert_eq!((status, &described["status"]), (StatusCode::OK, &json!("cancelled")), "{described}");
    original.close().await;

    let fresh = database.open().await.unwrap();
    assert_eq!(run_history(&router(fresh.clone()), &run["workflow_id"], &run["run_id"]).await, history);
    fresh.close().await;
    database.remove().await;
}

/// The cleanup deadline fences a local activity as it fences every other
/// cleanup command: the claim's lease ends at the deadline, and a report
/// that arrives after it is not recorded, whether or not the deadline has
/// already closed the run.
#[tokio::test]
async fn a_local_activity_after_the_cleanup_deadline_is_not_recorded() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "late-cleanup").await;
    let run = start(&app, "local-cleanup-late").await;
    let first = claim(&app, "late-cleanup").await;
    let (status, body) = complete(&app, &first, json!([timer(3600)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = request_cancellation(&app, &run, 1).await;
    let resumed = claim(&app, "late-cleanup").await;
    let (status, delivered) = task_call(&app, &resumed, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let deadline = chrono::DateTime::parse_from_rfc3339(pending["cleanup_deadline_at"].as_str().unwrap()).unwrap();
    let lease = chrono::DateTime::parse_from_rfc3339(resumed["lease_expires_at"].as_str().unwrap()).unwrap();
    assert!(lease <= deadline, "the cleanup claim's lease is capped at the deadline: {resumed}");
    while chrono::Utc::now() <= deadline {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (status, body) = complete(&app, &resumed, json!([cleanup("cleanup.late"), done()])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(matches!(body["reason"].as_str(), Some("lease_expired" | "cancellation_deadline_expired" | "run_closed")), "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(local_events(&history).is_empty(), "{history}");
    assert!(!types(&history).contains(&"WorkflowCompleted".to_owned()), "{history}");
    runtime.close().await;
    database.remove().await;
}

/// A run cancellation reaches an open scope. The scope's shielded cleanup
/// records a local activity at the root, then the root delivery and its own
/// local-activity cleanup close the run, in authored order.
#[tokio::test]
async fn scope_cancellation_cleanup_records_a_local_activity_before_root_cleanup() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "scope-cleanup").await;
    let run = start(&app, "local-cleanup-scope").await;
    let first = claim(&app, "scope-cleanup").await;
    let (status, opened) = task_call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let scope = opened["scope_id"].as_str().unwrap().to_owned();
    let (status, body) = complete(&app, &first, json!([{"type": "start_timer", "delay_seconds": 3600, "cancellation_scope_id": scope}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let pending = request_cancellation(&app, &run, 300).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scope_request = history.as_array().unwrap().iter()
        .find(|event| event["event_type"] == "CancellationScopeRequested" && event["payload"]["scope_id"] == json!(scope))
        .unwrap_or_else(|| panic!("the run's request reaches the scope: {history}"))["payload"]["request_id"].clone();

    // The scope's delivery at its timer, then its shielded cleanup and the
    // parent's next wait.
    let resumed = claim(&app, "scope-cleanup").await;
    let at = json!({"scope_id": scope, "request_id": scope_request, "sequence": 2, "call_kind": "timer"});
    let (status, prepared) = task_call(&app, &resumed, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = task_call(&app, &resumed, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["timer_cancellations"][0]["fenced"], true, "{delivered}");
    let (status, body) = complete(&app, &resumed, json!([cleanup("cleanup.scope"), timer(3600)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The root request is delivered at that wait, and root cleanup closes.
    let root = claim(&app, "scope-cleanup").await;
    assert!(!root.is_null(), "the run's request still needs its delivery");
    let (status, delivered) = task_call(&app, &root, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 4, "call_kind": "timer"})).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, body) = complete(&app, &root, json!([cleanup("cleanup.root"), done()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run_status"], "cancelled", "{body}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let local = local_events(&history);
    let scheduled: Vec<_> = local.iter().filter(|event| event["event_type"] == "ActivityScheduled")
        .map(|event| (event["payload"]["activity_type"].clone(), event["payload"]["sequence"].clone())).collect();
    assert_eq!(scheduled, [(json!("cleanup.scope"), json!(3)), (json!("cleanup.root"), json!(5))], "{history}");
    // Local activities are not scope members: neither report names the scope.
    assert!(local.iter().all(|event| event["payload"].get("cancellation_scope_id").is_none_or(Value::is_null)), "{history}");
    let order: Vec<_> = types(&history).into_iter().filter(|kind| matches!(kind.as_str(),
        "CancellationScopeDelivered" | "ActivityCompleted" | "TimerScheduled" | "CooperativeCancellationDelivered" | "WorkflowCancelled")).collect();
    assert_eq!(order, ["TimerScheduled", "CancellationScopeDelivered", "ActivityCompleted", "TimerScheduled",
        "CooperativeCancellationDelivered", "ActivityCompleted", "WorkflowCancelled"], "{history}");
    runtime.close().await;
    database.remove().await;
}

/// Server #1824: a run cancellation that arrives while the worker runs a
/// local activity inside its claim is delivered at that call's
/// `local_activity` boundary, the next sequence, which the call has not yet
/// authored. Native holds no attempt for it, so the delivery cancels
/// nothing; the worker stops its own callback, then records its shielded
/// cleanup after the boundary and closes the run cancelled.
#[tokio::test]
async fn a_request_during_a_local_activity_is_delivered_at_its_boundary() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "local-boundary").await;
    let run = start(&app, "local-boundary-root").await;
    let first = claim(&app, "local-boundary").await;
    let pending = request_cancellation(&app, &run, 300).await;

    // The boundary must be the next sequence, and must not name a remote
    // activity's sequence.
    let (status, refused) = task_call(&app, &first, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 2, "call_kind": "local_activity"})).await;
    assert_eq!((status, refused["reason"].as_str()), (StatusCode::CONFLICT, Some("cancellation_delivery_sequence_mismatch")), "{refused}");
    let (status, delivered) = task_call(&app, &first, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 1, "call_kind": "local_activity"})).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!((&delivered["sequence"], &delivered["call_kind"]), (&json!(1), &json!("local_activity")), "{delivered}");
    // A repeated delivery after a lost reply answers the same boundary.
    let (status, repeated) = task_call(&app, &first, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 1, "call_kind": "local_activity"})).await;
    assert_eq!((status, &repeated["delivered"]), (StatusCode::OK, &json!(true)), "{repeated}");

    let (status, body) = complete(&app, &first, json!([cleanup("cleanup.release"), done()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run_status"], "cancelled", "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(types(&history), ["StartAccepted", "WorkflowStarted", "CooperativeCancellationRequested",
        "CooperativeCancellationDelivered", "ActivityScheduled", "ActivityStarted", "ActivityCompleted",
        "WorkflowCancelled"], "{history}");
    let delivery = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CooperativeCancellationDelivered").unwrap();
    assert_eq!((&delivery["payload"]["sequence"], &delivery["payload"]["call_kind"]), (&json!(1), &json!("local_activity")), "{delivery}");
    // The cleanup takes the sequence after the delivery boundary.
    assert!(local_events(&history).iter().all(|event| event["payload"]["sequence"] == 2), "{history}");
    runtime.close().await;
    database.remove().await;
}

/// A `local_activity` boundary at an authored sequence must have a local
/// activity's shape: a remote activity there is a shape mismatch, and a
/// local activity recorded before the request is not eligible.
#[tokio::test]
async fn a_local_activity_boundary_must_name_a_local_activity_open_at_the_request() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "local-shape").await;
    let run = start(&app, "local-shape-root").await;
    let first = claim(&app, "local-shape").await;
    let remote = json!({"type": "schedule_activity", "activity_type": "remote.work", "arguments": {"codec": "avro", "blob": EMPTY}});
    let (status, body) = complete(&app, &first, json!([cleanup("local.before"), remote])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = request_cancellation(&app, &run, 300).await;
    let resumed = claim(&app, "local-shape").await;
    let (status, refused) = task_call(&app, &resumed, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 2, "call_kind": "local_activity"})).await;
    assert_eq!((status, refused["reason"].as_str()), (StatusCode::CONFLICT, Some("cancellation_delivery_shape_mismatch")), "{refused}");
    let (status, refused) = task_call(&app, &resumed, "deliver-cancellation",
        json!({"request_id": pending["request_id"], "sequence": 1, "call_kind": "local_activity"})).await;
    assert_eq!((status, refused["reason"].as_str()), (StatusCode::CONFLICT, Some("cancellation_delivery_not_eligible")), "{refused}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(!types(&history).contains(&"CooperativeCancellationDelivered".to_owned()), "{history}");
    runtime.close().await;
    database.remove().await;
}
