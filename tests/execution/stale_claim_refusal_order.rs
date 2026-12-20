use super::*;

// Server #1824: PHP's workflow task ownership guard runs before it
// normalizes commands or reads their payloads, so a stale owner learns that
// its claim was lost (409) even when its commands are malformed. Native
// checks most of a batch before its transition lock; a body refusal is
// answered with the guard's refusal whenever the claim is stale. The
// transport rules still come first, as in PHP: a body without a well-formed
// claim cannot be fenced.

async fn complete_as(app: &Router, task: &Value, attempt: i64, commands: Value) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    request(app, "POST", &path, json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": attempt, "commands": commands})).await
}

#[tokio::test]
async fn a_replaced_owners_malformed_completion_is_refused_as_stale() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "stale-order", json!(["echo"]), json!([])).await;
    let run = start(&app, "stale-order").await;
    let replaced = poll(&app, "stale-order", "workflow").await;
    register(&app, "stale-order", json!(["echo"]), json!([])).await;
    let current = poll(&app, "stale-order", "workflow").await;
    assert_eq!((current["task_id"].clone(), current["workflow_task_attempt"].as_i64()), (replaced["task_id"].clone(), Some(2)));

    // A completion without a result, and one with a payload in the wrong
    // codec: each is a body refusal for the current claim.
    let malformed = [json!([{"type": "complete_workflow"}]),
        json!([{"type": "complete_workflow", "result": {"codec": "json", "blob": "1"}}])];
    for commands in &malformed {
        let (status, body) = complete_as(&app, &replaced, 1, commands.clone()).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("workflow_task_attempt_mismatch")), "{commands}: {body}");
        assert_eq!(body["current_attempt"], 2, "{body}");
        let (status, body) = complete_as(&app, &current, 2, commands.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "the current owner keeps the body refusal: {body}");
    }

    // The current owner completes; the replaced owner's malformed report is
    // then a not-recorded refusal of a closed run.
    let (status, body) = complete_as(&app, &current, 2, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let (status, body) = complete_as(&app, &replaced, 1, malformed[0].clone()).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("run_closed")), "{body}");
    assert_eq!((&body["recorded"], &body["workflow_task_attempt"]), (&json!(false), &json!(1)), "{body}");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);

    // The transport rules still run first: a command without a type is a
    // validation failure, stale claim or not.
    let (status, body) = published_schemas::refusing("command without a type",
        complete_as(&app, &replaced, 1, json!([{"result": null}]))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    runtime.close().await;
    database.remove().await;
}
