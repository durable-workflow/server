//! Server #2210: a workflow sees a local activity's error before the Server
//! does, and may pass it on. So its history keeps the text as it was sent, on
//! every database, and a replay calls the next activity with the same text.
use super::prepared_local_activities as prepared;
use super::*;

/// Texts that a query on the event could break: a NUL, the same written out,
/// three backslashes before it, all of them together, and one that is long.
pub(super) fn texts() -> [String; 7] {
    ["a\0b".into(), "a\\u0000b".into(), "\\\\\\u0000".into(), "\\\0\\\\\0".into(), "\0\0\\u0000\\\0 end\\".into(), " \n\0x \r\n".into(), format!("\0{}", "界".repeat(30_000))]
}

pub(super) fn local(id: &str, text: &str) -> Value {
    json!({"type":"record_local_activity","activity_type":"charge","arguments":envelope(Payload::Array(vec![])),"outcome":"failed",
        "retry_policy":{"max_attempts":2,"backoff_seconds":[0]},"message":text,"exception_type":text,"attempts":[
            {"attempt_id":format!("{id}-1"),"attempt_number":1,"outcome":"failed","duration_ms":5,"message":text,"exception_type":text,
                "retry_reason":"failure","backoff_seconds":0,"heartbeats":[{"elapsed_ms":1,"details":{"note":text}}]},
            {"attempt_id":format!("{id}-2"),"attempt_number":2,"outcome":"failed","duration_ms":5,"message":text,"exception_type":text}]})
}

/// The error texts of the local activity in a history.
pub(super) fn kept(events: &Value) -> Vec<(String, String)> {
    events.as_array().unwrap().iter()
        .filter(|event| matches!(event["event_type"].as_str().unwrap(), "ActivityRetryScheduled" | "ActivityFailed"))
        .flat_map(|event| ["message", "exception_type"].map(|field| event["payload"][field].as_str().unwrap().to_owned()))
        .collect::<Vec<_>>().chunks(2).map(|pair| (pair[0].clone(), pair[1].clone())).collect()
}

/// Every page that shows the run answers.
async fn readable(app: &Router, run: &Value) {
    let (workflow, id) = (run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
    for path in [format!("/api/workflows/{workflow}"), format!("/api/workflows/{workflow}/runs/{id}"), "/api/workflows".into(),
        format!("/api/workflows/{workflow}/runs/{id}/history/export")]
    {
        let (status, body) = request(app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
}

// try { localActivity(charge) } catch (e) { activity(notify, e.message) }
#[tokio::test]
async fn a_replay_reads_a_local_activity_s_error_as_it_was_sent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["notify"],"capabilities":["local_activities"],
        "capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.0"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.0"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.0"}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (index, text) in texts().into_iter().enumerate() {
        let id = format!("local-{index}");
        let run = start(&app, &id).await;
        let turn = poll(&app, "worker", "workflow").await;
        let notify = envelope(Payload::Array(vec![Payload::String(text.clone())]));
        let (status, body) = finish_task(&app, &turn, json!([local(&id, &text),
            {"type":"schedule_activity","activity_type":"notify","arguments":notify,"retry_policy":{"max_attempts":1}}])).await;
        assert_eq!(status, StatusCode::OK, "{index}: {body}");
        let task = poll(&app, "worker", "activity").await;
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":"worker","activity_attempt_id":task["activity_attempt_id"],"result":envelope(Payload::Long(1))})).await;
        assert_eq!(status, StatusCode::OK, "{index}: {body}");
        // A worker without a cache replays the whole history from here.
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(turn["workflow_id"], json!(id), "{turn}");
        assert_eq!(kept(&turn["history_events"]), vec![(text.clone(), text.clone()); 2], "{index}");
        readable(&app, &run).await;
        assert_eq!(finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await.0, StatusCode::OK);
        assert_eq!(kept(&run_history(&app, &run["workflow_id"], &run["run_id"]).await), vec![(text.clone(), text); 2], "{index}");
        readable(&app, &run).await;
    }
    summaries_settled(&database).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_prepared_local_activity_s_error_stays_as_it_was_sent() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    prepared::register(&app, "worker", json!(["cooperative_cancellation", prepared::PREPARED])).await;
    for (index, text) in texts().into_iter().enumerate() {
        let run = start(&app, &format!("prepared-{index}")).await;
        let shape = prepared::descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}));
        let mut turn = Value::Null;
        for attempt in ["first", "second"] {
            turn = prepared::claim(&app, "worker").await;
            let (status, body) = prepared::prepare(&app, &turn, 1, &format!("{attempt}-{index}"), shape.clone()).await;
            assert_eq!(status, StatusCode::OK, "{index}: {body}");
            let (status, body) = prepared::operate(&app, &turn, &body["activity_attempt_id"], "outcome",
                json!({"report":{"outcome":"failed","message":text,"exception_type":text}})).await;
            assert_eq!(status, StatusCode::OK, "{index}: {body}");
        }
        assert_eq!(kept(&run_history(&app, &run["workflow_id"], &run["run_id"]).await), vec![(text.clone(), text); 2], "{index}");
        readable(&app, &run).await;
        let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", turn["task_id"].as_str().unwrap()),
            completion(&turn, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{index}: {body}");
    }
    summaries_settled(&database).await;
    runtime.close().await;
    database.remove().await;
}
