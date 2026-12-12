//! Server #1477: admission of the portable v1 cause chain on remote activity
//! failure reports. The shared two-cause vector is
//! durable-workflow/.github conformance/failures/activity-failure-causes-v1.json.
use super::*;

const READER: &str = "activity_failure_cause_chain_reader";

fn shared_causes() -> Value {
    json!([
        {"type": "ledger.storage_busy", "message": "Storage busy at \"café/账本\"."},
        {"type": "ledger.connection_reset", "message": "Connection reset at worker\\pool.\nRetry later."}
    ])
}

async fn register_with(app: &Router, worker: &str, workflows: Value, activities: Value, capabilities: Value) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": "test",
        "runtime": "php", "supported_workflow_types": workflows, "supported_activity_types": activities,
        "capabilities": capabilities})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Sends `body` byte for byte, so a report can repeat an object member.
async fn post_raw(app: &Router, path: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder().method("POST").uri(path)
        .header("authorization", "Bearer test-token").header("content-type", "application/json")
        .header("x-namespace", "default").header("x-durable-workflow-protocol-version", "1.19")
        .body(Body::from(body)).unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// Starts a run on `worker` and returns its first activity claim.
async fn activity_claim(app: &Router, worker: &str, id: &str) -> (Value, Value) {
    let started = start(app, id).await;
    let task = poll(app, worker, "workflow").await;
    let scheduled = finish_task(app, &task, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":envelope(Payload::Array(vec![])),
        "retry_policy":{"max_attempts":3,"backoff_seconds":[0],"non_retryable_error_types":["ledger.storage_busy"]}}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    (started, poll(app, worker, "activity").await)
}

fn failure_path(activity: &Value) -> String {
    format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap())
}

fn report(activity: &Value, worker: &str, failure: Value) -> Value {
    json!({"activity_attempt_id": activity["activity_attempt_id"], "lease_owner": worker, "failure": failure})
}

fn outer(causes: Option<Value>) -> Value {
    let mut failure = json!({"type": "ledger.limit_exceeded", "message": "The ledger limit was exceeded",
        "non_retryable": false});
    if let Some(causes) = causes {
        failure["causes"] = causes;
    }
    failure
}

#[tokio::test]
async fn with_admission_off_a_cause_list_is_ignored_as_published() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_with(&app, "worker", json!(["echo"]), json!(["act"]), json!([READER])).await;
    let (started, activity) = activity_claim(&app, "worker", "causes-off").await;
    // Even a list the enabled server refuses is accepted and dropped.
    let raw = format!(r#"{{"activity_attempt_id":{},"lease_owner":"worker","failure":{{"type":"ledger.limit_exceeded","message":"m","causes":[],"causes":[{{"type":"t","type":"u","message":"m"}}]}}}}"#,
        activity["activity_attempt_id"]);
    let (status, body) = post_raw(&app, &failure_path(&activity), raw).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let retry = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityRetryScheduled").unwrap();
    assert!(retry["payload"]["exception"].get("causes").is_none(), "{retry}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn invalid_cause_reports_are_refused_before_any_write() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_activity_failure_causes(true);
    let app = router(runtime.clone());
    register_with(&app, "worker", json!(["echo"]), json!(["act"]), json!([READER])).await;
    let (started, activity) = activity_claim(&app, "worker", "causes-invalid").await;
    let before = table_counts(&database).await;
    let nine: Vec<Value> = (0..9).map(|index| json!({"type": format!("t{index}"), "message": "m"})).collect();
    let big: Vec<Value> = (0..8).map(|_| json!({"type": "t", "message": "m".repeat(2048)})).collect();
    let secret = "secret-cause-text";
    for (causes, rule, path) in [
        (json!([]), "empty", "failure.causes"),
        (json!({"0": {"type": "t", "message": "m"}}), "not_a_list", "failure.causes"),
        (json!(nine), "too_many", "failure.causes"),
        (json!([{"type": secret, "message": secret, "class": secret}]), "entry_shape", "failure.causes.0"),
        (json!([{"type": "t", "message": "m"}, {"type": 7, "message": "m"}]), "not_a_string", "failure.causes.1.type"),
        (json!([{"type": "t", "message": " \n"}]), "blank", "failure.causes.0.message"),
        (json!([{"type": "t", "message": "a\u{0}b"}]), "nul_character", "failure.causes.0.message"),
        (json!([{"type": "t".repeat(129), "message": "m"}]), "type_too_long", "failure.causes.0.type"),
        (json!([{"type": "t", "message": format!("{secret}{}", "m".repeat(2048))}]), "message_too_long", "failure.causes.0.message"),
        (json!(big), "encoded_too_large", "failure.causes"),
    ] {
        let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "worker", outer(Some(causes)))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rule}: {body}");
        assert_eq!((body["reason"].as_str(), body["rule"].as_str(), body["path"].as_str(), &body["recorded"]),
            (Some("invalid_activity_failure_causes"), Some(rule), Some(path), &json!(false)), "{body}");
        assert!(!body.to_string().contains(secret), "{body}");
    }
    // Repeated members anywhere in a report are refused, including ones a
    // last-member-wins parser would hide.
    let attempt = &activity["activity_attempt_id"];
    for failure in [
        r#"{"type":"ledger.limit_exceeded","message":"m","causes":[{"type":"a","type":"b","message":"m"}]}"#,
        r#"{"type":"ledger.limit_exceeded","message":"m","causes":[{"type":"a","type":"b","message":"m"}]}"#,
        r#"{"type":"ledger.limit_exceeded","message":"m","causes":[{"type":"t","message":"m"}],"causes":null}"#,
        r#"{"type":"ledger.limit_exceeded","message":"m","non_retryable":false,"non_retryable":true}"#,
    ] {
        let raw = format!(r#"{{"activity_attempt_id":{attempt},"lease_owner":"worker","failure":{failure}}}"#);
        let (status, body) = post_raw(&app, &failure_path(&activity), raw).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{failure}: {body}");
        assert_eq!(body["rule"], "duplicate_key", "{body}");
    }
    assert_eq!(table_counts(&database).await, before, "a refused report writes nothing");
    // The attempt is still open: the same report with an admitted list records.
    let (status, body) = request(&app, "POST", &failure_path(&activity),
        report(&activity, "worker", outer(Some(shared_causes())))).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let retries = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityRetryScheduled").count();
    assert_eq!(retries, 1, "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn admission_requires_every_live_workflow_reader_to_declare_the_chain() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_activity_failure_causes(true);
    let app = router(runtime.clone());
    // An activity-only worker is not a workflow reader and cannot qualify one.
    register_with(&app, "runner", json!([]), json!(["act"]), json!([READER])).await;
    register_with(&app, "legacy", json!(["echo"]), json!([]), json!([])).await;
    let started = start(&app, "causes-readers").await;
    let task = poll(&app, "legacy", "workflow").await;
    let scheduled = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":3,"backoff_seconds":[0]}}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = poll(&app, "runner", "activity").await;
    let refused = |body: &Value| body["reason"] == "activity_failure_causes_reader_unavailable" && body["recorded"] == false;
    let before = table_counts(&database).await;
    let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "runner", outer(Some(shared_causes())))).await;
    assert!(status == StatusCode::CONFLICT && refused(&body), "{status} {body}");
    assert_eq!(table_counts(&database).await, before, "a refused report writes nothing");
    // A capable reader beside a live legacy one does not qualify the run.
    register_with(&app, "capable", json!(["echo"]), json!([]), json!([READER])).await;
    let before = table_counts(&database).await;
    let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "runner", outer(Some(shared_causes())))).await;
    assert!(status == StatusCode::CONFLICT && refused(&body), "{status} {body}");
    assert_eq!(table_counts(&database).await, before, "a refused report writes nothing");
    // Re-registering the legacy worker as a reader qualifies every live reader.
    register_with(&app, "legacy", json!(["echo"]), json!([]), json!([READER])).await;
    let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "runner", outer(Some(shared_causes())))).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    // A report without causes never needs a reader.
    register_with(&app, "legacy", json!(["echo"]), json!([]), json!([])).await;
    let second = poll(&app, "runner", "activity").await;
    let (status, body) = request(&app, "POST", &failure_path(&second), report(&second, "runner", outer(None))).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let retries = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityRetryScheduled").count();
    assert_eq!(retries, 2, "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn admission_refuses_when_no_workflow_reader_is_live() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_activity_failure_causes(true);
    let app = router(runtime.clone());
    register_with(&app, "runner", json!([]), json!(["act"]), json!([READER])).await;
    register_with(&app, "reader", json!(["echo"]), json!([]), json!([READER])).await;
    let started = start(&app, "causes-no-reader").await;
    let task = poll(&app, "reader", "workflow").await;
    let scheduled = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":3,"backoff_seconds":[0]}}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = poll(&app, "runner", "activity").await;
    // The only workflow reader moves to another queue.
    register_with_queue(&app, "reader", "elsewhere").await;
    let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "runner", outer(Some(shared_causes())))).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("activity_failure_causes_reader_unavailable")), "{body}");
    let (status, body) = request(&app, "POST", &failure_path(&activity), report(&activity, "runner", outer(None))).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    assert!(started["run_id"].is_string());
    runtime.close().await;
    database.remove().await;
}

async fn register_with_queue(app: &Router, worker: &str, queue: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": [],
        "capabilities": [READER]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}
