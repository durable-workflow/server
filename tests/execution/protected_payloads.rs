use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[tokio::test]
async fn protected_workflow_frames_survive_admission_delivery_and_completion() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let mut damaged = STANDARD
        .decode(fixture["input"]["blob"].as_str().unwrap())
        .unwrap();
    damaged.push(0);
    let start = |input: Value| json!({"workflow_id":"protected","workflow_type":"echo","task_queue":"test","input":input});
    let (status, body) = request(
        &app,
        "POST",
        "/api/workflows",
        start(json!({"codec":"avro","blob":STANDARD.encode(damaged)})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["errors"]["input.blob"][0]
            .as_str()
            .unwrap()
            .contains("payload_envelope_unsupported")
    );
    let (status, started) = request(
        &app,
        "POST",
        "/api/workflows",
        start(fixture["input"].clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = poll(&app, "worker", "workflow").await;
    assert_eq!(task["arguments"], fixture["input"]);
    let (status, body) = finish_task(
        &app,
        &task,
        json!([{"type":"complete_workflow","result":fixture["result"]}]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &json!("protected"), &started["run_id"]).await;
    let completed = history
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_type"] == "WorkflowCompleted")
        .unwrap();
    assert_eq!(completed["payload"]["output"], fixture["result"]);
    let (status, description) = request(&app, "GET", "/api/workflows/protected", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{description}");
    assert_eq!(description["input_envelope"], fixture["input"]);
    assert_eq!(description["output_envelope"], fixture["result"]);
    for field in ["input", "output"] {
        assert_eq!(description[field], json!({"$type":"protected","version":1}));
    }
}

#[tokio::test]
async fn protected_scheduled_and_activity_payloads_retain_the_original_history_frames() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!(["do-work"])).await;
    let (status, body) = request(
        &app,
        "POST",
        "/api/schedules",
        json!({
            "schedule_id":"protected", "spec":{"intervals":[{"every":"1h"}],"timezone":"UTC"},
            "action":{"workflow_type":"echo","task_queue":"test","input":fixture["input"]}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = request(
        &app,
        "PUT",
        "/api/schedules/protected",
        json!({
            "action":{"input":fixture["scheduled"]}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&app, "POST", "/api/schedules/protected/trigger", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "triggered");
    let task = poll(&app, "worker", "workflow").await;
    assert_eq!(task["arguments"], fixture["scheduled"]);
    let (status, body) = finish_task(&app, &task, json!([
        {"type":"record_side_effect","result":fixture["side_effect_result"]["blob"],"payload_codec":"avro"},
        {"type":"schedule_activity","activity_type":"do-work","arguments":fixture["activity_input"]}
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = poll(&app, "worker", "activity").await;
    assert_eq!(activity["arguments"], fixture["activity_input"]);
    let path = format!(
        "/api/worker/activity-tasks/{}/complete",
        activity["task_id"].as_str().unwrap()
    );
    let mut result = json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],
        "result":fixture["activity_result"]});
    let mut damaged = STANDARD
        .decode(fixture["activity_result"]["blob"].as_str().unwrap())
        .unwrap();
    damaged.push(0);
    result["result"]["blob"] = json!(STANDARD.encode(damaged));
    let (status, body) = request(&app, "POST", &path, result.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "payload_envelope_unsupported");
    result["result"] = fixture["activity_result"].clone();
    let (status, body) = request(&app, "POST", &path, result).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &task["workflow_id"], &task["run_id"]).await;
    let payload = |kind| {
        &history
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["event_type"] == kind)
            .unwrap()["payload"]
    };
    assert_eq!(
        payload("ActivityCompleted")["result"],
        fixture["activity_result"]
    );
    assert_eq!(
        payload("SideEffectRecorded")["result"],
        fixture["side_effect_result"]
    );
}

#[tokio::test]
async fn protected_child_and_continuation_frames_reach_their_own_runs() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo", "child"]), json!([])).await;
    let parent = start(&app, "protected-parent").await;
    let original = poll(&app, "worker", "workflow").await;
    assert_eq!(original["run_id"], parent["run_id"]);
    let (status, body) = finish_task(
        &app,
        &original,
        json!([{
            "type":"start_child_workflow","workflow_type":"child","arguments":fixture["child_input"]
        }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let child = poll(&app, "worker", "workflow").await;
    assert_ne!(child["run_id"], original["run_id"]);
    assert_eq!(child["arguments"], fixture["child_input"]);
    let (status, body) = finish_task(
        &app,
        &child,
        json!([{
            "type":"complete_workflow","result":fixture["child_result"]
        }]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "worker", "workflow").await;
    assert_eq!(resumed["run_id"], original["run_id"]);
    let history = run_history(&app, &original["workflow_id"], &original["run_id"]).await;
    let completed = history
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_type"] == "ChildRunCompleted")
        .unwrap();
    assert_eq!(completed["payload"]["output"], fixture["child_result"]);
    let (status, body) = finish_task(&app, &resumed, json!([{
        "type":"continue_as_new","arguments":fixture["continued_input"],"workflow_type":null,"queue":"test"
    }])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let continued = poll(&app, "worker", "workflow").await;
    assert_eq!(continued["workflow_id"], original["workflow_id"]);
    assert_ne!(continued["run_id"], original["run_id"]);
    assert_eq!(continued["arguments"], fixture["continued_input"]);
}

#[tokio::test]
async fn protected_query_result_refuses_a_plain_projection_before_recording() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    query_worker(&app, "protected-query-worker").await;
    start(&app, "protected-query").await;
    let caller = app.clone();
    let query = tokio::spawn(async move {
        request(
            &caller,
            "POST",
            "/api/workflows/protected-query/query/state",
            json!({
                "input":envelope(Payload::Array(vec![Payload::Long(1)]))
            }),
        )
        .await
    });
    let claimed = await_query(&app, "protected-query-worker").await;
    let path = format!(
        "/api/worker/query-tasks/{}/complete",
        claimed["query_task_id"].as_str().unwrap()
    );
    let complete = |projection| {
        json!({"lease_owner":"protected-query-worker",
        "query_task_attempt":claimed["query_task_attempt"],"result_envelope":fixture["query_result"],"result":projection})
    };
    let (status, body) = request(&app, "POST", &path, complete(json!("do not record this"))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "payload_plaintext_projection_forbidden");
    let (status, body) = request(&app, "POST", &path, complete(Value::Null)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answer) = query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    // The protected result is labelled, never opened (Server #1701).
    assert_eq!(answer["result"], json!({"$type":"protected","version":1}));
    assert_eq!(answer["control_plane"]["result"], answer["result"]);
    assert_eq!(answer["result_envelope"], fixture["query_result"]);
}

#[tokio::test]
async fn protected_query_uses_a_compatible_worker_and_records_only_the_opaque_result() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    query_worker(&app, "legacy-query").await;
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":"protected-query","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["query_tasks","protected_query_tasks_v1"],
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    start(&app, "protected-query-input").await;
    let (status, body) = request(&app, "POST", "/api/workflows/protected-query-input/query/typo",
        json!({"input":fixture["query_input"]})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["reason"], "rejected_unknown_query");

    let caller = app.clone();
    let input = fixture["query_input"].clone();
    let query = tokio::spawn(async move {
        request(&caller, "POST", "/api/workflows/protected-query-input/query/state", json!({"input":input})).await
    });
    let claimed = await_query(&app, "protected-query").await;
    assert!(poll(&app, "legacy-query", "query").await.is_null());
    assert_eq!(claimed["query_arguments"], fixture["query_input"]);
    assert_eq!(claimed["protected_query"]["contract"]["parameters"][0]["type"], "int");
    let path = format!("/api/worker/query-tasks/{}/complete", claimed["query_task_id"].as_str().unwrap());
    let mut completion = json!({"lease_owner":"protected-query","query_task_attempt":claimed["query_task_attempt"],"result":7});
    let (status, body) = request(&app, "POST", &path, completion.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "protected_query_result_required");
    completion.as_object_mut().unwrap().remove("result");
    completion["result_envelope"] = fixture["query_result"].clone();
    let (status, receipt) = request(&app, "POST", &path, completion.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, retained) = request(&app, "POST", &path, completion).await;
    assert_eq!(status, StatusCode::OK, "{retained}");
    assert_eq!(receipt["recorded"], true);
    assert_eq!(retained["recorded"], false);
    for key in ["query_task_id", "query_task_attempt", "outcome"] {
        assert_eq!(retained[key], receipt[key], "{key}");
    }
    let (status, answer) = query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    // The protected result is labelled, never opened (Server #1701).
    assert_eq!(answer["result"], json!({"$type":"protected","version":1}));
    assert_eq!(answer["control_plane"]["result"], answer["result"]);
    assert_eq!(answer["result_envelope"], fixture["query_result"]);
}

#[tokio::test]
async fn protected_update_result_survives_the_retained_response_and_history() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    update_worker(&app, "protected-update-worker").await;
    let started = start(&app, "protected-update").await;
    open_update_wait(&app, "protected-update-worker").await;
    let (status, accepted) = request(
        &app,
        "POST",
        "/api/workflows/protected-update/update/set",
        json!({
            "input":envelope(Payload::Array(vec![Payload::Long(5)])),"wait_for":"accepted"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let task = poll(&app, "protected-update-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{
        "type":"complete_update","update_id":accepted["update_id"],"result":fixture["update_result"]
    }])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let path = format!(
        "/api/workflows/protected-update/updates/{}",
        accepted["update_id"].as_str().unwrap()
    );
    let (status, answer) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["result"], json!({"$type":"protected","version":1}));
    assert_eq!(answer["result_envelope"], fixture["update_result"]);
    let history = run_history(&app, &json!("protected-update"), &started["run_id"]).await;
    let event = history
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event_type"] == "UpdateCompleted")
        .unwrap();
    assert_eq!(event["payload"]["result"], fixture["update_result"]);
}

async fn approve_protected_update(
    app: &Router,
    workflow: &str,
    worker: &str,
    input: Value,
    request_id: &str,
) -> (Value, tokio::task::JoinHandle<(StatusCode, Value)>) {
    let asked = super::update_validation::send_update(
        app,
        workflow,
        "set",
        json!({"input":input,"request_id":request_id,"wait_for":"completed"}),
    );
    let validation = super::update_validation::poll_validation(app, worker, "test").await;
    let (status, approval) = super::update_validation::complete(
        app,
        validation["update_id"].as_str().unwrap(),
        "approve",
        json!({
            "lease_owner":worker,
            "update_validation_attempt":validation["update_validation_attempt"],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    (validation["update_id"].clone(), asked)
}

#[tokio::test]
async fn protected_update_failures_expose_only_the_allowlisted_fixed_type() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/protected-workflow-payloads-v1.json"
    ))
    .unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let worker = "protected-failure-worker";
    let (status, registration) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"rust","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates","update_validation_tasks","protected_update_tasks_v1"],
        "workflow_command_contracts":{"echo":{"updates":["set"],"update_validators":[],
            "update_contracts":[{"name":"set","parameters":[{"name":"value","type":"int","required":true,"allows_null":false}]}]}},
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{registration}");

    for (workflow, request_id, exception_type, expected_type) in [
        ("protected-decode-failure", "decode-failure", "update_argument_decode_failed", Some("update_argument_decode_failed")),
        ("protected-application-failure", "application-failure", "PrivateApplicationFailure", None),
    ] {
        let started = super::update_validation::waiting_run(&app, workflow, "test", worker).await;
        let (update_id, asked) = approve_protected_update(
            &app,
            workflow,
            worker,
            fixture["update_input"].clone(),
            request_id,
        )
        .await;
        let task = poll_with_timeout(&app, worker, "workflow", 5).await;
        assert_eq!(task["workflow_run_id"], started["run_id"], "expected the update claim for {workflow}: {task}");
        let (status, completed) = finish_task(&app, &task, json!([{
            "type":"fail_update","update_id":update_id,
            "message":"private update failure sentinel","exception_class":"PrivateApplicationClass",
            "exception_type":exception_type,"non_retryable":true,
        }])).await;
        assert_eq!(status, StatusCode::OK, "{completed}");

        let (status, receipt) = asked.await.unwrap();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{receipt}");
        assert_eq!(receipt["failure_message"], "Protected update execution failed.");
        match expected_type {
            Some(kind) => assert_eq!(receipt["failure_type"], kind, "{receipt}"),
            None => assert!(receipt.get("failure_type").is_none(), "{receipt}"),
        }

        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let event = history.as_array().unwrap().iter()
            .find(|event| event["event_type"] == "UpdateCompleted")
            .unwrap();
        assert_eq!(event["payload"]["message"], "Protected update execution failed.");
        assert_eq!(event["payload"]["exception_class"], "ProtectedUpdateFailed");
        assert_eq!(event["payload"]["exception_type"], expected_type.map_or(Value::Null, |kind| json!(kind)));
        assert_eq!(event["payload"]["exception"]["type"], event["payload"]["exception_type"]);
        let retained = json!({"receipt":receipt,"event":event}).to_string();
        assert!(!retained.contains("private update failure sentinel"), "{retained}");
        assert!(!retained.contains("PrivateApplicationClass"), "{retained}");
        assert!(!retained.contains("PrivateApplicationFailure"), "{retained}");
    }

    let workflow = "plain-application-failure";
    let started = super::update_validation::waiting_run(&app, workflow, "test", worker).await;
    let (status, accepted) = request(&app, "POST", &format!("/api/workflows/{workflow}/update/set"), json!({
        "input":envelope(Payload::Array(vec![Payload::Long(7)])),"wait_for":"accepted",
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let task = poll_with_timeout(&app, worker, "workflow", 5).await;
    assert_eq!(task["workflow_run_id"], started["run_id"], "expected the update claim for {workflow}: {task}");
    let (status, completed) = finish_task(&app, &task, json!([{
        "type":"fail_update","update_id":accepted["update_id"],"message":"ordinary application failure",
        "exception_class":"OrdinaryApplicationClass","exception_type":"OrdinaryApplicationFailure",
    }])).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let path = format!("/api/workflows/{workflow}/updates/{}", accepted["update_id"].as_str().unwrap());
    let (status, receipt) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{receipt}");
    assert_eq!(receipt["failure_message"], "ordinary application failure");
    assert!(receipt.get("failure_type").is_none(), "{receipt}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let event = history.as_array().unwrap().iter()
        .find(|event| event["event_type"] == "UpdateCompleted")
        .unwrap();
    assert_eq!(event["payload"]["message"], "ordinary application failure");
    assert_eq!(event["payload"]["exception_class"], "OrdinaryApplicationClass");
    assert_eq!(event["payload"]["exception_type"], "OrdinaryApplicationFailure");
}

#[tokio::test]
async fn protected_update_requires_pre_accept_validation_and_reconciles_after_close() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":"private-update-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates","update_validation_tasks","protected_update_tasks_v1"],
        "workflow_command_contracts":{"echo":{"updates":["set"],"update_validators":[],
            "update_contracts":[{"name":"set","parameters":[{"name":"value","type":"int","required":true,"allows_null":false}]}]}},
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let workflow = "private-update";
    let worker = "private-update-worker";
    let started = super::update_validation::waiting_run(&app, workflow, "test", worker).await;
    let body = json!({"input":fixture["update_input"],"request_id":"private-update-key","wait_for":"accepted"});
    let asked = super::update_validation::send_update(&app, workflow, "set", body.clone());
    let task = super::update_validation::poll_validation(&app, worker, "test").await;
    assert_eq!(task["protected_update"]["require_validator"], false);
    assert_eq!(task["protected_update"]["contract"]["parameters"][0]["type"], "int");
    assert_eq!(task["update_arguments"], fixture["update_input"]);
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(!before.as_array().unwrap().iter().any(|event| event["event_type"] == "UpdateAccepted"));
    let (status, approval) = super::update_validation::complete(
        &app, task["update_id"].as_str().unwrap(), "approve",
        json!({"lease_owner":worker,"update_validation_attempt":task["update_validation_attempt"]}),
    ).await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    let (status, accepted) = asked.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["update_id"], task["update_id"]);
    assert_eq!(accepted["intent_verified"], true);

    let claim = poll(&app, worker, "workflow").await;
    let (status, refusal) = finish_task(&app, &claim, json!([{
        "type":"complete_update","update_id":accepted["update_id"],"result":envelope(Payload::Long(7))
    }])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refusal}");
    assert_eq!(refusal["reason"], "protected_update_result_required");
    let (status, completion) = finish_task(&app, &claim, json!([
        {"type":"complete_update","update_id":accepted["update_id"],"result":fixture["update_result"]},
        {"type":"complete_workflow","result":fixture["result"]},
    ])).await;
    assert_eq!(status, StatusCode::OK, "{completion}");
    let path = "/api/workflows/private-update/update/set";
    let (status, retained) = request(&app, "POST", path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{retained}");
    assert_eq!(retained["update_id"], accepted["update_id"]);
    assert_eq!(retained["retained"], true);
    assert_eq!(retained["intent_verified"], true);
    assert_eq!(retained["result_envelope"], fixture["update_result"]);
    let mut changed = body;
    changed["input"] = fixture["update_other_input"].clone();
    let (status, refused) = request(&app, "POST", path, changed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "request_id_conflict");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    for event_type in ["UpdateAccepted", "UpdateApplied"] {
        let events: Vec<_> = history.as_array().unwrap().iter()
            .filter(|event| event["event_type"] == event_type).collect();
        assert_eq!(events.len(), 1, "{event_type}");
        assert_eq!(events[0]["payload"]["arguments"], fixture["update_input"]);
    }
}

async fn protected_signal_worker(app: &Router, typed: bool) {
    let mut contract = json!({"signals":["go"]});
    if typed {
        contract["signal_contracts"] = json!([{"name":"go","parameters":[]}]);
    }
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":"signal-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
        "supported_activity_types":[],"workflow_command_contracts":{"echo":contract},
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn protected_signal_deduplicates_exact_ciphertext_and_preserves_both_history_events() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    protected_signal_worker(&app, false).await;
    let started = start(&app, "protected-signal").await;
    let task = poll(&app, "signal-worker", "workflow").await;
    assert_eq!(
        finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await.0,
        StatusCode::OK
    );
    let path = "/api/workflows/protected-signal/signal/go";
    let request_body = |input: &Value| json!({"input":input,"request_id":"protected-signal-key"});
    let input = &fixture["signal_input"];
    let (status, original) = request(&app, "POST", path, request_body(input)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{original}");
    assert_eq!(original["retained"], false);
    assert_eq!(task_retry::rows(&database,
        "SELECT COUNT(*) FROM dw_command_intents WHERE LENGTH(intent_digest)=68 AND intent_digest LIKE 'pv1:%'"
    ).await, 1);

    for changed in [&fixture["signal_input_resealed"], &envelope(Payload::Array(vec![]))] {
        let (status, conflict) = request(&app, "POST", path, request_body(changed)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["reason"], "request_id_conflict");
        assert_eq!(conflict["retained_command_id"], original["command_id"]);
    }

    let resumed = poll(&app, "signal-worker", "workflow").await;
    assert_eq!(resumed["signal_arguments"], *input);
    let (status, body) = finish_task(&app, &resumed, json!([{"type":"complete_workflow","result":fixture["result"]}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, replayed) = request(&app, "POST", path, request_body(input)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replayed}");
    assert_eq!(replayed["command_id"], original["command_id"]);
    assert_eq!(replayed["retained"], true);

    let history = run_history(&app, &json!("protected-signal"), &started["run_id"]).await;
    for (event, field) in [("SignalReceived", "arguments"), ("SignalApplied", "value")] {
        let values: Vec<_> = history.as_array().unwrap().iter()
            .filter(|entry| entry["event_type"] == event)
            .map(|entry| &entry["payload"][field])
            .collect();
        assert_eq!(values, vec![input], "{history}");
    }
}

#[tokio::test]
async fn protected_signal_preserves_the_server_argument_contract_gate() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    protected_signal_worker(&app, true).await;
    let started = start(&app, "contracted-protected-signal").await;
    let path = "/api/workflows/contracted-protected-signal/signal/go";
    let (status, body) = request(&app, "POST", path, json!({
        "input":fixture["signal_input"],"request_id":"protected-signal-key"
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "protected_signal_validation_unavailable");
    let history = run_history(&app, &json!("contracted-protected-signal"), &started["run_id"]).await;
    assert!(!history.as_array().unwrap().iter().any(|event| event["event_type"] == "SignalReceived"));

    let (status, body) = request(&app, "POST", path, json!({
        "input":envelope(Payload::Array(vec![])),"request_id":"protected-signal-key"
    })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["retained"], false);
}

async fn typed_signal_validator(app: &Router) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":"validator","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["update_validation_tasks","protected_signal_validation_v1"],
        "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{
            "name":"go","parameters":[{"name":"value","type":"int","required":true,"allows_null":false}]
        }]}}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn send_protected_signal(app: &Router, path: &str, body: Value) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let app = app.clone();
    let path = path.to_owned();
    tokio::spawn(async move { request(&app, "POST", &path, body).await })
}

async fn complete_signal_validation(app: &Router, task: &Value, owner: &str, failure: Option<Value>) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":owner,"update_validation_attempt":task["update_validation_attempt"]});
    let verdict = match failure {
        Some(failure) => {
            body["failure"] = failure;
            "reject"
        }
        None => "approve",
    };
    super::update_validation::complete(app, task["update_validation_task_id"].as_str().unwrap(), verdict, body).await
}

#[tokio::test]
async fn protected_signal_waits_for_the_leased_validator_and_rechecks_the_run() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    typed_signal_validator(&app).await;
    let started = start(&app, "typed-protected-signal").await;
    let path = "/api/workflows/typed-protected-signal/signal/go";
    let body = json!({"input":fixture["signal_input"],"request_id":"first"});
    let send = send_protected_signal(&app, path, body.clone());
    let task = super::update_validation::poll_validation(&app, "validator", "test").await;
    assert_eq!(task["run_id"], started["run_id"]);
    assert_eq!(task["namespace"], "default");
    assert_eq!(task["signal_arguments"], fixture["signal_input"]);
    assert_eq!(task["protected_signal"]["contract"]["parameters"][0]["type"], "int");
    assert!(task.get("history_events").is_none());
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_signal_records").await, 0);
    assert_eq!(complete_signal_validation(&app, &task, "other", None).await.0, StatusCode::CONFLICT);
    let (status, approval) = complete_signal_validation(&app, &task, "validator", None).await;
    assert_eq!(status, StatusCode::OK, "{approval}");
    let (status, admitted) = send.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    let (status, retained) = request(&app, "POST", path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retained}");
    assert_eq!(retained["command_id"], admitted["command_id"]);

    let stale = send_protected_signal(&app, path, json!({"input":fixture["signal_input"],"request_id":"stale"}));
    let task = super::update_validation::poll_validation(&app, "validator", "test").await;
    let (status, closed) = request(&app, "POST", "/api/workflows/typed-protected-signal/terminate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    let (status, successor) = request(&app, "POST", "/api/workflows/typed-protected-signal/signal-with-start/go", json!({
        "workflow_type":"echo","task_queue":"test","closed_run_policy":"start_new_run",
        "signal_input":envelope(Payload::Array(vec![Payload::Long(1)])),"request_id":"start-successor"
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{successor}");
    assert_ne!(successor["run_id"], started["run_id"]);
    // The terminate settled the validation (#1817), so the late approval
    // finds it decided.
    let (status, late) = complete_signal_validation(&app, &task, "validator", None).await;
    assert_eq!((status, late["reason"].clone()), (StatusCode::CONFLICT, json!("duplicate_update_validation_completion")), "{late}");
    let (status, body) = stale.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "protected_signal_validation_stale");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_signal_records").await, 2);
}

#[tokio::test]
async fn protected_typed_signal_with_start_publishes_nothing_before_approval() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    typed_signal_validator(&app).await;
    let path = "/api/workflows/typed-intake/signal-with-start/go";
    let body = json!({"workflow_type":"echo","task_queue":"test","input":fixture["input"],
        "signal_input":fixture["signal_input"],"request_id":"intake-key"});
    let send = send_protected_signal(&app, path, body.clone());
    let task = super::update_validation::poll_validation(&app, "validator", "test").await;
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_runs").await, 0);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_commands").await, 0);
    assert_eq!(complete_signal_validation(&app, &task, "validator", Some(json!({
        "reason":"invalid_signal_arguments","message":"private diagnostic"
    }))).await.0, StatusCode::OK);
    let (status, refusal) = send.await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refusal}");
    assert_eq!(refusal["reason"], "invalid_signal_arguments");
    assert!(!refusal.to_string().contains("private diagnostic"));
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_runs").await, 0);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE rejection_message LIKE '%private diagnostic%'").await, 0);

    let send = send_protected_signal(&app, path, body.clone());
    let task = super::update_validation::poll_validation(&app, "validator", "test").await;
    assert_eq!(complete_signal_validation(&app, &task, "validator", None).await.0, StatusCode::OK);
    let (status, started) = send.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["run_id"], task["run_id"]);
    let (status, retained) = request(&app, "POST", path, body).await;
    assert_eq!(status, StatusCode::CREATED, "{retained}");
    assert_eq!(retained["command_id"], started["command_id"]);
    let history = run_history(&app, &json!("typed-intake"), &started["run_id"]).await;
    let received: Vec<_> = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived").collect();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["payload"]["arguments"], fixture["signal_input"]);
}

#[tokio::test]
async fn protected_signal_with_start_binds_the_ciphertext_in_both_halves() {
    let fixture: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    protected_signal_worker(&app, false).await;
    let path = "/api/workflows/protected-intake/signal-with-start/go";
    let body = json!({"workflow_type":"echo","task_queue":"test","input":fixture["input"],
        "signal_input":fixture["signal_input"],"request_id":"protected-intake-key"});
    let (status, original) = request(&app, "POST", path, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{original}");
    for (field, changed) in [("input", &fixture["scheduled"]), ("signal_input", &fixture["signal_input_resealed"])] {
        let mut retry = body.clone();
        retry[field] = changed.clone();
        let (status, conflict) = request(&app, "POST", path, retry).await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(conflict["reason"], "request_id_conflict");
    }
    let (status, retained) = request(&app, "POST", path, body).await;
    assert_eq!(status, StatusCode::CREATED, "{retained}");
    assert_eq!(retained["run_id"], original["run_id"]);
    assert_eq!(retained["command_id"], original["command_id"]);
    assert_eq!(retained["retained"], true);
    let history = run_history(&app, &json!("protected-intake"), &original["run_id"]).await;
    let received: Vec<_> = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived").collect();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["payload"]["arguments"], fixture["signal_input"]);
}
