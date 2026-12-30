//! The Server or its database stands still past an activity's deadline
//! (Server #2318). That is no silence of the worker: what it reported in time
//! counts, and it gets time to be heard afterwards.
use super::*;
use read_snapshots::hold_transition_lock;
use redrive::start_echo;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(2);

async fn register(app: &Router) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"rust",
        "supported_workflow_types":["echo"],"supported_activity_types":["work"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// An activity with two attempts whose `limit` is two seconds, claimed.
async fn activity(app: &Router, workflow: &str, limit: &str) -> (Value, Value) {
    let started = start_echo(app, workflow, json!({})).await;
    let task = poll(app, "worker", "workflow").await;
    assert_eq!(task["workflow_id"], workflow, "{task}");
    let mut command = json!({"type":"schedule_activity","activity_type":"work","arguments":envelope(Payload::Array(vec![])),
        "retry_policy":{"max_attempts":2,"backoff_seconds":[0]}});
    command[limit] = json!(LIMIT.as_secs());
    let (status, body) = finish_task(app, &task, json!([command])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = poll(app, "worker", "activity").await;
    assert_eq!(activity["run_id"], started["run_id"], "{activity}");
    (started, activity)
}

async fn report(app: Router, activity: Value, route: &'static str) -> (StatusCode, Value) {
    let mut body = json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]});
    match route {
        "complete" => body["result"] = envelope(Payload::Null),
        "fail" => body["failure"] = json!({"type":"Broken","message":"no","non_retryable":true}),
        _ => {}
    }
    request(&app, "POST", &format!("/api/worker/activity-tasks/{}/{route}", activity["task_id"].as_str().unwrap()), body).await
}

async fn kinds(app: &Router, started: &Value) -> Vec<String> {
    run_history(app, &started["workflow_id"], &started["run_id"]).await.as_array().unwrap().iter()
        .map(|event| event["event_type"].as_str().unwrap().to_owned()).filter(|kind| kind.starts_with("Activity")).collect()
}

/// Stops the whole Server: it runs on the test's only thread.
fn stand_still(pause: Duration) {
    std::thread::sleep(pause);
}

/// A result, a failure and a heartbeat arrive before the deadline and wait for
/// the database until after it.
#[tokio::test]
async fn a_report_that_waited_for_the_database_counts_from_its_arrival() {
    for limit in ["heartbeat_timeout", "start_to_close_timeout", "schedule_to_close_timeout"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app).await;
        let mut sent = Vec::new();
        for route in ["complete", "fail", "heartbeat"] {
            let (started, task) = activity(&app, &format!("{limit}-{route}"), limit).await;
            sent.push((started, route, task));
        }
        let writer = hold_transition_lock(&database).await;
        let sent: Vec<_> = sent.into_iter().map(|(started, route, task)| {
            (started, route, tokio::spawn(report(app.clone(), task, route)))
        }).collect();
        tokio::time::sleep(LIMIT + Duration::from_millis(700)).await;
        writer.release().await;
        for (started, route, answer) in sent {
            let (status, body) = answer.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{limit}, {route}: {body}");
            let kinds = kinds(&app, &started).await;
            let expected: &[&str] = match route {
                "complete" => &["ActivityScheduled", "ActivityStarted", "ActivityCompleted"],
                "fail" => &["ActivityScheduled", "ActivityStarted", "ActivityFailed"],
                _ => &["ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded"],
            };
            assert_eq!(kinds[..3], *expected, "{limit}, {route}");
        }
        runtime.close().await;
        database.remove().await;
    }
}

/// The whole Server stands still, and the worker's next heartbeat arrives only
/// afterwards. A worker that is gone is still noticed.
#[tokio::test]
async fn a_worker_gets_its_heartbeat_timeout_to_be_heard_after_a_pause() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app).await;
    let (alive, task) = activity(&app, "alive", "heartbeat_timeout").await;
    let (gone, _) = activity(&app, "gone", "heartbeat_timeout").await;
    stand_still(LIMIT + Duration::from_secs(1));
    tokio::time::sleep(Duration::from_millis(800)).await;
    let (status, body) = report(app.clone(), task.clone(), "heartbeat").await;
    assert_eq!((status, &body["can_continue"]), (StatusCode::OK, &json!(true)), "{body}");
    let (status, body) = report(app.clone(), task, "complete").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kinds(&app, &alive).await, ["ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded", "ActivityCompleted"]);
    let retried = tokio::time::timeout(LIMIT * 3, async {
        while !kinds(&app, &gone).await.iter().any(|kind| kind == "ActivityRetryScheduled") {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await;
    assert!(retried.is_ok(), "the lost worker's activity is tried again: {:?}", kinds(&app, &gone).await);
    runtime.close().await;
    database.remove().await;
}
