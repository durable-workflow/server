use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[tokio::test]
async fn protected_workflow_frames_survive_admission_delivery_and_completion() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/protected-workflow-payloads-v1.json"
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
        "../fixtures/protected-workflow-payloads-v1.json"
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
        fixture["side_effect_result"]["blob"]
    );
}

#[tokio::test]
async fn protected_child_and_continuation_frames_reach_their_own_runs() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/protected-workflow-payloads-v1.json"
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
        "../fixtures/protected-workflow-payloads-v1.json"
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
    assert!(answer["result"].is_null());
    assert!(answer["control_plane"]["result"].is_null());
    assert_eq!(answer["result_envelope"], fixture["query_result"]);
}

#[tokio::test]
async fn protected_update_result_survives_the_retained_response_and_history() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../fixtures/protected-workflow-payloads-v1.json"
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
    assert!(answer["result"].is_null());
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
