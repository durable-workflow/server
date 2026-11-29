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
