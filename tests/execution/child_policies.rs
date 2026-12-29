use super::*;

async fn cooperative_parent(app: &Router) -> Value {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"policy-parent","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let polled = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"policy-parent","task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(polled.0, StatusCode::OK, "{}", polled.1);
    polled.1["task"].clone()
}

async fn finish_cooperative(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":commands}), "1.20").await
}

fn with(policies: Value) -> Value {
    let mut command = child_command(1);
    for (field, value) in policies.as_object().unwrap() {
        command[field] = value.clone();
    }
    command
}

// Published PHP validates a child's policies (the request rules, then the
// command normalizer) and records them on the child call, its link and the
// parent's child events, where SDK replay compares them with its command.
#[tokio::test]
async fn child_policies_are_validated_and_recorded_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "policy-parent").await;
    let task = cooperative_parent(&app).await;
    for (field, value, messages) in [
        ("cancellation_policy", json!("never"), json!(["The selected commands.0.cancellation_policy is invalid."])),
        ("cancellation_policy", json!(1), json!(["The commands.0.cancellation_policy field must be a string."])),
        ("parent_close_policy", json!("orphan"),
            json!(["The parent_close_policy must be one of: abandon, request_cancellation, terminate."])),
    ] {
        let (status, refused) = published_schemas::refusing("invalid child policy vector",
            finish_cooperative(&app, &task, json!([with(json!({field: value}))]))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["reason"], "validation_failed", "{refused}");
        assert_eq!(refused["errors"][format!("commands.0.{field}")], messages, "{refused}");
    }

    let command = with(json!({"parent_close_policy":" request_cancellation ","cancellation_policy":"wait_cancellation_completed"}));
    let (status, applied) = finish_cooperative(&app, &task, json!([command])).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for kind in ["ChildWorkflowScheduled", "ChildRunStarted"] {
        let event = history.as_array().unwrap().iter().find(|event| event["event_type"] == kind).unwrap();
        assert_eq!(event["payload"]["parent_close_policy"], "request_cancellation", "{event}");
        assert_eq!(event["payload"]["cancellation_policy"], "wait_cancellation_completed", "{event}");
    }
    let rows = |sql: &'static str| task_retry::rows(&database, sql);
    assert_eq!(rows("SELECT COUNT(*) FROM workflow_child_calls WHERE parent_close_policy='request_cancellation' AND cancellation_propagation").await, 1);
    assert_eq!(rows("SELECT COUNT(*) FROM workflow_links WHERE link_type='child_workflow' AND parent_close_policy='request_cancellation'").await, 1);

    // A parent whose child propagates its cancellation admits the request
    // (the cascade itself is in child_cascade.rs).
    let (status, accepted) = request(&app, "POST", "/api/workflows/policy-parent/cancel",
        json!({"reason":"cascade","cleanup_timeout_seconds":30})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
}

// `childCancellationPolicyGuard`: a request-cancellation parent-close policy
// or a propagating cancellation policy needs a cooperative claim.
#[tokio::test]
async fn cooperative_child_policies_need_a_cooperative_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "plain-parent", json!(["echo"]), json!([])).await;
    start(&app, "plain-parent").await;
    let task = poll(&app, "plain-parent", "workflow").await;
    for policies in [json!({"parent_close_policy":"request_cancellation"}), json!({"cancellation_policy":"try_cancel"})] {
        let (status, refused) = finish_task(&app, &task, json!([with(policies)])).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["reason"], "child_cancellation_policy_not_supported", "{refused}");
        assert_eq!(refused["unavailable"], json!(["worker_claim_capability"]), "{refused}");
        assert_eq!((refused["requested_version"].clone(), refused["minimum_protocol_version"].clone()), (json!("1.20"), json!("1.20")));
        assert_eq!(refused["recorded"], false);
    }
    // Other policies need nothing more.
    let (status, applied) = finish_task(&app, &task, json!([with(json!({"parent_close_policy":"terminate"}))])).await;
    assert_eq!(status, StatusCode::OK, "{applied}");
}

// Server #2042: ChildWorkflowScheduled records the child's encoded arguments
// and history exports include the field and its payload manifest entry;
// ChildRunStarted does not duplicate the arguments.
#[tokio::test]
async fn child_workflow_scheduled_records_arguments_in_history_and_export() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "child-args-worker", json!(["echo", "child"]), json!([])).await;
    let run = start(&app, "child-args-parent").await;
    let task = poll(&app, "child-args-worker", "workflow").await;
    let expected_args = envelope(Payload::Array(vec![Payload::String("order-42".into()), Payload::Long(99)]));
    let (status, applied) = finish_task(
        &app,
        &task,
        json!([{
            "type": "start_child_workflow",
            "workflow_type": "child",
            "arguments": expected_args,
        }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let events = history.as_array().unwrap();
    let scheduled = events
        .iter()
        .find(|event| event["event_type"] == "ChildWorkflowScheduled")
        .unwrap();
    assert_eq!(scheduled["payload"]["arguments"], expected_args, "{scheduled}");
    assert_eq!(scheduled["payload"]["payload_codec"], "avro", "{scheduled}");
    let started = events
        .iter()
        .find(|event| event["event_type"] == "ChildRunStarted")
        .unwrap();
    assert!(started["payload"].get("arguments").is_none(), "{started}");

    let export_path = format!(
        "/api/workflows/{}/runs/{}/history/export",
        run["workflow_id"].as_str().unwrap(),
        run["run_id"].as_str().unwrap()
    );
    let (status, exported) = request(&app, "GET", &export_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let exported_events = exported["history_events"].as_array().unwrap();
    let (scheduled_index, exported_scheduled) = exported_events
        .iter()
        .enumerate()
        .find(|(_, event)| event["type"] == "ChildWorkflowScheduled")
        .unwrap();
    assert_eq!(exported_scheduled["payload"]["arguments"], expected_args, "{exported_scheduled}");
    let expected_manifest_path = format!("history_events.{scheduled_index}.payload.arguments");
    let manifest_entry = exported["payload_manifest"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == expected_manifest_path)
        .expect("payload manifest includes ChildWorkflowScheduled arguments");
    assert_eq!(manifest_entry["available"], json!(true), "{manifest_entry}");
    assert_eq!(manifest_entry["codec"], json!("avro"), "{manifest_entry}");

    runtime.close().await;
    database.remove().await;
}
