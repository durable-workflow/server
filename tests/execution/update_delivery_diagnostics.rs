use super::*;

// Server #1977: a ready task that delivers an accepted update, on a queue
// whose live workers serve the run's type but can't take the update, names
// what they lack in the run's diagnostics, next to the compatibility fleet
// reason, and as a finding.

async fn register_worker(app: &Router, worker: &str, capabilities: Value, updates: Value) {
    let contract = json!([{"name":"u","parameters":[{"name":"value","type":"string","required":true,"variadic":false,
        "default_available":false,"allows_null":false}]}]);
    let contracts = if updates.as_array().is_some_and(|names| !names.is_empty()) { contract } else { json!([]) };
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{"signals":[],"queries":[],"updates":updates,"update_validators":[],
            "update_contracts":contracts}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// The run's one pending workflow task and its findings.
async fn debugged(app: &Router) -> (Value, Vec<Value>) {
    debugged_workflow(app, "overdue-update").await
}

async fn debugged_workflow(app: &Router, workflow: &str) -> (Value, Vec<Value>) {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{workflow}/debug"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tasks = body["pending_workflow_tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{body}");
    (tasks[0].clone(), body["findings"].as_array().cloned().unwrap_or_default())
}

fn finding<'a>(findings: &'a [Value]) -> Option<&'a Value> {
    findings.iter().find(|finding| finding["code"] == "no_update_capable_worker")
}

#[tokio::test]
async fn an_undeliverable_update_task_names_the_missing_capability_or_declaration() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_worker(&app, "first", json!(["workflow_updates"]), json!(["u"])).await;
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"overdue-update","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = poll(&app, "first", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, update) = request(&app, "POST", "/api/workflows/overdue-update/update/u",
        json!({"input":envelope(Payload::Array(vec![Payload::String("x".into())])),"wait_for":"accepted"})).await;
    assert_eq!((status, &update["update_status"]), (StatusCode::ACCEPTED, &json!("accepted")), "{update}");

    // While the worker that declares the update is live, nothing is missing.
    let (task, findings) = debugged(&app).await;
    assert_eq!(task["update_supported_in_fleet"], true, "{task}");
    assert!(task.get("update_fleet_reason").is_none() && finding(&findings).is_none(), "{task} {findings:?}");

    // It leaves; a worker of the type without the capability is all that is left.
    database.execute("DELETE FROM workflow_worker_registrations WHERE worker_id='first'").await;
    register_worker(&app, "no-capability", json!([]), json!(["u"])).await;
    let (task, findings) = debugged(&app).await;
    assert_eq!((&task["update_supported_in_fleet"], &task["update_fleet_reason"]),
        (&json!(false), &json!("update_capability_missing")), "{task}");
    assert_eq!(task["update_fleet_message"],
        "No live worker for workflow type [echo] on task queue [test] lists the workflow_updates capability, so none can take update [u].");
    let found = finding(&findings).unwrap_or_else(|| panic!("{findings:?}"));
    assert_eq!((&found["severity"], &found["task_id"], &found["update_fleet_reason"]),
        (&json!("error"), &task["task_id"], &json!("update_capability_missing")), "{found}");
    // The compatibility reason beside it is untouched.
    assert_eq!(task["compatibility_supported_in_fleet"], true, "{task}");

    // A worker with the capability that does not declare the update.
    register_worker(&app, "undeclared", json!(["workflow_updates"]), json!([])).await;
    let (task, findings) = debugged(&app).await;
    assert_eq!(task["update_fleet_reason"], "update_not_declared", "{task}");
    assert_eq!(task["update_fleet_message"],
        "No live worker for workflow type [echo] on task queue [test] that lists workflow_updates declares update [u] in workflow_command_contracts[echo].updates.");
    assert_eq!(finding(&findings).unwrap()["update_fleet_reason"], "update_not_declared");
    assert_eq!(poll(&app, "undeclared", "workflow").await, Value::Null, "the diagnostic matches the lease check");
    assert_eq!(poll(&app, "no-capability", "workflow").await, Value::Null);

    // A worker that serves the update clears it, and takes the task.
    register_worker(&app, "fixed", json!(["workflow_updates"]), json!(["u"])).await;
    let (task, findings) = debugged(&app).await;
    assert_eq!(task["update_supported_in_fleet"], true, "{task}");
    assert!(finding(&findings).is_none(), "{findings:?}");
    let leased = poll(&app, "fixed", "workflow").await;
    assert_eq!(leased["workflow_update_id"], update["update_id"], "{leased}");
    runtime.close().await;
    database.remove().await;
}

// A protected update needs a worker that also accepts protected update
// arguments. With no live worker serving the type at all, other findings
// name the gap, and the update fields are omitted.
#[tokio::test]
async fn a_protected_update_names_the_protected_capability_and_an_empty_fleet_omits_the_fields() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let contract = |worker: &str, capabilities: Value| json!({"worker_id":worker,"task_queue":"test","runtime":"python",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{"updates":["set"],"update_validators":[],
            "update_contracts":[{"name":"set","parameters":[{"name":"value","type":"int","required":true,"allows_null":false}]}]}}});
    let (status, body) = request(&app, "POST", "/api/worker/register", contract("protected",
        json!(["workflow_updates","update_validation_tasks","protected_update_tasks_v1"]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let workflow = "overdue-protected-update";
    super::update_validation::waiting_run(&app, workflow, "test", "protected").await;
    let asked = super::update_validation::send_update(&app, workflow, "set",
        json!({"input":fixture["update_input"],"request_id":"overdue-protected-key","wait_for":"accepted"}));
    let task = super::update_validation::poll_validation(&app, "protected", "test").await;
    let (status, approval) = super::update_validation::complete(&app, task["update_id"].as_str().unwrap(), "approve",
        json!({"lease_owner":"protected","update_validation_attempt":task["update_validation_attempt"]})).await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    let (status, accepted) = asked.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let (task, findings) = debugged_workflow(&app, workflow).await;
    assert_eq!(task["update_supported_in_fleet"], true, "{task}");
    assert!(finding(&findings).is_none(), "{findings:?}");

    // Only a worker that takes updates but not protected arguments is left.
    database.execute("DELETE FROM workflow_worker_registrations WHERE worker_id='protected'").await;
    let (status, body) = request(&app, "POST", "/api/worker/register", contract("plain",
        json!(["workflow_updates","update_validation_tasks"]))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (task, findings) = debugged_workflow(&app, workflow).await;
    assert_eq!((&task["update_supported_in_fleet"], &task["update_fleet_reason"]),
        (&json!(false), &json!("protected_update_capability_missing")), "{task}");
    assert_eq!(task["update_fleet_message"],
        "No live worker for workflow type [echo] on task queue [test] that lists workflow_updates accepts protected update arguments, which update [set] carries.");
    assert_eq!(finding(&findings).unwrap()["update_fleet_reason"], "protected_update_capability_missing");
    assert_eq!(poll(&app, "plain", "workflow").await, Value::Null, "the diagnostic matches the lease check");

    // No live worker serves the type: the update fields are left out.
    database.execute("DELETE FROM workflow_worker_registrations WHERE worker_id='plain'").await;
    let (task, findings) = debugged_workflow(&app, workflow).await;
    for field in ["update_supported_in_fleet", "update_fleet_reason", "update_fleet_message"] {
        assert!(task.get(field).is_none(), "{field}: {task}");
    }
    assert!(finding(&findings).is_none(), "{findings:?}");
    runtime.close().await;
    database.remove().await;
}
