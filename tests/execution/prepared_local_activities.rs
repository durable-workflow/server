use super::*;

// Server #1827: native serves the prepared local-activity routes that
// `durable-workflow/workflow`'s `PreparedLocalActivityTaskBridge` and the
// retired Laravel Server's `PreparedLocalActivityController` served.

const PREPARED: &str = "prepared_local_activities";

async fn register(app: &Router, worker: &str, capabilities: Value) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, worker: &str) -> Value {
    let response = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

async fn checkpoint(app: &Router, task: &Value, fields: Value, protocol: &str) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/checkpoint",
        task["task_id"].as_str().unwrap()), body, protocol).await
}

fn marker(change: &str) -> Value {
    json!({"type":"record_version_marker","change_id":change,"version":1,"min_supported":1,"max_supported":1})
}

fn history_types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

/// `checkpointLocalActivityPrefix`: the scope checkpoint's commit, with the
/// local reasons and its own retained receipt.
#[tokio::test]
async fn a_local_prefix_commits_under_the_claim_and_retries_from_its_receipt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "local-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "local-prefix").await;
    let task = claim(&app, "local-worker").await;
    let commands = json!([{"type":"record_side_effect","result":envelope(Payload::Long(7))}, marker("before-local")]);

    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"local-1","start_sequence":1,"commands":commands}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!((receipt["checkpointed"].clone(), receipt["duplicate"].clone(), receipt["reason"].clone()),
        (json!(true), json!(false), Value::Null), "{receipt}");
    assert_eq!((receipt["checkpoint_id"].clone(), receipt["start_sequence"].clone(), receipt["next_sequence"].clone()),
        (json!("local-1"), json!(1), json!(3)), "{receipt}");
    assert_eq!(receipt["history_refresh_page_token"], "MA==");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(recorded.ends_with(&["SideEffectRecorded".to_owned(), "VersionMarkerRecorded".to_owned()]), "{recorded:?}");

    let (status, again) = checkpoint(&app, &task, json!({"checkpoint_id":"local-1","start_sequence":1,"commands":commands}), "1.20").await;
    assert_eq!((status, again["duplicate"].clone(), again["fingerprint"].clone()), (StatusCode::OK, json!(true), receipt["fingerprint"].clone()));
    let (status, mismatch) = checkpoint(&app, &task,
        json!({"checkpoint_id":"local-1","start_sequence":1,"commands":[marker("other")]}), "1.20").await;
    assert_eq!((status, mismatch["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_checkpoint_mismatch")), "{mismatch}");
    let (status, stale) = checkpoint(&app, &task,
        json!({"checkpoint_id":"local-2","start_sequence":1,"commands":[marker("late")]}), "1.20").await;
    assert_eq!((status, stale["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_checkpoint_sequence_mismatch")), "{stale}");
    // A local report reconstructs an executed callback; it is not a prefix.
    let (status, report) = checkpoint(&app, &task,
        json!({"checkpoint_id":"local-3","start_sequence":3,"commands":[{"type":"record_local_activity"}]}), "1.20").await;
    assert_eq!(status, StatusCode::CONFLICT, "{report}");

    // The two receipts are separate: a scope checkpoint with the same id is
    // not a retry of the local one.
    let (status, scope) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/checkpoint", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "checkpoint_id":"local-1","start_sequence":3,"commands":[marker("scope")]}), "1.20").await;
    assert_eq!((status, scope["duplicate"].clone(), scope["start_sequence"].clone()), (StatusCode::OK, json!(false), json!(3)), "{scope}");
}

/// The claim must have been issued to a worker that registered
/// `prepared_local_activities`, and the request must be protocol 1.20.
#[tokio::test]
async fn a_local_prefix_needs_a_prepared_claim_and_protocol_1_20() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "cooperative-only", json!(["cooperative_cancellation"])).await;
    let run = start(&app, "local-prefix-refused").await;
    let task = claim(&app, "cooperative-only").await;
    let fields = json!({"checkpoint_id":"local-1","start_sequence":1,"commands":[marker("m")]});

    let (status, refused) = checkpoint(&app, &task, fields.clone(), "1.20").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!((refused["reason"].clone(), refused["required_capability"].clone(), refused["unavailable"].clone()),
        (json!("prepared_local_activity_not_supported"), json!(PREPARED), json!(["worker_claim_capability"])), "{refused}");
    assert_eq!(refused["worker_id"], task["lease_owner"]);

    let (status, older) = checkpoint(&app, &task, fields, "1.19").await;
    assert_eq!((status, older["unavailable"].clone()), (StatusCode::CONFLICT, json!(["request_protocol"])), "{older}");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(!recorded.contains(&"VersionMarkerRecorded".to_owned()), "{recorded:?}");
}
