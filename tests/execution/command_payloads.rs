use super::*;

const UNDECODABLE: &str = "The payload must contain one complete Avro Value encoded with the official codec. JSON is only the HTTP document transport.";

// Published PHP 2.11.1 refuses a workflow task completion whose command
// payloads are not complete Avro values, naming the field, before it applies
// any command; the task stays leased to its worker.
#[tokio::test]
async fn completion_payloads_must_decode_like_php() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "payload-worker", json!(["echo"]), json!(["a"])).await;
    let started = start(&app, "payloads").await;
    let task = poll(&app, "payload-worker", "workflow").await;
    let cases = [
        (json!([{"type":"complete_workflow","result":{"codec":"avro","blob":"AAAA"}}]), "commands.0.result.blob", UNDECODABLE),
        (json!([{"type":"record_side_effect","result":"AAAA"}]), "commands.0.result", UNDECODABLE),
        (json!([{"type":"schedule_activity","activity_type":"a","arguments":envelope(Payload::Array(vec![]))},
            {"type":"schedule_activity","activity_type":"a","arguments":{"codec":"avro","blob":"AAAA"}}]), "commands.1.arguments.blob", UNDECODABLE),
        (json!([{"type":"complete_workflow","result":[1, 2]}]), "commands.0.result",
            "Workflow task command field [result] must be a string or a payload envelope when provided."),
        (json!([{"type":"complete_workflow","result":{"codec":"","blob":"AAAA"}}]), "commands.0.result.codec",
            "The payload envelope codec must be a non-empty string."),
        (json!([{"type":"complete_workflow","result":{"codec":"avro","blob":5}}]), "commands.0.result.blob",
            "The payload envelope blob must be a string."),
    ];
    for (commands, field, message) in cases {
        let (status, refused) = finish_task(&app, &task, commands.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{commands}: {refused}");
        assert_eq!((refused["reason"].clone(), refused["errors"][field].clone()), (json!("validation_failed"), json!([message])), "{commands}: {refused}");
    }
    let (status, refused) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":{"codec":"json","blob":"[]"}}])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused["errors"]["commands.0.result.codec"][0].as_str().unwrap().starts_with("unsupported_payload_codec:"), "{refused}");
    // Nothing was recorded; the same task still completes.
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(history.as_array().unwrap().len(), 2, "{history}");
    let (status, done) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!((status, done["run_status"].clone()), (StatusCode::OK, json!("completed")), "{done}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn schedule_activity_input_is_refused_before_the_batch_can_change_the_claim() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let adjacent = "fixture-adjacent-activity";
    let input = "fixture-unrecognized-input";
    register(&app, "payload-worker", json!(["echo"]), json!(["a", adjacent])).await;
    let started = start(&app, "activity-input-diagnostic").await;
    let task = poll(&app, "payload-worker", "workflow").await;
    let export_path = format!(
        "/api/workflows/activity-input-diagnostic/runs/{}/history/export",
        started["run_id"].as_str().unwrap()
    );
    let export = async || {
        let (status, body) = request(&app, "GET", &export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let before = export().await;
    assert_eq!(before["tasks"][0]["id"], task["task_id"]);
    assert_eq!(before["tasks"][0]["status"], "leased");
    assert_eq!(before["activities"], json!([]));
    let valid = json!({
        "type":"schedule_activity","activity_type":"a",
        "arguments":envelope(Payload::Array(vec![])),
    });
    let misnamed = json!({
        "type":"schedule_activity","activity_type":adjacent,"input":[input],
    });
    let arguments = envelope(Payload::Array(vec![Payload::String(input.into())]));
    let with_both_fields = json!({
        "type":"schedule_activity","activity_type":adjacent,"arguments":arguments,"input":null,
    });

    for (commands, field) in [
        (json!([misnamed]), "commands.0.input"),
        (json!([valid, misnamed]), "commands.1.input"),
        (json!([with_both_fields]), "commands.0.input"),
    ] {
        let (status, refused) = finish_task(&app, &task, commands).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["reason"], "validation_failed", "{refused}");
        assert_eq!(refused["errors"], json!({
            (field): ["Unknown schedule_activity field [input]. Send an Avro payload in [arguments]."]
        }), "{refused}");
        let response = refused.to_string();
        assert!(!response.contains(input) && !response.contains(adjacent), "{refused}");
    }
    let mut after = export().await;
    // The run says why it was refused. The claim stays as it was.
    let marked = after["tasks"][0]["payload"].as_object_mut().unwrap().remove("refused_completion").unwrap();
    assert!(!marked.to_string().contains(input), "{marked}");
    for projection in ["tasks", "history_events", "activities"] {
        assert_eq!(after[projection], before[projection], "{projection}");
    }

    let corrected = json!({"type":"schedule_activity","activity_type":adjacent,"arguments":arguments});
    let (status, done) = finish_task(&app, &task, json!([valid, corrected])).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["recorded"], true, "{done}");
    let bundle = export().await;
    assert_eq!(bundle["activities"].as_array().unwrap().len(), 2);
    assert_eq!(bundle["history_events"].as_array().unwrap().iter()
        .filter(|event| event["type"] == "ActivityScheduled").count(), 2);
    runtime.close().await;
    database.remove().await;
}
