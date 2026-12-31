//! Server #2345: a query and an update validation read the run's history as
//! a workflow task does: up to a fixed end, page by page, and only the events
//! that the worker doesn't have any more.
use super::*;
use super::update_validation::{complete, poll_validation, send_update, update_body, validating_worker, waiting_run};
use std::time::Duration;

/// A PHP-like worker for `echo` that answers queries, and with `keeps` the
/// runs it completed.
async fn worker(app: &Router, name: &str, keeps: bool) {
    let mut body = json!({"worker_id":name,"task_queue":"test","runtime":"php","build_id":"build-1",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["query_tasks"],
        "workflow_command_contracts":{"echo":{"queries":["state"],"signals":["go"],
            "signal_contracts":[{"name":"go","parameters":[]}]}}});
    if keeps {
        let entry = json!({"supported":true,"minimum_protocol_version":"1.18","version":1});
        let none = json!({"supported":false,"minimum_protocol_version":"1.18"});
        body["capabilities"] = json!(["query_tasks","sticky_execution","sticky_history_suffix"]);
        body["capability_manifest"] = json!({"local_activities":none,"worker_sessions":none,
            "sticky_execution":{"supported":true,"minimum_protocol_version":"1.18"},"sticky_history_suffix":entry});
    }
    let (status, body) = request(app, "POST", "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn send_signal(app: &Router, workflow: &str) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/go"),
        json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

async fn poll_query(app: &Router, name: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (status, body) = request(app, "POST", "/api/worker/query-tasks/poll",
                json!({"worker_id":name,"task_queue":"test","timeout_seconds":1})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["task"].is_object() {
                break body["task"].clone();
            }
        }
    }).await.expect("the query is handed out")
}

fn sequences(page: &Value) -> Vec<i64> {
    page["history_events"].as_array().unwrap().iter().map(|event| event["sequence"].as_i64().unwrap()).collect()
}

async fn query_page(app: &Router, task: &Value, token: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/query-tasks/{}/history", task["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"query_task_attempt":task["query_task_attempt"],"next_history_page_token":token})).await
}

/// The sequences of `task`'s first page and of every page after it.
async fn read_on(app: &Router, task: &Value) -> Vec<i64> {
    let mut read = sequences(task);
    let mut token = task["next_history_page_token"].clone();
    while token.is_string() {
        let (status, page) = query_page(app, task, token).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(sequences(&page).len() <= 2, "{page}");
        read.extend(sequences(&page));
        token = page["next_history_page_token"].clone();
    }
    read
}

async fn answer(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"query_task_attempt":task["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(1))})).await
}

/// Two events a page.
async fn small_pages(database: &TestDatabase) -> Router {
    router(database.open().await.unwrap().with_query_task_config(durable_workflow_server::runtime::QueryTaskConfig {
        history_page_size_default: 2,
        ..Default::default()
    }))
}

#[tokio::test]
async fn a_query_reads_its_history_by_pages_up_to_a_fixed_end() {
    let database = TestDatabase::new().await;
    let app = small_pages(&database).await;
    worker(&app, "pager", false).await;
    let started = start(&app, "paged").await;
    let task = poll(&app, "pager", "workflow").await;
    assert_eq!(finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await.0, StatusCode::OK);
    send_signal(&app, "paged").await;
    let query = query_open_tasks::query_request(&app, "paged", &started["run_id"]);
    let first = poll_query(&app, "pager").await;
    let end = first["last_history_sequence"].as_i64().unwrap();
    assert!(end > 3, "{first}");
    assert_eq!(sequences(&first), [1, 2], "{first}");
    assert!(first["next_history_page_token"].is_string(), "{first}");
    assert_eq!(first["sticky_replay_mode"], "cold_replay", "{first}");
    assert!(first.get("history_after_sequence").is_none(), "{first}");
    assert!(first["workflow_arguments"].is_object(), "{first}");

    // The run applies the signal before the worker reads the next page. That
    // doesn't show, neither as an event nor on the signal.
    let task = poll(&app, "pager", "workflow").await;
    assert_eq!(finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await.0, StatusCode::OK);
    assert!(run_history(&app, &started["workflow_id"], &started["run_id"]).await.as_array().unwrap().len() as i64 > end);
    assert_eq!(read_on(&app, &first).await, (1..=end).collect::<Vec<_>>());
    let (status, page) = query_page(&app, &first, first["next_history_page_token"].clone()).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page["history_events"].as_array().unwrap().iter().all(|event| event["payload"].get("workflow_sequence").is_none()
        || event["event_type"] != "SignalReceived"), "{page}");
    // Without a token: the first event.
    let (status, again) = query_page(&app, &first, Value::Null).await;
    assert_eq!((status, sequences(&again)), (StatusCode::OK, vec![1, 2]), "{again}");

    // Only the worker that holds the query reads its history.
    let mut other = first.clone();
    other["query_task_attempt"] = json!(2);
    let (status, refused) = query_page(&app, &other, Value::Null).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("query_task_attempt_mismatch")), "{refused}");
    assert_eq!(answer(&app, &first).await.0, StatusCode::OK);
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    assert_eq!(query_page(&app, &first, Value::Null).await.0, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_worker_that_still_has_the_run_gets_only_the_events_after_it() {
    let database = TestDatabase::new().await;
    let app = small_pages(&database).await;
    worker(&app, "keeper", true).await;
    let started = start(&app, "kept").await;
    let task = poll(&app, "keeper", "workflow").await;
    let kept = task["history_last_sequence"].as_i64().unwrap();
    let mut body = completion(&task, json!([{"type":"open_signal_wait","signal_name":"go"}]));
    body["sticky_cache"] = json!({"worker_id":"keeper","workflow_id":"kept","run_id":started["run_id"],"build_id":"build-1",
        "ttl_seconds":300,"history_last_sequence":kept,"metrics":{"hit":0,"miss":1,"eviction":0,"forced_cold_replay":0}});
    let (status, done) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await;
    assert_eq!(status, StatusCode::OK, "{done}");

    let query = query_open_tasks::query_request(&app, "kept", &started["run_id"]);
    let warm = poll_query(&app, "keeper").await;
    let end = warm["last_history_sequence"].as_i64().unwrap();
    assert_eq!(warm["sticky_replay_mode"], "sticky_hit_expected", "{warm}");
    assert_eq!((warm["history_after_sequence"].clone(), warm["history_last_sequence"].clone()), (json!(kept), json!(end)), "{warm}");
    assert_eq!(read_on(&app, &warm).await, (kept + 1..=end).collect::<Vec<_>>());
    // It can still ask for everything.
    let (_, whole) = query_page(&app, &warm, Value::Null).await;
    assert_eq!(sequences(&whole), [1, 2], "{whole}");
    assert_eq!(answer(&app, &warm).await.0, StatusCode::OK);
    assert_eq!(query.await.unwrap().0, StatusCode::OK);

    worker(&app, "stranger", true).await;
    let query = query_open_tasks::query_request(&app, "kept", &started["run_id"]);
    let cold = poll_query(&app, "stranger").await;
    assert_eq!((cold["sticky_replay_mode"].clone(), cold["history_after_sequence"].clone()), (json!("forced_cold_replay"), json!(0)), "{cold}");
    assert_eq!(read_on(&app, &cold).await, (1..=end).collect::<Vec<_>>());
    assert_eq!(answer(&app, &cold).await.0, StatusCode::OK);
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
}

/// Each page starts the validation's five seconds again, so a long history
/// doesn't cost the worker its lease.
#[tokio::test]
async fn a_validation_keeps_its_lease_while_its_worker_reads_pages() {
    let database = TestDatabase::new().await;
    let app = small_pages(&database).await;
    validating_worker(&app, "reader", "q-pages", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "validated-pages", "q-pages", "reader").await;
    let caller = send_update(&app, "validated-pages", "approve_me", update_body(5, Some("p1")));
    let task = poll_validation(&app, "reader", "q-pages").await;
    let end = task["last_history_sequence"].as_i64().unwrap();
    assert_eq!(sequences(&task), [1, 2], "{task}");
    let id = task["update_validation_task_id"].as_str().unwrap();
    let path = format!("/api/worker/update-validation-tasks/{id}/history");
    let page = |attempt: i64, token: Value| request(&app, "POST", &path,
        json!({"lease_owner":"reader","update_validation_attempt":attempt,"next_history_page_token":token}));
    let (status, refused) = page(2, Value::Null).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("stale_update_validation_completion")), "{refused}");
    let mut read = sequences(&task);
    let mut token = task["next_history_page_token"].clone();
    // Three waits of three seconds: longer than one lease.
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (status, next) = page(1, token.clone()).await;
        assert_eq!(status, StatusCode::OK, "{next}");
        if token.is_string() {
            read.extend(sequences(&next));
            token = next["next_history_page_token"].clone();
        }
    }
    while token.is_string() {
        let (_, next) = page(1, token).await;
        read.extend(sequences(&next));
        token = next["next_history_page_token"].clone();
    }
    assert_eq!(read, (1..=end).collect::<Vec<_>>());
    tokio::time::sleep(Duration::from_secs(3)).await;
    let (status, body) = complete(&app, id, "approve", json!({"lease_owner":"reader","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(caller.await.unwrap().0, StatusCode::ACCEPTED);
    let (status, over) = page(1, Value::Null).await;
    assert_eq!((status, over["reason"].clone()), (StatusCode::CONFLICT, json!("duplicate_update_validation_completion")), "{over}");
}
