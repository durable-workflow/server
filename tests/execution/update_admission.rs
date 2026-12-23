//! Updates are admitted whenever the run is active, as published PHP admits
//! them. An update waits behind an earlier signal that is not applied yet,
//! and an open workflow task delivers it after its own completion.
use super::*;

async fn update(app: &Router, workflow: &str, value: i64) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(value)])),"wait_for":"accepted"})).await
}

async fn finish_signal(app: &Router, workflow: &str) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/signal/finish"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await
}

async fn complete_update(app: &Router, task: &Value, update_id: &Value, value: i64) {
    let completed = finish_task(app, task, json!([{"type":"complete_update","update_id":update_id,
        "result":envelope(Payload::Long(value))}])).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
}

fn event_types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter()
        .map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn tracked_turns_record_successful_and_failed_update_applications() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let workflow = "tracked-updates";
    let worker = "update-worker";
    update_worker(&app, worker).await;
    let run = start(&app, workflow).await;
    open_update_wait(&app, worker).await;
    let mut expected = Vec::new();
    for (index, succeeds) in [true, false].into_iter().enumerate() {
        let accepted = update(&app, workflow, 1).await;
        assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
        let update_id = &accepted.1["update_id"];
        let task = poll(&app, worker, "workflow").await;
        assert_eq!(&applied_update(&task), update_id);
        let applied = task["history_events"].as_array().unwrap().iter()
            .find(|event| event["event_type"] == "UpdateApplied" && event["payload"]["update_id"] == *update_id).unwrap();
        expected.push((applied["sequence"].to_string(), (index + 2).to_string()));
        assert_eq!(turn_inputs(&database).await, expected);
        let command = if succeeds {
            json!({"type":"complete_update","update_id":update_id,"result":envelope(Payload::Long(1))})
        } else {
            json!({"type":"fail_update","update_id":update_id,"message":"Update rejected by the workflow"})
        };
        let (status, result) = finish_task(&app, &task, json!([command.clone()])).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let answer = history.as_array().unwrap().iter()
            .find(|event| event["event_type"] == "UpdateCompleted" && event["payload"]["update_id"] == *update_id)
            .unwrap_or_else(|| panic!("no answer for {update_id}: {history}"));
        assert_eq!(answer["payload"]["failure_id"].is_string(), !succeeds, "{answer}");
        let (status, replay) = finish_task(&app, &task, json!([command])).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["recorded"], false);
        assert_eq!(turn_inputs(&database).await, expected);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn updates_around_the_first_task_are_answered_in_order() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "update-worker").await;
    let started = start(&app, "open-task-updates").await;
    // One arrives before the first task is handed out, two while a worker has it.
    let mut sent = vec![update(&app, "open-task-updates", 1).await.1["update_id"].clone()];
    let initial = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_updates(&initial), sent, "{initial}");
    for value in [2, 3] {
        sent.push(update(&app, "open-task-updates", value).await.1["update_id"].clone());
    }
    let finished = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", initial["task_id"].as_str().unwrap()),
        json!({"lease_owner":initial["lease_owner"],"workflow_task_attempt":initial["workflow_task_attempt"],
            "commands":answering(&initial, json!([{"type":"open_signal_wait","signal_name":"finish"}]))})).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    let delivered = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_updates(&delivered), sent[1..], "{delivered}");
    assert_eq!(poll(&app, "update-worker", "workflow").await, Value::Null);
    let answered = finish_task(&app, &delivered, answering(&delivered, json!([]))).await;
    assert_eq!(answered.0, StatusCode::OK, "{}", answered.1);
    assert_eq!(poll(&app, "update-worker", "workflow").await, Value::Null);
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    for kind in ["UpdateAccepted", "UpdateApplied", "UpdateCompleted"] {
        let updates = history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind)
            .map(|event| event["payload"]["update_id"].clone()).collect::<Vec<_>>();
        assert_eq!(updates, sent, "{kind}");
    }
    // The run is still waiting for its signal.
    assert_eq!(finish_signal(&app, "open-task-updates").await.0, StatusCode::ACCEPTED);
    let signalled = poll(&app, "update-worker", "workflow").await;
    assert!(applied_signal(&signalled).is_string(), "{signalled}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_rejected_signal_does_not_hold_back_later_updates() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "update-worker").await;
    let started = start(&app, "rejected-signal-update").await;
    open_update_wait(&app, "update-worker").await;
    // A rejected signal still takes a message sequence, as in PHP.
    let rejected = request(&app, "POST", "/api/workflows/rejected-signal-update/signal/unknown",
        json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(rejected.1["reason"], "unknown_signal", "{}", rejected.1);
    let accepted = update(&app, "rejected-signal-update", 3).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    let delivered = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_update(&delivered), accepted.1["update_id"], "{delivered}");
    complete_update(&app, &delivered, &accepted.1["update_id"], 3).await;
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let advanced = history.as_array().unwrap().iter()
        .rfind(|event| event["event_type"] == "MessageCursorAdvanced").unwrap();
    assert_eq!(advanced["payload"]["previous_position"], 0, "{advanced}");
    assert_eq!(advanced["payload"]["new_position"], 2, "{advanced}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_waiting_acknowledgement_delivers_a_pending_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "update-worker").await;
    start(&app, "waiting-update").await;
    let initial = poll(&app, "update-worker", "workflow").await;
    let accepted = update(&app, "waiting-update", 4).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    let acknowledged = request(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/fail", initial["task_id"].as_str().unwrap()),
        json!({"lease_owner":initial["lease_owner"],"workflow_task_attempt":initial["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"history is not ready yet"}})).await;
    assert_eq!(acknowledged.0, StatusCode::OK, "{}", acknowledged.1);
    assert_eq!(acknowledged.1["outcome"], "waiting_for_history", "{}", acknowledged.1);
    let next = acknowledged.1["next_task_id"].clone();
    assert!(next.is_string(), "{}", acknowledged.1);
    let delivered = poll(&app, "update-worker", "workflow").await;
    assert_eq!(delivered["task_id"], next);
    assert_eq!(applied_update(&delivered), accepted.1["update_id"], "{delivered}");
    complete_update(&app, &delivered, &accepted.1["update_id"], 4).await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn tracked_waiting_acknowledgement_preserves_distinct_turns_at_equal_cuts() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let worker = "equal-cut-worker";
    let workflow = "tracked-equal-cuts";
    update_worker(&app, worker).await;
    // This one has no handler for the update, so it stays for the next task.
    register(&app, "first-worker", json!(["echo"]), json!([])).await;
    let run = start(&app, workflow).await;
    let (status, accepted) = update(&app, workflow, 4).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let prefix = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let cut = &prefix.as_array().unwrap().last().unwrap()["sequence"];
    let first = poll(&app, "first-worker", "workflow").await;
    assert_eq!(first["workflow_task_turn"], json!({"turn_sequence":1,"history_start_sequence":cut,"history_end_sequence":null}));
    let (status, acknowledged) = request(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/fail", first["task_id"].as_str().unwrap()),
        json!({"lease_owner":first["lease_owner"],"workflow_task_attempt":first["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"history is not ready yet"}})).await;
    assert_eq!(status, StatusCode::OK, "{acknowledged}");
    assert_eq!(acknowledged["outcome"], "waiting_for_history");
    let second = poll(&app, worker, "workflow").await;
    assert_eq!(second["task_id"], acknowledged["next_task_id"]);
    assert_eq!(applied_update(&second), accepted["update_id"]);
    let applied = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let start = &applied.as_array().unwrap().last().unwrap()["sequence"];
    assert_eq!(second["workflow_task_turn"], json!({"turn_sequence":2,"history_start_sequence":start,"history_end_sequence":null}));
    let kinds = event_types(&applied);
    assert_eq!(kinds[prefix.as_array().unwrap().len()..], ["UpdateApplied", "MessageCursorAdvanced"], "{applied}");
    let path = format!("/api/worker/workflow-tasks/{}/history", second["task_id"].as_str().unwrap());
    let mut page_request = json!({"lease_owner":second["lease_owner"],"workflow_task_attempt":second["workflow_task_attempt"],"history_page_size":1});
    let (status, page) = request(&app, "POST", &path, page_request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["workflow_task_turns"], json!([{"turn_sequence":1,"history_start_sequence":cut,"history_end_sequence":cut}]));
    page_request["next_history_page_token"] = page["next_history_page_token"].clone();
    let (status, page) = request(&app, "POST", &path, page_request).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["workflow_task_turns"], json!([second["workflow_task_turn"]]));
    let cuts = text_rows(&database,
        "SELECT CAST(history_start_sequence AS TEXT),CAST(history_end_sequence AS TEXT) FROM dw_workflow_turns WHERE turn_sequence=1",
        "SELECT history_start_sequence::text,history_end_sequence::text FROM dw_workflow_turns WHERE turn_sequence=1",
        "SELECT CAST(history_start_sequence AS CHAR),CAST(history_end_sequence AS CHAR) FROM dw_workflow_turns WHERE turn_sequence=1").await;
    assert_eq!(cuts, [(cut.to_string(), cut.to_string())]);
    complete_update(&app, &second, &accepted["update_id"], 4).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_ends_while_its_parent_has_an_update_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    update_worker(&app, "update-worker").await;
    register(&app, "child-worker", json!(["child"]), json!([])).await;
    let parent = start(&app, "update-parent").await;
    let initial = poll(&app, "update-worker", "workflow").await;
    let scheduled = finish_task(&app, &initial, json!([child_command(1)])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let child = poll(&app, "child-worker", "workflow").await;
    let accepted = update(&app, "update-parent", 6).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    let finished = finish_task(&app, &child,
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    // One task holds both, and the workflow can close in it.
    let task = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_update(&task), accepted.1["update_id"], "{task}");
    assert!(event_types(&task["history_events"]).contains(&"ChildRunCompleted".to_owned()), "{task}");
    let completed = finish_task(&app, &task,
        answering(&task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}]))).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    assert_eq!(poll(&app, "update-worker", "workflow").await, Value::Null);
    let types = event_types(&run_history(&app, &parent["workflow_id"], &parent["run_id"]).await);
    assert_eq!(types.last().map(String::as_str), Some("WorkflowCompleted"), "{types:?}");
    runtime.close().await;
    database.remove().await;
}
