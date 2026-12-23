//! An update beside the end of the wait that the workflow is in. The history
//! says which came first, and a task that holds both answers the update and
//! goes on.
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

/// The next task holds the fired timer and the update. The worker answers it
/// and goes on.
async fn answers_and_goes_on(app: &Router, started: &Value, update_id: &Value) {
    let task = poll_with_timeout(app, "update-worker", "workflow", 5).await;
    assert_eq!(&applied_update(&task), update_id, "{task}");
    assert!(claimed_events(&task).contains(&"TimerFired".to_owned()), "{task}");
    // One worker runs the workflow at a time.
    assert_eq!(poll(app, "update-worker", "workflow").await, Value::Null);
    let mut commands = complete_update(update_id, 5);
    commands.as_array_mut().unwrap().push(json!({"type":"open_signal_wait","signal_name":"finish"}));
    let (status, body) = finish_task(app, &task, commands).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history(app, started).await;
    let count = |kind: &str| history.iter().filter(|(_, event)| event == kind).count();
    assert_eq!((count("UpdateApplied"), count("UpdateCompleted"), count("SignalWaitOpened")), (1, 1, 1), "{history:?}");
}

#[tokio::test]
async fn an_update_answered_after_its_wait_ended_is_recorded_before_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "update-behind-timer").await;
    let accepted = update(&app, "update-behind-timer", 5).await;
    let update_id = &accepted["update_id"];
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(&applied_update(&leased), update_id, "{leased}");
    assert!(!claimed_events(&leased).contains(&"TimerFired".to_owned()), "{leased}");
    // The timer fires before the worker answers.
    fire_timer(&database, &app, &started).await;
    let (status, body) = finish_task(&app, &leased, complete_update(update_id, 5)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "update-worker", "workflow").await;
    assert_eq!(resumed["resume_source_kind"], "timer", "{resumed}");
    assert!(applied_updates(&resumed).is_empty(), "{resumed}");
    let history = history(&app, &started).await;
    assert!(sequence_of(&history, "UpdateApplied") < sequence_of(&history, "TimerFired"), "{history:?}");
    assert!(sequence_of(&history, "TimerFired") < sequence_of(&history, "UpdateCompleted"), "{history:?}");
    let (status, body) = finish_task(&app, &resumed, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn one_task_holds_a_fired_timer_and_an_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "update-after-timer").await;
    let accepted = update(&app, "update-after-timer", 5).await;
    fire_timer(&database, &app, &started).await;
    answers_and_goes_on(&app, &started, &accepted["update_id"]).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_task_with_an_update_is_tried_again_with_the_wake() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "failed-update-behind-timer").await;
    let accepted = update(&app, "failed-update-behind-timer", 5).await;
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_update(&leased), accepted["update_id"], "{leased}");
    fire_timer(&database, &app, &started).await;
    let (status, failed) = fail_update_task(&app, &leased).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    answers_and_goes_on(&app, &started, &accepted["update_id"]).await;
    runtime.close().await;
    database.remove().await;
}

/// The worker reports that the workflow code failed.
async fn fail_update_task(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"message":"a bug"}})).await
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn with_turns_a_failed_task_with_an_update_closes_its_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let started = sleeping_run(&app, "turn-failed-update").await;
    let accepted = update(&app, "turn-failed-update", 5).await;
    let leased = poll(&app, "update-worker", "workflow").await;
    assert_eq!(applied_update(&leased), accepted["update_id"], "{leased}");
    assert!(leased["workflow_task_turn"]["turn_sequence"].is_number(), "{leased}");
    fire_timer(&database, &app, &started).await;
    let (status, failed) = fail_update_task(&app, &leased).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    answers_and_goes_on(&app, &started, &accepted["update_id"]).await;
    runtime.close().await;
    database.remove().await;
}
