//! Server #1811: an update is recorded at the wait its worker saw. An update
//! completed after that wait resolved is not recorded; its task is delivered
//! again after the workflow task of the resolution. An update task is not
//! delivered ahead of that workflow task, and in turn mode an update task
//! never keeps the turn that workflow task needs.
use super::*;

async fn update(app: &Router, workflow: &str, value: i64) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/update/set"),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(value)])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body
}

fn complete_update(update_id: &Value, value: i64) -> Value {
    json!([{"type":"complete_update","update_id":update_id,"result":envelope(Payload::Long(value))}])
}

async fn history(app: &Router, started: &Value) -> Vec<(i64, String)> {
    run_history(app, &started["workflow_id"], &started["run_id"]).await.as_array().unwrap().iter()
        .map(|event| (event["sequence"].as_i64().unwrap(), event["event_type"].as_str().unwrap().to_owned()))
        .collect()
}

fn sequence_of(history: &[(i64, String)], kind: &str) -> Option<i64> {
    history.iter().find(|(_, event)| event == kind).map(|(sequence, _)| *sequence)
}

/// Fires the run's pending timer now, as the scheduler does when it is due.
async fn fire_timer(database: &TestDatabase, app: &Router, started: &Value) {
    database.execute("UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00' WHERE status='pending'").await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while sequence_of(&history(app, started).await, "TimerFired").is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the timer fires");
}

/// Starts a run that sleeps on a long timer.
async fn sleeping_run(app: &Router, workflow: &str) -> Value {
    update_worker(app, "update-worker").await;
    let started = start(app, workflow).await;
    let first = poll(app, "update-worker", "workflow").await;
    let (status, body) = finish_task(app, &first, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    started
}

/// The claim's history, as event types.
fn claimed_events(task: &Value) -> Vec<String> {
    task["history_events"].as_array().unwrap().iter()
        .map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

/// After the refusal, the timer's workflow task runs first and the update
/// follows it, against history that has the fired timer, and is recorded
/// after it.
async fn wake_then_update(app: &Router, started: &Value, update_id: &Value) {
    let resumed = poll(app, "update-worker", "workflow").await;
    assert_eq!(resumed["resume_source_kind"], "timer", "{resumed}");
    // The update waits while the timer's task is leased.
    assert_eq!(poll(app, "update-worker", "workflow").await, Value::Null);
    let (status, body) = finish_task(app, &resumed, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let again = poll(app, "update-worker", "workflow").await;
    assert_eq!(&again["workflow_update_id"], update_id, "{again}");
    assert!(claimed_events(&again).contains(&"TimerFired".to_owned()), "{again}");
    let (status, body) = finish_task(app, &again, complete_update(update_id, 5)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history(app, started).await;
    let fired = sequence_of(&history, "TimerFired").unwrap();
    let opened = sequence_of(&history, "SignalWaitOpened").unwrap();
    let applied = sequence_of(&history, "UpdateApplied").unwrap();
    assert!(fired < opened && opened < applied, "{history:?}");
}

#[tokio::test]
async fn an_update_completed_after_its_wait_resolved_is_delivered_again_after_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "update-behind-timer").await;
    let accepted = update(&app, "update-behind-timer", 5).await;
    let update_id = &accepted["update_id"];
    // The update task is leased at the open timer wait.
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(&leased["workflow_update_id"], update_id, "{leased}");
    assert!(!claimed_events(&leased).contains(&"TimerFired".to_owned()), "{leased}");
    // The timer fires before the worker reports the update.
    fire_timer(&database, &app, &started).await;
    let (status, refused) = finish_task(&app, &leased, complete_update(update_id, 5)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "update_queued_behind_wake", "{refused}");
    assert_eq!((&refused["recorded"], &refused["task_status"]), (&json!(false), &json!("ready")), "{refused}");
    let history_after = history(&app, &started).await;
    assert_eq!(refused["resolved_sequence"], json!(sequence_of(&history_after, "TimerFired").unwrap()));
    assert!(sequence_of(&history_after, "UpdateApplied").is_none(), "{history_after:?}");
    // The same report again is refused the same way, by the lost lease.
    let (status, repeated) = finish_task(&app, &leased, complete_update(update_id, 5)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{repeated}");
    wake_then_update(&app, &started, update_id).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_update_is_not_delivered_ahead_of_the_workflow_task_of_a_fired_timer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "update-after-timer").await;
    // The update's task is ready before the timer fires, so it is the
    // older candidate.
    let accepted = update(&app, "update-after-timer", 5).await;
    fire_timer(&database, &app, &started).await;
    wake_then_update(&app, &started, &accepted["update_id"]).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_update_task_still_delivers_its_update_after_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "failed-update-behind-timer").await;
    let accepted = update(&app, "failed-update-behind-timer", 5).await;
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(leased["workflow_update_id"], accepted["update_id"], "{leased}");
    fire_timer(&database, &app, &started).await;
    let (status, failed) = fail_update_task(&app, &leased).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let resumed = poll(&app, "update-worker", "workflow").await;
    assert_eq!(resumed["resume_source_kind"], "timer", "{resumed}");
    let (status, body) = finish_task(&app, &resumed, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let again = poll_with_timeout(&app, "update-worker", "workflow", 5).await;
    assert_eq!(again["workflow_update_id"], accepted["update_id"], "{again}");
    let (status, body) = finish_task(&app, &again, complete_update(&accepted["update_id"], 5)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

/// Go's refusal of an update claim it cannot apply at an open wait.
async fn fail_update_task(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"GoWorkflowTaskFailure","message":"Go workflow task failed",
                "stack_trace":"workflow update requires a recorded open durable wait"}})).await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn with_turns_a_refused_update_closes_its_turn_for_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "turn-update-behind-timer").await;
    let accepted = update(&app, "turn-update-behind-timer", 5).await;
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(leased["workflow_update_id"], accepted["update_id"], "{leased}");
    assert!(leased["workflow_task_turn"]["turn_sequence"].is_number(), "{leased}");
    fire_timer(&database, &app, &started).await;
    let (status, refused) = finish_task(&app, &leased, complete_update(&accepted["update_id"], 5)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "update_queued_behind_wake", "{refused}");
    wake_then_update(&app, &started, &accepted["update_id"]).await;
    runtime.close().await;
    database.remove().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn with_turns_a_failed_update_task_closes_its_turn_for_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "turn-failed-update").await;
    let accepted = update(&app, "turn-failed-update", 5).await;
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(leased["workflow_update_id"], accepted["update_id"], "{leased}");
    let turn = leased["workflow_task_turn"]["turn_sequence"].as_i64().expect("a tracked claim");
    fire_timer(&database, &app, &started).await;
    let (status, failed) = fail_update_task(&app, &leased).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    // The timer's task takes the next turn; the update follows it.
    let resumed = poll(&app, "update-worker", "workflow").await;
    assert_eq!(resumed["resume_source_kind"], "timer", "{resumed}");
    assert_eq!(resumed["workflow_task_turn"]["turn_sequence"], json!(turn + 1), "{resumed}");
    assert_eq!(poll(&app, "update-worker", "workflow").await, Value::Null);
    let (status, body) = finish_task(&app, &resumed, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let again = poll_with_timeout(&app, "update-worker", "workflow", 5).await;
    assert_eq!(again["workflow_update_id"], accepted["update_id"], "{again}");
    assert!(claimed_events(&again).contains(&"TimerFired".to_owned()), "{again}");
    let (status, body) = finish_task(&app, &again, complete_update(&accepted["update_id"], 5)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}
