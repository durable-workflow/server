use super::*;
use super::scope_execution::open_scope;

// A worker that gives its workflow task up without a word: its process died, or
// it wants the cancellation with the next task, as SDK Go 1.27.0 does when a
// local activity is stopped. The run waits for the end of the lease, so that
// has to leave time for the cleanup.

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
}

async fn next(app: &Router, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": "worker", "task_queue": "test", "timeout_seconds": 0}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn claim(app: &Router) -> Value {
    next(app, "workflow").await
}

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "worker", "task_queue": "test", "runtime": "go",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["clean"], "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    (database, runtime, app)
}

async fn cancel(app: &Router, workflow: &str, cleanup: i64) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"cleanup_timeout_seconds": cleanup})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

/// How many seconds of a lease are left.
fn left(lease: &Value) -> i64 {
    let ends = chrono::DateTime::parse_from_rfc3339(lease["lease_expires_at"].as_str().unwrap()).unwrap();
    (ends.to_utc() - chrono::Utc::now()).num_seconds()
}

async fn renewed(app: &Router, task: &Value) -> i64 {
    let (status, body) = call(app, task, "heartbeat", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    left(&body)
}

async fn end_lease(database: &TestDatabase, task: &Value) {
    for (table, id) in [("workflow_tasks", &task["task_id"]), ("activity_attempts", &task["activity_attempt_id"])] {
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
            id.as_str().unwrap_or_default()))).await;
    }
}

#[tokio::test]
async fn a_cleanup_has_time_left_after_a_worker_gave_its_task_up() {
    let (database, runtime, app) = setup().await;
    // The cleanup time, and the longest lease of a task that says it's cancelled.
    for (cleanup, longest) in [(30, 15), (60, 20), (600, 60)] {
        let workflow = format!("given-up-{cleanup}");
        start(&app, &workflow).await;
        let first = claim(&app).await;
        assert!(renewed(&app, &first).await > 60, "nobody has cancelled the run, so the ordinary lease counts");
        let request_id = cancel(&app, &workflow, cleanup).await;
        // The worker had the task before the request, and learns of it now.
        let lease = renewed(&app, &first).await;
        assert!((12..=15).contains(&lease), "{cleanup}: {lease}");
        end_lease(&database, &first).await;

        // The next one dies before it delivers the cancellation.
        let second = claim(&app).await;
        assert_eq!(second["cancellation_request"]["request_id"], request_id, "{second}");
        for lease in [left(&second), renewed(&app, &second).await] {
            assert!((longest - 3..=longest).contains(&lease), "{cleanup}: {lease}");
        }
        end_lease(&database, &second).await;

        let third = claim(&app).await;
        let (_, delivered) = call(&app, &third, "deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": "timer"})).await;
        assert_eq!(delivered["delivered"], true, "{delivered}");
        let (status, body) = call(&app, &third, "complete", json!({"commands": [{"type": "schedule_activity", "activity_type": "clean",
            "arguments": envelope(Payload::Array(vec![])), "retry_policy": {"max_attempts": 2, "backoff_seconds": [0]}}]})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The same for a worker that dies during a step of the cleanup.
        let step = next(&app, "activity").await;
        assert!((longest - 3..=longest).contains(&left(&step)), "{cleanup}: {step}");
        end_lease(&database, &step).await;
        let mut again = Value::Null;
        for _ in 0..100 {
            again = next(&app, "activity").await;
            if !again.is_null() {
                break;
            }
            // The deadline pass gives the activity back.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(again["attempt_number"], 2, "{again}");
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", again["task_id"].as_str().unwrap()),
            json!({"activity_attempt_id": again["activity_attempt_id"], "lease_owner": again["lease_owner"], "result": envelope(Payload::Null)}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let last = claim(&app).await;
        let (status, body) = call(&app, &last, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Null)}]})).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

// SDK PHP, Python, Rust and TypeScript deliver the cancellation with the task
// that they had before the request. From then on it's a cleanup like any other.
#[tokio::test]
async fn a_task_from_before_the_request_gets_the_longer_lease_with_the_delivery() {
    let (database, runtime, app) = setup().await;
    start(&app, "same-task").await;
    let task = claim(&app).await;
    let request_id = cancel(&app, "same-task", 600).await;
    assert!(renewed(&app, &task).await <= 15);
    let (_, delivered) = call(&app, &task, "deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": "timer"})).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    let lease = renewed(&app, &task).await;
    assert!((55..=60).contains(&lease), "{lease}");
    runtime.close().await;
    database.remove().await;
}

// The request passes on to the run's open scopes, and shortens the lease that
// the worker has at that moment.
#[tokio::test]
async fn a_request_shortens_the_lease_of_a_task_that_opened_a_scope() {
    let (database, runtime, app) = setup().await;
    start(&app, "scoped").await;
    let task = claim(&app).await;
    open_scope(&app, &task, 1, "root").await;
    cancel(&app, "scoped", 600).await;
    let (_, debug) = request(&app, "GET", "/api/workflows/scoped/debug", Value::Null).await;
    let left = left(&debug["pending_workflow_tasks"][0]);
    assert!((12..=15).contains(&left), "{debug}");
    runtime.close().await;
    database.remove().await;
}

// Server #2247: a worker renews its workflow task right before the run is
// cancelled with 60 or 30 seconds of cleanup time and no open scopes, then
// dies without renewing again. The request shortens the open task lease to
// 15 seconds so a second worker takes over in time and finishes the cleanup,
// while a worker that stays alive and renews keeps its task.
#[tokio::test]
async fn a_cleanup_finishes_when_a_worker_dies_right_after_renewing_without_open_scopes() {
    let (database, runtime, app) = setup().await;
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "backup", "task_queue": "test", "runtime": "go",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["clean"], "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    for cleanup in [60, 30] {
        let workflow = format!("renewed-before-cancel-{cleanup}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let first = claim(&app).await;
        // Renew right before the cancellation, getting the full ordinary lease.
        assert!(renewed(&app, &first).await > 60, "{cleanup}: ordinary lease before cancellation");
        let request_id = cancel(&app, &workflow, cleanup).await;

        // Without any open scope or another renewal, the stored lease is
        // already shortened to <= 15s (leaving plenty of cleanup time).
        let (_, debug) = request(&app, "GET", &format!("/api/workflows/{workflow}/debug"), Value::Null).await;
        let shortened = left(&debug["pending_workflow_tasks"][0]);
        assert!((12..=15).contains(&shortened), "{cleanup}: stored lease must shorten to ~15s, got {shortened}s: {debug}");

        // While the first worker is alive and renews, it keeps its task and
        // the backup worker cannot claim it.
        let kept = renewed(&app, &first).await;
        assert!((12..=15).contains(&kept), "{cleanup}: alive renewal must keep ~15s lease, got {kept}s");
        let (status, empty) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "backup", "task_queue": "test", "timeout_seconds": 0}), "1.20").await;
        assert_eq!((status, &empty["task"]), (StatusCode::OK, &Value::Null), "{cleanup}: alive worker must keep task");

        // Now simulate the first worker dying without another renewal; the
        // shortened lease expires and the backup worker takes over and cleans up.
        end_lease(&database, &first).await;
        let (status, takeover) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "backup", "task_queue": "test", "timeout_seconds": 0}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{takeover}");
        let second = takeover["task"].clone();
        assert_eq!((&second["lease_owner"], &second["cancellation_request"]["request_id"]), (&json!("backup"), &request_id), "{second}");
        let (_, delivered) = call(&app, &second, "deliver-cancellation", json!({"request_id": request_id, "sequence": 1, "call_kind": "timer"})).await;
        assert_eq!(delivered["delivered"], true, "{delivered}");
        let (status, body) = call(&app, &second, "complete", json!({"commands": [{"type": "schedule_activity", "activity_type": "clean",
            "arguments": envelope(Payload::Array(vec![]))}]})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let step = next(&app, "activity").await;
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", step["task_id"].as_str().unwrap()),
            json!({"activity_attempt_id": step["activity_attempt_id"], "lease_owner": step["lease_owner"], "result": envelope(Payload::Null)}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let last = claim(&app).await;
        let (status, body) = call(&app, &last, "complete", json!({"commands": [{"type": "complete_workflow", "result": envelope(Payload::Null)}]})).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");
        let history = run_history(&app, &json!(workflow), &run).await;
        let cancelled = history.as_array().unwrap().iter().find(|event| event["event_type"] == "WorkflowCancelled").unwrap();
        assert_eq!(cancelled["payload"]["cancellation_cleanup"]["outcome"], "completed", "{history}");
    }
    runtime.close().await;
    database.remove().await;
}
