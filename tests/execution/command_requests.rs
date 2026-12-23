use super::*;

// The CLI's command shapes: plain JSON input, and `[]` for a command without
// fields. Published PHP reads `[]` as empty input and ignores fields outside
// its rules.
#[tokio::test]
async fn signals_take_plain_input_and_empty_list_bodies() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let started = start(&app, "commands").await;
    let (status, signal) = request(&app, "POST", "/api/workflows/commands/signal/note",
        json!({"input":[1,"two"],"request_id":" note-1 ","unknown":true})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    let (status, empty) = request(&app, "POST", "/api/workflows/commands/signal/note", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{empty}");
    let (status, refused) = request_refused(&app, "POST", "/api/workflows/commands/signal/note", json!({"input":"x"}), "input not a list").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"]["input"], json!(["The input field must be a list or an object."]));
    let (status, refused) = request(&app, "POST", "/api/workflows/commands/signal/note", json!({"dry_run":true})).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{refused}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let received: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalReceived").collect();
    assert_eq!(received.len(), 2, "{history}");
    // The CLI's repair sends `[]`; it reaches the repair rules instead of
    // being refused as a malformed body.
    let (_, repaired) = request(&app, "POST", "/api/workflows/commands/repair", json!([])).await;
    assert_ne!(repaired["reason"], "invalid_request", "{repaired}");
}

// Without `wait_for`, PHP returns an update once it is accepted.
#[tokio::test]
async fn updates_take_plain_input_and_return_at_acceptance() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    update_worker(&app, "update-worker").await;
    start(&app, "updates").await;
    open_update_wait(&app, "update-worker").await;
    let (status, update) = request(&app, "POST", "/api/workflows/updates/update/set", json!({"input":[5],"unknown":1})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    assert_eq!(update["wait_for"], "accepted");
    assert_eq!(update["update_status"], "accepted");
    let (status, refused) = request(&app, "POST", "/api/workflows/updates/update/set",
        json!({"input":[5],"wait_policy":"accepted"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"]["wait_policy"], json!(["The wait_policy field is no longer supported. Use wait_for."]));
}

// Server #775: a completion wait holds the request open, so the server bounds
// the caller's wait_timeout_seconds and refuses a longer one before admission.
#[tokio::test]
async fn update_wait_timeout_is_bounded_before_admission() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    update_worker(&app, "update-worker").await;
    let started = start(&app, "bounded-wait").await;
    open_update_wait(&app, "update-worker").await;
    let (status, refused) = request_refused(&app, "POST", "/api/workflows/bounded-wait/update/set",
        json!({"input":[5],"wait_for":"completed","wait_timeout_seconds":61}), "wait too long").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"]["wait_timeout_seconds"],
        json!(["The wait timeout seconds field must not be greater than 60."]));
    // The run-targeted alias applies the same rule before admission.
    let run_path = format!("/api/workflows/bounded-wait/runs/{}/update/set", started["run_id"].as_str().unwrap());
    let (status, refused) = request_refused(&app, "POST", &run_path,
        json!({"input":[5],"wait_for":"completed","wait_timeout_seconds":61}), "wait too long").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"]["wait_timeout_seconds"],
        json!(["The wait timeout seconds field must not be greater than 60."]));
    let accepted = |history: &Value| history.as_array().unwrap().iter().filter(|event| event["event_type"] == "UpdateAccepted").count();
    assert_eq!(accepted(&run_history(&app, &started["workflow_id"], &started["run_id"]).await), 0, "refused before admission");
    let (status, update) = request(&app, "POST", "/api/workflows/bounded-wait/update/set",
        json!({"input":[5],"wait_for":"accepted","wait_timeout_seconds":60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    assert_eq!(accepted(&run_history(&app, &started["workflow_id"], &started["run_id"]).await), 1);
    let (status, cluster) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cluster["control_plane"]["request_contract"]["operations"]["update"]["fields"]["wait_timeout_seconds"],
        json!({"minimum":1,"maximum":60}));
}

// Server #775: a service operation bound to a workflow update hands its wait
// to the update admission. Published 2.11.3 bounds an execute request's wait
// at 60 seconds before routing, so a longer one is a validation failure.
// The workflow-task command takes the engine normalizer's 60-second ceiling
// (Server #1746), as the execute request does.
#[tokio::test]
async fn service_operations_cannot_carry_an_update_wait_past_the_ceiling() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    start(&app, "service-caller").await;
    let task = poll(&app, "worker", "workflow").await;
    let (status, refused) = finish_task(&app, &task, json!([{"type":"start_service_operation","endpoint_name":"billing",
        "service_name":"approvals","operation_name":"approve","wait_for":"completed","wait_timeout_seconds":86400,
        "request_payload":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["errors"], json!({"commands.0.wait_timeout_seconds":
        ["Workflow task command field [wait_timeout_seconds] must not exceed 60 seconds."]}), "{refused}");
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "billing"})),
        ("/api/service-endpoints/billing/services", json!({"service_name": "approvals"})),
        ("/api/service-endpoints/billing/services/approvals/operations", json!({"operation_name": "approve",
            "operation_mode": "sync", "handler_binding_kind": "update_workflow", "handler_target_reference": "approve"})),
    ] {
        let (status, created) = request(&app, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
    }
    let execute = "/api/service-endpoints/billing/services/approvals/operations/approve/execute";
    let (status, refused) = request(&app, "POST", execute, json!({"wait_timeout_seconds":61})).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("validation_failed")), "{refused}");
    assert_eq!(refused["errors"]["wait_timeout_seconds"][0], "The wait timeout seconds field must not be greater than 60.", "{refused}");
    // At the ceiling the update handler runs (Server #1746): this binding
    // names no instance, a typed handler failure.
    let (status, failed) = request(&app, "POST", execute, json!({"wait_timeout_seconds":60})).await;
    assert_eq!((status, failed["reason"].clone()), (StatusCode::CONFLICT, json!("handler_target_missing")), "{failed}");
}
