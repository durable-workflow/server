//! Server #2109 and #2111: a run that no worker can replay is tried again by
//! itself, and says for as long that it's blocked, why, and when the next try is.
use super::task_retry::{block, completes_run, hold, repair_worker, rows, unsafe_poll};
use super::*;
use chrono::{DateTime, Duration, Utc};

async fn setup() -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    repair_worker(&app).await;
    (database, runtime, app)
}

pub(super) async fn attention(app: &Router, workflow: &str) -> Value {
    let (status, described) = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    described["task_attention"].clone()
}

fn time(value: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap().with_timezone(&Utc)
}

/// Ends the pause of every blocked run.
pub(super) async fn end_pauses(database: &TestDatabase) {
    database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready' AND blocked_since IS NOT NULL").await;
}

async fn new_process(app: &Router, worker: &str, process: Value) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","capabilities":[],
        "supported_workflow_types":["echo"],"supported_activity_types":[],"process_metrics":process})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_blocked_run_says_why_since_when_and_when_the_next_try_is() {
    let (database, runtime, app) = setup().await;
    start(&app, "blocked").await;
    let mut since = Value::Null;
    for tries in 1..=4_i64 {
        let turn = unsafe_poll(&app, "workflow").await;
        assert_eq!(turn["workflow_task_attempt"], tries, "{turn}");
        block(&app, &turn).await;
        let shown = attention(&app, "blocked").await;
        assert_eq!((&shown["reason"], &shown["consecutive"], &shown["workflow_task_id"]),
            (&json!("workflow_replay_blocked"), &json!(tries), &turn["task_id"]), "{shown}");
        assert!(shown["message"].as_str().unwrap().contains("condition_wait_key_mismatch"), "{shown}");
        assert_eq!(shown["failure_type"], "NonDeterministicReplayError", "{shown}");
        assert!(shown["next_step"].as_str().unwrap().contains("Run a worker"), "{shown}");
        // A second after the first try, then two, four and eight, and up to a
        // quarter more.
        let pause = time(&shown["next_try_at"]) - Utc::now();
        assert!(pause <= Duration::milliseconds(1_250 << (tries - 1)), "try {tries}: {pause}");
        if tries == 1 {
            since = shown["blocked_since"].clone();
        }
        assert_eq!(shown["blocked_since"], since, "since the first failure");
        for selected in ["true", "false"] {
            let (status, list) = request(&app, "GET", &format!("/api/workflows?task_attention={selected}"), Value::Null).await;
            assert_eq!((status, list["workflows"].as_array().unwrap().len()), (StatusCode::OK, usize::from(selected == "true")), "{list}");
            if selected == "true" {
                assert_eq!(list["workflows"][0]["task_attention"], shown);
            }
        }
        end_pauses(&database).await;
    }
    // While a worker tries, there's no next try to name.
    let turn = unsafe_poll(&app, "workflow").await;
    let shown = attention(&app, "blocked").await;
    assert_eq!((&shown["reason"], &shown["next_try_at"]), (&json!("workflow_replay_blocked"), &Value::Null), "{shown}");
    let finished = finish_task(&app, &turn, completes_run()).await;
    assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
    assert_eq!(attention(&app, "blocked").await, Value::Null);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks").await, 1, "every try used the same task");
    runtime.close().await;
    database.remove().await;
}

// The code can replay the run again, but fails for another reason: the run
// isn't blocked any more.
#[tokio::test]
async fn another_failure_ends_the_block() {
    let (database, runtime, app) = setup().await;
    start(&app, "blocked").await;
    block(&app, &unsafe_poll(&app, "workflow").await).await;
    end_pauses(&database).await;
    let turn = unsafe_poll(&app, "workflow").await;
    let failed = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", turn["task_id"].as_str().unwrap()),
        json!({"lease_owner":turn["lease_owner"],"workflow_task_attempt":turn["workflow_task_attempt"],
            "failure":{"type":"RuntimeException","message":"temporary"}})).await;
    assert_eq!((failed.0, &failed.1["next_task_id"]), (StatusCode::OK, &turn["task_id"]), "{}", failed.1);
    assert_eq!(attention(&app, "blocked").await, Value::Null);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE status='ready' AND blocked_since IS NULL AND last_error='temporary'").await, 1);
    runtime.close().await;
    database.remove().await;
}

// After a rollback nobody has to repair anything: the new worker process
// brings every blocked run of its queue forward, spread over a minute.
#[tokio::test]
async fn a_rollback_frees_every_blocked_run() {
    const RUNS: usize = 40;
    let (database, runtime, app) = setup().await;
    for run in 0..RUNS {
        start(&app, &format!("blocked-{run}")).await;
    }
    for _ in 0..RUNS {
        block(&app, &unsafe_poll(&app, "workflow").await).await;
    }
    hold(&database).await;
    new_process(&app, "rolled-back", json!({"host":"a","process_id":2,"process_started_at":"2026-12-23T00:00:00Z"})).await;
    let mut tries = std::collections::BTreeSet::new();
    for run in 0..RUNS {
        let next = time(&attention(&app, &format!("blocked-{run}")).await["next_try_at"]);
        assert!(next <= Utc::now() + Duration::minutes(2), "{next}");
        tries.insert(next.timestamp());
    }
    assert!(tries.len() > 1, "not all in the same second: {tries:?}");
    end_pauses(&database).await;
    for _ in 0..RUNS {
        let turn = unsafe_poll(&app, "workflow").await;
        assert_eq!(finish_task(&app, &turn, completes_run()).await.0, StatusCode::OK);
    }
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status='completed'").await, RUNS as i64);
    runtime.close().await;
    database.remove().await;
}

// A worker that restarts all the time doesn't make the Server try its blocked
// runs all the time, and one that only registers again changes nothing.
#[tokio::test]
async fn restarting_workers_try_a_blocked_run_at_most_once_a_minute() {
    let (database, runtime, app) = setup().await;
    let first = json!({"host":"a","process_id":1,"process_started_at":"2026-12-23T00:00:00Z"});
    new_process(&app, "restarts", first.clone()).await;
    start(&app, "blocked").await;
    block(&app, &unsafe_poll(&app, "workflow").await).await;
    hold(&database).await;
    let held = attention(&app, "blocked").await["next_try_at"].clone();
    new_process(&app, "restarts", first).await;
    assert_eq!(attention(&app, "blocked").await["next_try_at"], held, "the same process");
    let mut shortened = Value::Null;
    for process in 2..6 {
        new_process(&app, "restarts", json!({"host":"a","process_id":process,"process_started_at":"2026-12-23T00:00:00Z"})).await;
        let shown = attention(&app, "blocked").await;
        let pause = time(&shown["next_try_at"]) - time(&shown["blocked_since"]);
        assert!(pause >= Duration::seconds(59) && pause < Duration::minutes(3), "{pause}");
        if process > 2 {
            assert_eq!(shown["next_try_at"], shortened, "a restart doesn't move the try again");
        }
        shortened = shown["next_try_at"].clone();
    }
    assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
    runtime.close().await;
    database.remove().await;
}

// Two builds share a queue during a rollout: the old one frees what the new
// one can't replay, without anybody's help.
#[tokio::test]
async fn an_old_worker_beside_a_new_one_goes_on_with_a_blocked_run() {
    let (database, runtime, app) = setup().await;
    register(&app, "old-build", json!(["echo"]), json!([])).await;
    start(&app, "blocked").await;
    let turn = unsafe_poll(&app, "workflow").await;
    block(&app, &turn).await;
    let next = poll_with_timeout(&app, "old-build", "workflow", 5).await;
    assert_eq!((&next["task_id"], &next["workflow_task_attempt"]), (&turn["task_id"], &json!(2)), "{next}");
    assert_eq!(finish_task(&app, &next, completes_run()).await.0, StatusCode::OK);
    assert_eq!(attention(&app, "blocked").await, Value::Null);
    runtime.close().await;
    database.remove().await;
}

// Server #2044: signals and updates arriving while a run is replay-blocked are
// kept without shortening the blocked pause or creating a second workflow task.
// A still-broken worker leaves the run blocked; once a fixed worker takes the
// next try, both the signal and update are delivered and the run completes.
#[tokio::test]
async fn signals_and_updates_on_a_blocked_run_wait_for_the_next_try_and_deliver_once_fixed() {
    let (database, runtime, app) = setup().await;
    let started = start(&app, "blocked-messages").await;
    let first = unsafe_poll(&app, "workflow").await;
    block(&app, &first).await;
    hold(&database).await;
    let held_try = attention(&app, "blocked-messages").await["next_try_at"].clone();

    let (sig_status, sig_body) = request(
        &app,
        "POST",
        "/api/workflows/blocked-messages/signal/finish",
        json!({"input": envelope(Payload::Array(vec![Payload::Long(7)]))}),
    )
    .await;
    assert_eq!(sig_status, StatusCode::ACCEPTED, "{sig_body}");

    let (upd_status, upd_body) = request(
        &app,
        "POST",
        "/api/workflows/blocked-messages/update/set",
        json!({"input": envelope(Payload::Array(vec![Payload::Long(9)])), "wait_for": "accepted"}),
    )
    .await;
    assert_eq!(upd_status, StatusCode::ACCEPTED, "{upd_body}");
    let update_id = upd_body["update_id"].as_str().unwrap().to_owned();

    // Neither message shortens the blocked pause or creates a second workflow task.
    assert_eq!(attention(&app, "blocked-messages").await["next_try_at"], held_try);
    assert_eq!(unsafe_poll(&app, "workflow").await, Value::Null);
    assert_eq!(
        rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow'").await,
        1
    );

    // If the worker is still broken on the next try, the run stays blocked.
    end_pauses(&database).await;
    let second = unsafe_poll(&app, "workflow").await;
    assert_eq!(second["task_id"], first["task_id"], "{second}");
    block(&app, &second).await;
    let still_blocked = attention(&app, "blocked-messages").await;
    assert_eq!(
        (&still_blocked["reason"], &still_blocked["consecutive"]),
        (&json!("workflow_replay_blocked"), &json!(2)),
        "{still_blocked}"
    );

    // Once a fixed worker runs on the next try, the signal and update are both
    // present in history, the update completes, and task_attention clears.
    end_pauses(&database).await;
    let fixed = unsafe_poll(&app, "workflow").await;
    let finished = finish_task(
        &app,
        &fixed,
        json!([
            {"type": "complete_update", "update_id": update_id, "result": envelope(Payload::Long(9))},
            {"type": "complete_workflow", "result": envelope(Payload::Long(16))},
        ]),
    )
    .await;
    assert_eq!((finished.0, &finished.1["run_status"]), (StatusCode::OK, &json!("completed")), "{}", finished.1);
    assert_eq!(attention(&app, "blocked-messages").await, Value::Null);

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let types: Vec<_> = history
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event_type"].as_str().unwrap())
        .collect();
    assert!(types.contains(&"SignalApplied"), "history should apply queued signal: {types:?}");
    assert!(types.contains(&"UpdateApplied"), "history should apply queued update: {types:?}");
    assert!(types.contains(&"UpdateCompleted"), "history should complete queued update: {types:?}");

    runtime.close().await;
    database.remove().await;
}
