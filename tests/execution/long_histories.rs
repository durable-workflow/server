use super::*;
use cooperative_children::deliver;
use std::time::Duration;

// Server #2091: a history of more than 10,000 events leaves no room for a
// cleanup. A cancellation then closes the run at once, whoever asks, and the
// answer and the run's last event say that no cleanup ran.

const NO_ROOM: &str = "No cleanup ran: the history has more than 10,000 events.";

async fn worker(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": "cleanup-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo", "child"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands}), "1.20").await
}

async fn finish(app: &Router, task: &Value, commands: Value) {
    let (status, body) = complete(app, task, commands).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The next task, without its long history.
async fn poll(app: &Router, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": "cleanup-worker", "task_queue": "test", "timeout_seconds": 0, "history_page_size": 1}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// The run's whole history.
async fn history(app: &Router, workflow: &Value, run: &Value) -> Vec<Value> {
    let (mut events, mut token) = (Vec::new(), String::new());
    loop {
        let (status, body) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/history?page_size=1000{token}",
            workflow.as_str().unwrap(), run.as_str().unwrap()), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        events.extend(body["events"].as_array().unwrap().iter().cloned());
        match body["next_page_token"].as_str() {
            Some(next) => token = format!("&next_page_token={next}"),
            None => return events,
        }
    }
}

/// Gives the run side effects until its history has `total` events.
pub(super) async fn fill(app: &Router, database: &TestDatabase, workflow: &Value, run: &Value, total: usize) {
    let run_id = run.as_str().unwrap();
    let mut left = total - history(app, workflow, run).await.len();
    while left > 0 {
        let batch = left.min(995);
        let values = (1..=batch).map(|offset| format!("('{}-{left}-{offset}','{run_id}',(SELECT last_history_sequence FROM workflow_runs WHERE id='{run_id}')+{offset},'SideEffectRecorded','{{}}',(SELECT last_progress_at FROM workflow_runs WHERE id='{run_id}'))", &run_id[16..]))
            .collect::<Vec<_>>().join(",");
        database.execute(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,recorded_at) VALUES {values}"))).await;
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET last_history_sequence=last_history_sequence+{batch} WHERE id='{run_id}'"))).await;
        left -= batch;
    }
}

/// A run with `total` events that waits for a timer.
async fn waiting(app: &Router, database: &TestDatabase, workflow: &str, total: usize) -> Value {
    let run = start(app, workflow).await;
    let task = poll(app, "workflow").await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    finish(app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    fill(app, database, &run["workflow_id"], &run["run_id"], total).await;
    run
}

async fn cancel(app: &Router, workflow: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), body).await
}

async fn described(app: &Router, workflow: &Value) -> Value {
    request(app, "GET", &format!("/api/workflows/{}", workflow.as_str().unwrap()), Value::Null).await.1
}

async fn closed(app: &Router, workflow: &Value) -> Value {
    for _ in 0..300 {
        let run = described(app, workflow).await;
        if !matches!(run["status"].as_str(), Some("pending" | "running" | "waiting")) {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{workflow} is still open: {}", described(app, workflow).await);
}

#[tokio::test]
async fn a_cancel_cleans_up_below_the_limit_and_closes_at_once_above_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;

    let run = waiting(&app, &database, "room", 9_990).await;
    let (status, body) = cancel(&app, "room", json!({"reason": "customer"})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::ACCEPTED, &json!("cancellation_requested")), "{body}");
    let task = poll(&app, "workflow").await;
    let (status, delivered) = deliver(&app, &task, &task["cancellation_request"], 1, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    let events = history(&app, &run["workflow_id"], &run["run_id"]).await;
    let last = events.last().unwrap();
    assert_eq!((&last["event_type"], &last["payload"]["cancellation_cleanup"]["outcome"]), (&json!("WorkflowCancelled"), &json!("completed")), "{last}");

    // 10,000 is the last length with room, and the request is an event too.
    for (total, reason, message) in [(10_000, None, format!("Workflow cancelled: {NO_ROOM}")),
        (10_010, Some("customer"), format!("Workflow cancelled: customer ({NO_ROOM})"))]
    {
        let workflow = format!("full-{total}");
        let run = waiting(&app, &database, &workflow, total).await;
        let (status, body) = cancel(&app, &workflow, json!({"reason": reason})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!((&body["outcome"], &body["run_status"], &body["duplicate"], &body["cancellation_request"], &body["message"]),
            (&json!("cancelled"), &json!("cancelled"), &json!(false), &Value::Null, &json!(NO_ROOM)), "{body}");
        let closed = described(&app, &run["workflow_id"]).await;
        assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cancelled")), "{closed}");
        let events = history(&app, &run["workflow_id"], &run["run_id"]).await;
        let kinds = events[total..].iter().map(|event| event["event_type"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(kinds, ["CooperativeCancellationRequested", "TimerCancelled", "WorkflowCancelled"]);
        let last = &events.last().unwrap()["payload"];
        assert_eq!((&last["message"], &last["cancellation_cleanup"]["outcome"]), (&json!(message), &json!("not_delivered")), "{last}");
        assert!(poll(&app, "workflow").await.is_null());
        // The run keeps the request, as every cancelled run does.
        let (status, again) = cancel(&app, &workflow, json!({})).await;
        assert_eq!((status, &again["duplicate"], &again["run_status"]), (StatusCode::OK, &json!(true), &json!("cancelled")), "{again}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cleanup_that_crosses_the_limit_closes_when_its_time_is_over() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = waiting(&app, &database, "crossing", 9_990).await;
    let (status, body) = cancel(&app, "crossing", json!({"cleanup_timeout_seconds": 600})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = poll(&app, "workflow").await;
    let (status, delivered) = deliver(&app, &task, &task["cancellation_request"], 1, "timer").await;
    assert_eq!(status, StatusCode::OK, "{delivered}");
    let mut commands = vec![json!({"type": "record_side_effect", "result": envelope(Payload::Null)}); 20];
    commands.push(json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}));
    finish(&app, &task, json!(commands)).await;
    let activity = poll(&app, "activity").await;
    let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": activity["activity_attempt_id"], "lease_owner": activity["lease_owner"], "result": envelope(Payload::Null)}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The cleanup can't go on from here.
    let task = poll(&app, "workflow").await;
    let (status, refused) = complete(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("cancellation_inventory_exceeds_budget")), "{refused}");
    database.execute("UPDATE workflow_runs SET cancellation_deadline_at='2000-01-01 00:00:00'").await;
    let closed = closed(&app, &run["workflow_id"]).await;
    assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cleanup_timed_out")), "{closed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_parent_does_not_wait_for_a_child_without_room_for_a_cleanup() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for (total, by_policy) in [(9_990, false), (10_010, false), (9_990, true), (10_010, true)] {
        let workflow = format!("parent-{total}-{by_policy}");
        let parent = start(&app, &workflow).await;
        let task = poll(&app, "workflow").await;
        finish(&app, &task, json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "test",
            "arguments": envelope(Payload::Array(vec![])), "parent_close_policy": "request_cancellation",
            "cancellation_policy": "wait_cancellation_completed"}])).await;
        let child = poll(&app, "workflow").await;
        assert_eq!(child["workflow_type"], "child", "{child}");
        finish(&app, &child, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
        fill(&app, &database, &child["workflow_id"], &child["run_id"], total).await;
        if by_policy {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            let (status, body) = cancel(&app, &workflow, json!({"cleanup_timeout_seconds": 60})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let task = poll(&app, "workflow").await;
            assert_eq!(task["run_id"], parent["run_id"], "{task}");
            let (status, delivered) = deliver(&app, &task, &task["cancellation_request"], 1, "child").await;
            assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(total > 10_000)), "{total}: {delivered}");
            let events = history(&app, &parent["workflow_id"], &parent["run_id"]).await;
            let count = |kind: &str| events.iter().filter(|event| event["event_type"] == kind).count();
            // As with a child that ended before the delivery.
            assert_eq!((count("ChildCancellationRequested"), count("ChildCancellationResolved"), count("ChildRunCancelled")),
                if total > 10_000 { (0, 1, 1) } else { (1, 0, 0) }, "{total}");
            if total > 10_000 {
                finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
                assert_eq!(described(&app, &parent["workflow_id"]).await["status"], "cancelled");
            }
        }
        let run = described(&app, &child["workflow_id"]).await;
        if total > 10_000 {
            assert_eq!((&run["status"], &run["closed_reason"]), (&json!("cancelled"), &json!("cancelled")), "{run}");
            let events = history(&app, &child["workflow_id"], &child["run_id"]).await;
            let message = events.last().unwrap()["payload"]["message"].as_str().unwrap().to_owned();
            assert!(message.contains(NO_ROOM), "{message}");
        } else {
            assert!(run["cancellation_request"].is_object(), "{run}");
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/terminate", child["workflow_id"].as_str().unwrap()), json!({})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({})).await;
        }
    }
    runtime.close().await;
    database.remove().await;
}
