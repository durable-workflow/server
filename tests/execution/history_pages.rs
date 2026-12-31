use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

// A page holds the requested size, else DW_HISTORY_PAGE_SIZE_DEFAULT, bounded by
// DW_HISTORY_PAGE_SIZE_MAX, and ends earlier at 8 MiB of stored payloads. Pages
// of 50 or more events go gzip or deflate compressed to a worker that accepts it.

const SIGNALS: usize = 120;

/// A started run whose history holds `SIGNALS` received signals after its
/// start, with its first workflow task ready.
async fn long_history(app: &Router, workflow: &str) -> Value {
    let started = start(app, workflow).await;
    for _ in 0..SIGNALS {
        let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/note"), json!([])).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }
    // Building a history can outlast the 30-second stale window, after which
    // a silent registration cannot poll (`WorkerPollFence::isFresh`).
    let (status, body) = request(app, "POST", "/api/worker/heartbeat", json!({"worker_id":"worker"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    started
}

async fn poll_with(app: &Router, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"worker_id": "worker", "task_queue": "test", "timeout_seconds": 0});
    for (field, value) in fields.as_object().unwrap() {
        body[field] = value.clone();
    }
    request(app, "POST", "/api/worker/workflow-tasks/poll", body).await
}

async fn continuation(app: &Router, task: &Value, token: &Value, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
        "next_history_page_token": token});
    for (field, value) in fields.as_object().unwrap() {
        body[field] = value.clone();
    }
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap()), body).await
}

fn sequences(events: &Value) -> Vec<i64> {
    events.as_array().unwrap().iter().map(|event| event["sequence"].as_i64().unwrap()).collect()
}

fn decompressed(page: &Value) -> Value {
    let bytes = STANDARD.decode(page["history_events_compressed"].as_str().unwrap()).unwrap();
    let raw = match page["history_events_encoding"].as_str().unwrap() {
        "gzip" => miniz_oxide::inflate::decompress_to_vec(&bytes[10..bytes.len() - 8]).unwrap(),
        "deflate" => miniz_oxide::inflate::decompress_to_vec(&bytes).unwrap(),
        other => panic!("unexpected encoding {other}"),
    };
    serde_json::from_slice(&raw).unwrap()
}

#[tokio::test]
async fn a_poll_without_a_page_size_gets_a_page_of_the_default_size() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    long_history(&app, "whole-history").await;
    // An explicit null is the same as no page size, as in Laravel.
    let (status, polled) = poll_with(&app, json!({"history_page_size": null, "accept_history_encoding": null})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    let total = task["total_history_events"].as_i64().unwrap();
    assert!(total > SIGNALS as i64, "{total}");
    assert_eq!(sequences(&task["history_events"]), (1..=total).collect::<Vec<_>>());
    assert!(task["next_history_page_token"].is_null(), "{task}");
    assert!(task.get("history_events_compressed").is_none());
}

#[tokio::test]
async fn requested_pages_continue_at_the_default_size() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    long_history(&app, "paged-history").await;
    let (status, polled) = poll_with(&app, json!({"history_page_size": 50})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    let total = task["total_history_events"].as_i64().unwrap();
    assert_eq!(sequences(&task["history_events"]), (1..=50).collect::<Vec<_>>());
    let token = task["next_history_page_token"].clone();
    assert!(token.is_string(), "{task}");
    // A continuation page without a size holds the default 500 events.
    let (status, rest) = continuation(&app, task, &token, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(sequences(&rest["history_events"]), (51..=total).collect::<Vec<_>>());
    assert!(rest["next_history_page_token"].is_null(), "{rest}");
    // A requested continuation size applies too.
    let (status, small) = continuation(&app, task, &token, json!({"history_page_size": 10})).await;
    assert_eq!(status, StatusCode::OK, "{small}");
    assert_eq!(sequences(&small["history_events"]), (51..=60).collect::<Vec<_>>());
    assert!(small["next_history_page_token"].is_string(), "{small}");
    for invalid in [json!(0), json!(1001), json!("ten")] {
        let (status, refused) = published_schemas::refusing("invalid history page size vector",
            continuation(&app, task, &token, json!({"history_page_size": invalid}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["reason"], "invalid_page_size", "{refused}");
    }
}

#[tokio::test]
async fn an_accepted_encoding_compresses_pages_of_fifty_or_more_events() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    long_history(&app, "gzip-history").await;
    long_history(&app, "deflate-history").await;
    for (accept, encoding) in [("br, GZIP", "gzip"), ("deflate", "deflate")] {
        // An encoding alone pages at the default 500, which holds this history.
        let (status, polled) = poll_with(&app, json!({"accept_history_encoding": accept})).await;
        assert_eq!(status, StatusCode::OK, "{polled}");
        let task = &polled["task"];
        let total = task["total_history_events"].as_i64().unwrap();
        assert_eq!(task["history_events"], json!([]), "{task}");
        assert_eq!(task["history_events_encoding"], encoding);
        assert!(task["next_history_page_token"].is_null(), "{task}");
        let events = decompressed(task);
        assert_eq!(sequences(&events), (1..=total).collect::<Vec<_>>());
        // The compressed events are the plain events a continuation serves.
        let (status, plain) = continuation(&app, task, &json!(STANDARD.encode("0")), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{plain}");
        assert_eq!(plain["history_events"], events);
        // A page under 50 events stays plain.
        let start = json!(STANDARD.encode((total - 10).to_string()));
        let (status, tail) = continuation(&app, task, &start, json!({"accept_history_encoding": encoding})).await;
        assert_eq!(status, StatusCode::OK, "{tail}");
        assert_eq!(sequences(&tail["history_events"]), ((total - 9)..=total).collect::<Vec<_>>());
        assert!(tail.get("history_events_compressed").is_none(), "{tail}");
    }
    for (value, message) in [
        (json!(5), "The accept history encoding field must be a string."),
        (json!("x".repeat(65)), "The accept history encoding field must not be greater than 64 characters."),
    ] {
        let (status, refused) = published_schemas::refusing("invalid accept history encoding vector",
            poll_with(&app, json!({"accept_history_encoding": value}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["errors"]["accept_history_encoding"], json!([message]), "{refused}");
    }
}

#[tokio::test]
async fn configured_page_sizes_apply_like_php() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_query_task_config(durable_workflow_server::runtime::QueryTaskConfig {
        history_page_size_default: 30,
        history_page_size_max: 40,
        ..Default::default()
    });
    let app = router(runtime);
    register(&app, "worker", json!(["echo"]), json!([])).await;
    long_history(&app, "configured-default").await;
    long_history(&app, "configured-history").await;
    // A poll without a size uses the configured default.
    let (status, polled) = poll_with(&app, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    assert_eq!(sequences(&polled["task"]["history_events"]), (1..=30).collect::<Vec<_>>());
    assert!(polled["task"]["next_history_page_token"].is_string(), "{polled}");
    // The maximum caps a requested size.
    let (status, polled) = poll_with(&app, json!({"history_page_size": 100})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    assert_eq!(sequences(&task["history_events"]), (1..=40).collect::<Vec<_>>());
    // A continuation without a size uses the configured default.
    let (status, next) = continuation(&app, task, &task["next_history_page_token"], json!({})).await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(sequences(&next["history_events"]), (41..=70).collect::<Vec<_>>());
}

/// Without a page size, too, an answer stays small enough for a worker: a run
/// with 20 results of 1.4 MB would otherwise get 37 MB in one.
#[tokio::test]
async fn large_results_come_in_several_pages_without_a_page_size() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!(["activity-echo"])).await;
    start(&app, "large-history").await;
    let task = poll(&app, "worker", "workflow").await;
    let schedule = json!({"type":"schedule_activity","activity_type":"activity-echo","queue":"test","arguments":envelope(Payload::Array(vec![]))});
    let (status, body) = finish_task(&app, &task, json!(vec![schedule; 20])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = envelope(Payload::String("x".repeat(1_400_000)));
    let mut answer = Value::Null;
    for index in 0..20 {
        let activity = poll(&app, "worker", "activity").await;
        let mut body = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":"worker","result":result});
        if index == 19 {
            body["workflow_poll"] = json!({"worker_id":"worker","task_queue":"test","timeout_seconds":0,"poll_request_id":"carried"});
        }
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()), body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        answer = body["workflow_poll"]["answer"].clone();
    }

    // The poll that a completion carries, a poll of its own, and a worker that
    // reads the history again from its start.
    let task = &answer["task"];
    let (status, polled) = poll_with(&app, json!({"poll_request_id": "carried"})).await;
    assert_eq!(status, StatusCode::OK, "{}", polled["reason"]);
    assert_eq!(polled["task"]["history_events"], task["history_events"]);
    let (status, again) = continuation(&app, task, &Value::Null, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{}", again["reason"]);
    for first in [task, &again] {
        let pages = read_pages(&app, task, first.clone()).await;
        assert!(pages.len() >= 5, "{} pages", pages.len());
        for page in &pages {
            let size = serde_json::to_vec(page).unwrap().len();
            assert!(size < 9 * 1024 * 1024, "a page has {size} bytes");
        }
        let results = pages.iter().flatten().filter(|event| event["event_type"] == "ActivityCompleted");
        assert_eq!(results.filter(|event| event["payload"]["result"] == result).count(), 20);
    }
}

/// A page ends at 8 MiB, but always holds one event. Otherwise a run whose
/// history has a larger event would never get a task again.
#[tokio::test]
async fn an_event_larger_than_a_page_comes_in_a_page_of_its_own() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let supported = json!({"supported":true,"minimum_protocol_version":"1.20"});
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["local_activities","cooperative_cancellation"],
        "capability_manifest":{"local_activities":supported,"cooperative_cancellation":supported,
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let large = json!({"message":"x".repeat(10 * 1024 * 1024)});
    let commands = json!([{"type":"record_local_activity","activity_type":"local","outcome":"completed",
        "arguments":envelope(Payload::Array(vec![])),"result":envelope(Payload::Null),
        "attempts":[{"attempt_id":"1","attempt_number":1,"outcome":"completed","duration_ms":2,
            "heartbeats":[{"elapsed_ms":0,"details":{"message":"small"}},{"elapsed_ms":1,"details":large}]}]},
        {"type":"open_signal_wait","signal_name":"go"}]);
    for route in ["complete", "cancellation-scopes/checkpoint"] {
        let workflow = format!("large-event-{}", &route[..5]);
        start(&app, &workflow).await;
        let task = poll(&app, "worker", "workflow").await;
        let path = format!("/api/worker/workflow-tasks/{}", task["task_id"].as_str().unwrap());
        let mut body = json!({"lease_owner":"worker","workflow_task_attempt":task["workflow_task_attempt"],"commands":commands});
        if route != "complete" {
            body["commands"].as_array_mut().unwrap().pop();
            body["checkpoint_id"] = json!("large");
            body["start_sequence"] = json!(1);
        }
        let (status, answer) = request(&app, "POST", &format!("{path}/{route}"), body).await;
        assert_eq!(status, StatusCode::OK, "{route}: {}", answer["reason"]);
        let (status, answer) = if route == "complete" {
            request(&app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!({"input":[]})).await
        } else {
            request(&app, "POST", &format!("{path}/fail"), json!({"lease_owner":"worker",
                "workflow_task_attempt":task["workflow_task_attempt"],"failure":{"message":"again"}})).await
        };
        assert!(status.is_success(), "{route}: {answer}");

        let (status, polled) = poll_with(&app, json!({"timeout_seconds":10})).await;
        assert_eq!(status, StatusCode::OK, "{route}");
        let task = &polled["task"];
        assert_eq!(task["workflow_id"], workflow, "{route}: a task comes");
        let pages = read_pages(&app, task, task.clone()).await;
        let alone = pages.iter().find(|page| page[0]["payload"]["progress"] == large).expect("the large event starts a page");
        assert_eq!(alone.len(), 1, "{route}");
    }
}

/// The events of each page from `page` on. Together they are the whole
/// history, once and in order.
async fn read_pages(app: &Router, task: &Value, mut page: Value) -> Vec<Vec<Value>> {
    let mut pages: Vec<Vec<Value>> = Vec::new();
    loop {
        pages.push(page["history_events"].as_array().unwrap().clone());
        let token = page["next_history_page_token"].clone();
        if token.is_null() {
            break;
        }
        let (status, next) = continuation(app, task, &token, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{}", next["reason"]);
        page = next;
    }
    let all: Vec<_> = pages.iter().flatten().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(all, (1..=task["total_history_events"].as_i64().unwrap()).collect::<Vec<_>>());
    pages
}
