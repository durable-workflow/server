//! Server #2109: a signal or an update that arrives before a wait's time
//! limit wins against it, also when no worker runs until after the limit.
use super::task_retry::{block, blocked_tasks, completes_run, event_count, open_tasks, repair, repair_worker, rows, send_message, timed_wait, unsafe_poll, wait_for_event};
use super::*;

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    (database, runtime, app)
}

async fn waiting(app: &Router, workflow: &str, commands: Value) -> Value {
    let started = start(app, workflow).await;
    let opener = unsafe_poll(app, "workflow").await;
    let opened = finish_task(app, &opener, commands).await;
    assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
    started
}

fn occurrence(seconds: i64) -> Value {
    let mut wait = timed_wait(seconds);
    wait["condition_wait_occurrence_id"] = json!("wait:0");
    wait
}

/// A time limit of two seconds is over, and the maintenance loop has looked
/// at it more than once.
async fn past_the_limit() {
    tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
}

async fn events(app: &Router, started: &Value) -> Value {
    run_history(app, &started["workflow_id"], &started["run_id"]).await
}

fn position(history: &Value, kind: &str) -> usize {
    history.as_array().unwrap().iter().position(|event| event["event_type"] == kind)
        .unwrap_or_else(|| panic!("no {kind}: {history}"))
}

fn completes_update(update: &Value) -> Value {
    json!([{"type":"complete_update","update_id":update,"result":envelope(Payload::Null)}])
}

#[tokio::test]
async fn a_signal_in_time_wins_while_no_worker_runs() {
    for wait in [occurrence(2), timed_wait(2), json!({"type":"open_signal_wait","signal_name":"finish","timeout_seconds":2})] {
        let (database, runtime, app) = setup().await;
        let started = waiting(&app, "in-time", json!([wait])).await;
        send_message(&app, "in-time", "signal").await;
        past_the_limit().await;
        assert_eq!(event_count(&events(&app, &started).await, "TimerFired"), 0, "{wait}");
        let turn = unsafe_poll(&app, "workflow").await;
        assert!(turn["workflow_signal_id"].is_string(), "{turn}");
        let finished = finish_task(&app, &turn, completes_run()).await;
        assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
        let history = events(&app, &started).await;
        assert_eq!((event_count(&history, "SignalApplied"), event_count(&history, "TimerFired")), (1, 0), "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

// The signal doesn't satisfy the condition, so the time limit is over at once,
// in the same completion. It neither starts anew nor waits for a next event.
#[tokio::test]
async fn a_signal_that_leaves_the_wait_open_lets_the_time_limit_run_out() {
    let (database, runtime, app) = setup().await;
    let started = waiting(&app, "still-false", json!([occurrence(2)])).await;
    send_message(&app, "still-false", "signal").await;
    past_the_limit().await;
    let turn = unsafe_poll(&app, "workflow").await;
    let reopened = finish_task(&app, &turn, json!([occurrence(2)])).await;
    assert_eq!(reopened.0, StatusCode::OK, "{}", reopened.1);
    let history = events(&app, &started).await;
    assert_eq!(event_count(&history, "TimerFired"), 1, "{history}");
    assert!(position(&history, "SignalApplied") < position(&history, "TimerFired"), "{history}");
    assert_eq!(open_tasks(&app, "still-false").await, 1);
    let turn = unsafe_poll(&app, "workflow").await;
    let finished = finish_task(&app, &turn, completes_run()).await;
    assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
    runtime.close().await;
    database.remove().await;
}

// Before the time limit, a reopened wait keeps its own time as before.
#[tokio::test]
async fn a_reopen_before_the_limit_does_not_fire() {
    let (database, runtime, app) = setup().await;
    let started = waiting(&app, "reopened", json!([occurrence(600)])).await;
    send_message(&app, "reopened", "signal").await;
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(finish_task(&app, &turn, json!([occurrence(600)])).await.0, StatusCode::OK);
    past_due_tick().await;
    assert_eq!(event_count(&events(&app, &started).await, "TimerFired"), 0);
    assert_eq!(open_tasks(&app, "reopened").await, 0);
    runtime.close().await;
    database.remove().await;
}

async fn past_due_tick() {
    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
}

// A message after the time limit never overtakes it, although the maintenance
// loop may not have fired the timer yet.
#[tokio::test]
async fn a_message_after_the_limit_comes_after_the_timer() {
    for consumer in ["signal", "update"] {
        let (database, runtime, app) = setup().await;
        for round in 0..6 {
            let workflow = format!("late-{round}");
            let started = waiting(&app, &workflow, json!([occurrence(1)])).await;
            let history = events(&app, &started).await;
            let due = history.as_array().unwrap().iter().find(|event| event["event_type"] == "TimerScheduled").unwrap()["payload"]["fire_at"]
                .as_str().unwrap().parse::<chrono::DateTime<chrono::Utc>>().unwrap();
            tokio::time::sleep((due - chrono::Utc::now()).to_std().unwrap_or_default() + std::time::Duration::from_millis(5)).await;
            send_message(&app, &workflow, consumer).await;
            let history = events(&app, &started).await;
            let received = position(&history, if consumer == "signal" { "SignalReceived" } else { "UpdateAccepted" });
            assert!(position(&history, "TimerFired") < received, "{consumer}: {history}");
            let turn = unsafe_poll(&app, "workflow").await;
            assert!(turn["workflow_signal_id"].is_null() && turn["workflow_update_id"].is_null(), "{turn}");
            assert_eq!(finish_task(&app, &turn, json!([{"type":"fail_workflow","message":"timed out"}])).await.0, StatusCode::OK);
        }
        runtime.close().await;
        database.remove().await;
    }
}

// The first signal is in time and leaves the condition false. The second one
// is late: the time limit goes before it.
#[tokio::test]
async fn a_late_signal_stays_behind_a_waiting_time_limit() {
    let (database, runtime, app) = setup().await;
    let started = waiting(&app, "both", json!([occurrence(2)])).await;
    send_message(&app, "both", "signal").await;
    past_the_limit().await;
    send_message(&app, "both", "signal").await;
    let turn = unsafe_poll(&app, "workflow").await;
    assert_eq!(finish_task(&app, &turn, json!([occurrence(2)])).await.0, StatusCode::OK);
    let history = events(&app, &started).await;
    assert_eq!((event_count(&history, "TimerFired"), event_count(&history, "SignalApplied")), (1, 1), "{history}");
    let timeout = unsafe_poll(&app, "workflow").await;
    assert!(timeout["task_id"].is_string() && timeout["workflow_signal_id"].is_null(), "{timeout}");
    runtime.close().await;
    database.remove().await;
}

// The update's own task only runs its handler. The workflow evaluates the
// condition on the next turn, and the time limit waits for that turn too. A
// late signal doesn't join it.
#[tokio::test]
async fn an_update_in_time_wins_while_no_worker_runs() {
    for (satisfies, late) in [(true, false), (false, false), (true, true), (false, true)] {
        let (database, runtime, app) = setup().await;
        let started = waiting(&app, "updated", json!([occurrence(2)])).await;
        let update = send_message(&app, "updated", "update").await;
        past_the_limit().await;
        let handler = unsafe_poll(&app, "workflow").await;
        assert_eq!(handler["workflow_update_id"], update, "{handler}");
        assert_eq!(finish_task(&app, &handler, completes_update(&update)).await.0, StatusCode::OK);
        if late {
            send_message(&app, "updated", "signal").await;
        }
        past_due_tick().await;
        let history = events(&app, &started).await;
        assert_eq!((event_count(&history, "UpdateCompleted"), event_count(&history, "TimerFired")), (1, 0), "{history}");
        let turn = unsafe_poll(&app, "workflow").await;
        assert!(turn["task_id"].is_string() && turn["workflow_update_id"].is_null() && turn["workflow_signal_id"].is_null(), "{turn}");
        if satisfies && !late {
            let finished = finish_task(&app, &turn, completes_run()).await;
            assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
            assert_eq!(event_count(&events(&app, &started).await, "TimerFired"), 0);
        } else if !satisfies {
            assert_eq!(finish_task(&app, &turn, json!([occurrence(2)])).await.0, StatusCode::OK);
            let history = events(&app, &started).await;
            assert_eq!((event_count(&history, "TimerFired"), event_count(&history, "SignalApplied")), (1, 0), "{history}");
        }
        runtime.close().await;
        database.remove().await;
    }
}

// The new code can't replay the run. Its blocked task gets one more turn when
// the time limit is over, and a repair still finds the signal in time.
#[tokio::test]
async fn a_signal_in_time_wins_after_the_repair_of_a_blocked_run() {
    for blocked_again in [false, true] {
        let (database, runtime, app) = setup().await;
        let started = waiting(&app, "blocked", json!([occurrence(2)])).await;
        send_message(&app, "blocked", "signal").await;
        let turn = unsafe_poll(&app, "workflow").await;
        block(&app, &turn).await;
        assert_eq!(open_tasks(&app, "blocked").await, 0);
        past_the_limit().await;
        assert_eq!(event_count(&events(&app, &started).await, "TimerFired"), 0);
        let mut turn = unsafe_poll(&app, "workflow").await;
        assert!(turn["workflow_signal_id"].is_string(), "offered once more: {turn}");
        if blocked_again {
            block(&app, &turn).await;
            past_the_limit().await;
            assert!(blocked_tasks(&database, &app, "blocked").await, "only once");
            assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
            let repaired = repair(&app, "blocked").await;
            assert_eq!((repaired.0, &repaired.1["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{}", repaired.1);
            turn = unsafe_poll(&app, "workflow").await;
        }
        let finished = finish_task(&app, &turn, completes_run()).await;
        assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
        let history = events(&app, &started).await;
        assert_eq!((event_count(&history, "SignalApplied"), event_count(&history, "TimerFired")), (1, 0), "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

// Waiting time limits don't take the places of others in a maintenance batch.
#[tokio::test]
async fn waiting_time_limits_do_not_hold_back_others() {
    let (database, runtime, app) = setup().await;
    let other = waiting(&app, "other", json!([occurrence(600)])).await;
    let mut started = Vec::new();
    for run in 0..53 {
        let workflow = format!("waits-{run}");
        started.push(waiting(&app, &workflow, json!([occurrence(600)])).await);
    }
    for run in 0..53 {
        send_message(&app, &format!("waits-{run}"), "signal").await;
    }
    // Every other signal came before the last one, which marks the time limit.
    database.execute("UPDATE workflow_run_timers SET fire_at=(SELECT MAX(received_at) FROM workflow_signal_records) WHERE workflow_run_id<>(SELECT id FROM workflow_runs WHERE workflow_instance_id='other')").await;
    send_message(&app, "waits-0", "signal").await;
    database.execute("UPDATE workflow_run_timers SET fire_at=(SELECT MAX(received_at) FROM workflow_signal_records) WHERE workflow_run_id=(SELECT id FROM workflow_runs WHERE workflow_instance_id='other')").await;
    wait_for_event(&app, &other, "TimerFired").await;
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 52);
    runtime.close().await;
    database.remove().await;
}

// A plain timer in a selection against a signal is a time limit as well.
#[tokio::test]
async fn a_signal_in_time_wins_a_selection_against_a_timer() {
    let (database, runtime, app) = setup().await;
    let started = waiting(&app, "selected", selections::selection_pair(1, "mixed", [
        (json!({"type":"start_timer","delay_seconds":2}), "limit", "timer"),
        (json!({"type":"open_condition_wait","condition_key":"approved","condition_wait_occurrence_id":"wait:0"}), "approval", "condition"),
    ])).await;
    send_message(&app, "selected", "signal").await;
    past_the_limit().await;
    assert_eq!(event_count(&events(&app, &started).await, "TimerFired"), 0);
    let turn = unsafe_poll(&app, "workflow").await;
    assert!(turn["workflow_signal_id"].is_string(), "{turn}");
    let finished = finish_task(&app, &turn, completes_run()).await;
    assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
    let history = events(&app, &started).await;
    let winner = history.as_array().unwrap().iter().find(|event| event["event_type"] == "SelectionResolved").unwrap();
    assert_eq!((&winner["payload"]["member_key"], event_count(&history, "TimerFired")), (&json!("approval"), 0), "{history}");
    runtime.close().await;
    database.remove().await;
}
