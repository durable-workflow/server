//! Server #2210: no NUL character gets into a stored text, on any database. A
//! report about an error arrives without it; any other field is refused by name.
use super::task_retry::{completes_run, repair_worker, unsafe_poll};
use super::*;

const NUL: &str = "a\0b";

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    (database, runtime, app)
}

fn refused(answer: &(StatusCode, Value), field: &str) {
    assert_eq!((answer.0, &answer.1["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("validation_failed")), "{field}: {}", answer.1);
    assert_eq!(answer.1["errors"], json!({field: [format!("The {field} field must not contain a NUL character.")]}), "{}", answer.1);
}

#[tokio::test]
async fn a_field_with_a_nul_is_refused_by_name() {
    let (database, runtime, app) = setup().await;
    let body = |field: &str, value: Value| {
        let mut body = json!({"workflow_id":"named","workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![]))});
        body[field] = value;
        body
    };
    for (field, value, named) in [
        ("workflow_id", json!(NUL), "workflow_id"), ("workflow_type", json!(NUL), "workflow_type"), ("task_queue", json!(NUL), "task_queue"),
        ("business_key", json!(NUL), "business_key"), ("memo", json!({"note":{"by":[NUL]}}), "memo.note.by.0"),
        ("memo", json!({NUL:1}), "memo.a\\0b"), ("search_attributes", json!({"Color":NUL}), "search_attributes.Color"),
    ] {
        refused(&request(&app, "POST", "/api/workflows", body(field, value)).await, named);
    }
    start(&app, "open").await;
    refused(&request(&app, "POST", "/api/workflows/open/cancel", json!({"reason":NUL})).await, "reason");
    refused(&request(&app, "POST", "/api/workflows/open/terminate", json!({"reason":NUL})).await, "reason");
    refused(&request(&app, "GET", "/api/workflows/op%00en", Value::Null).await, "path");
    let turn = unsafe_poll(&app, "workflow").await;
    refused(&finish_task(&app, &turn, json!([{"type":"open_condition_wait","condition_key":NUL}])).await, "commands.0.condition_key");
    // The refused completion changed nothing.
    assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

// The report of each kind of error arrives, and the run goes on with it.
#[tokio::test]
async fn an_error_report_with_a_nul_arrives_without_it() {
    let (database, runtime, app) = setup().await;
    let failure = json!({"message":NUL,"type":format!("Card{NUL}"),"stack_trace":NUL,"causes":[{"type":"Cause","message":NUL}]});
    let started = start(&app, "reported").await;
    let turn = unsafe_poll(&app, "workflow").await;
    let failed = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", turn["task_id"].as_str().unwrap()),
        json!({"lease_owner":turn["lease_owner"],"workflow_task_attempt":turn["workflow_task_attempt"],"failure":failure})).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await;
    let turn = unsafe_poll(&app, "workflow").await;
    let scheduled = finish_task(&app, &turn, json!([{"type":"schedule_activity","activity_type":"activity-echo",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let task = unsafe_poll(&app, "activity").await;
    let failed = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":task["lease_owner"],"failure":failure})).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(turn["workflow_id"], "reported", "{turn}");
    let ended = finish_task(&app, &turn, json!([{"type":"fail_workflow","message":NUL,"exception_type":NUL,"exception_class":NUL}])).await;
    assert_eq!((ended.0, &ended.1["run_status"]), (StatusCode::OK, &json!("failed")), "{}", ended.1);
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let text = history.to_string();
    assert!(!text.contains("\\u0000") && text.contains("Carda\\\\0b"), "{text}");
    runtime.close().await;
    database.remove().await;
}

// An encoded payload may contain everything.
#[tokio::test]
async fn a_payload_keeps_its_nul() {
    let (database, runtime, app) = setup().await;
    let (status, body) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"kept","workflow_type":"echo","task_queue":"test","input":[NUL]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(ValueCodec::new().unwrap().decode(turn["arguments"]["blob"].as_str().unwrap()).unwrap(),
        Payload::Array(vec![Payload::String(NUL.into())]), "{turn}");
    runtime.close().await;
    database.remove().await;
}
