//! JSON that is stored as JSON nests at most 24 levels in a request. Every
//! database takes that much, and gives it back.
use super::task_retry::unsafe_poll;
use super::*;

/// `body` with lists where it has the text "nested", so that it nests `levels` in all.
fn filled(body: &Value, levels: usize) -> Value {
    fn fill(value: &mut Value, left: usize) {
        match value {
            Value::String(text) if text == "nested" => *value = (0..left).fold(json!(1), |inner, _| json!([inner])),
            Value::Array(items) => items.iter_mut().for_each(|item| fill(item, left.saturating_sub(1))),
            Value::Object(members) => members.values_mut().for_each(|member| fill(member, left.saturating_sub(1))),
            _ => {}
        }
    }
    let mut body = body.clone();
    fill(&mut body, levels);
    body
}

/// Refuses 25 levels by the field's name, then takes 24.
async fn send(app: &Router, path: &str, field: &str, body: Value) -> Value {
    let (status, refused) = request(app, "POST", path, filled(&body, 25)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {refused}");
    assert_eq!(refused["errors"], json!({field: [format!("The {field} field nests too deep. Outside of payloads, a request may nest at most 24 lists and objects.")]}), "{path}");
    let (status, taken) = request(app, "POST", path, filled(&body, 24)).await;
    assert!(status.is_success(), "{path}: {status} {taken}");
    taken
}

async fn read(app: &Router, path: &str) -> Value {
    let (status, body) = request(app, "GET", path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}

// With the stack that the Server's threads have; a debug build needs it.
#[test]
fn every_database_takes_and_returns_the_deepest_json() {
    let stack = 64 * 1024 * 1024;
    std::thread::Builder::new().stack_size(stack).spawn(move || {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_stack_size(stack).enable_all().build().unwrap().block_on(deepest_json())
    }).unwrap().join().unwrap();
}

async fn deepest_json() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let worker = json!({"worker_id":"unsafe-worker","task_queue":"test","runtime":"php","capabilities":["local_activities"],
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"]});
    assert_eq!(request(&app, "POST", "/api/worker/register", worker).await.0, StatusCode::CREATED);
    send(&app, "/api/schedules", "memo", json!({"schedule_id":"deep","spec":{"intervals":[{"every":"PT1H"}],"timezone":"UTC"},
        "action":{"workflow_type":"echo","task_queue":"other","input":[]},"memo":{"note":"nested"}})).await;
    read(&app, "/api/schedules/deep").await;
    assert_eq!(request(&app, "DELETE", "/api/schedules/deep", Value::Null).await.0, StatusCode::OK);
    // The input is a payload.
    let input = filled(&json!(["nested"]), 26);
    let started = send(&app, "/api/workflows", "memo", json!({"workflow_id":"run","workflow_type":"echo","task_queue":"test","input":input,"memo":{"note":"nested"}})).await;
    let run = format!("/api/workflows/run/runs/{}", started["run_id"].as_str().unwrap());
    let items = format!("{run}/streams/tokens/items");
    send(&app, &items, "items", json!({"items":[{"payload":"nested"}]})).await;
    assert_eq!(read(&app, &items).await["items"][0]["payload"], filled(&json!("nested"), 21));

    let turn = unsafe_poll(&app, "workflow").await;
    let complete = |turn: &Value| format!("/api/worker/workflow-tasks/{}/complete", turn["task_id"].as_str().unwrap());
    let scheduled = finish_task(&app, &turn, json!([{"type":"schedule_activity","activity_type":"activity-echo",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1}}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = unsafe_poll(&app, "activity").await;
    let claim = |field: &str, value: Value| {
        let mut body = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]});
        body[field] = value;
        body
    };
    let path = |end: &str| format!("/api/worker/activity-tasks/{}/{end}", activity["task_id"].as_str().unwrap());
    send(&app, &path("heartbeat"), "details", claim("details", json!({"at":"nested"}))).await;
    send(&app, &path("fail"), "failure.details", claim("failure", json!({"message":"no","type":"Card","details":{"at":"nested"}}))).await;

    let turn = unsafe_poll(&app, "workflow").await;
    let report = json!([{"type":"record_local_activity","activity_type":"local","arguments":envelope(Payload::Array(vec![])),
        "result":envelope(Payload::Null),"outcome":"completed","attempts":[{"attempt_id":"w-1","attempt_number":1,"outcome":"completed","duration_ms":1,
            "heartbeats":[{"elapsed_ms":0,"details":{"at":"nested"}}]}]}, {"type":"complete_workflow","result":envelope(Payload::Null)}]);
    send(&app, &complete(&turn), "commands.0.attempts", completion(&turn, report)).await;
    for view in ["", "/history", "/history/export", "/activities", "/observation"] {
        read(&app, &format!("{run}{view}")).await;
    }
    runtime.close().await;
    database.remove().await;
}
