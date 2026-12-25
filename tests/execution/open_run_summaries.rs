use super::*;

/// The steps a run can wait for, each with the state its summary shows. A
/// name in brackets is a step that has finished before.
const WAITS: &[(&str, &str)] = &[
    ("signal", "waiting_for_signal"),
    ("condition", "waiting_for_condition"),
    ("timer", "timer_scheduled"),
    ("activity", "activity_task_ready"),
    ("child", "waiting_for_child"),
    ("(child) signal", "waiting_for_signal"),
    ("(child) condition", "waiting_for_condition"),
    ("(child) timer", "timer_scheduled"),
    ("(child) activity", "activity_task_ready"),
    ("(child) child", "waiting_for_child"),
    ("(failed child) condition", "waiting_for_condition"),
    ("(activity) timer", "timer_scheduled"),
    ("(activity) condition", "waiting_for_condition"),
];

fn empty() -> Value {
    envelope(Payload::Array(vec![]))
}

fn command(step: &str) -> Value {
    match step {
        "signal" => json!({"type":"open_signal_wait","signal_name":"go"}),
        "condition" => json!({"type":"open_condition_wait","condition_key":"ready"}),
        "timer" => json!({"type":"start_timer","delay_seconds":600}),
        "activity" => json!({"type":"schedule_activity","activity_type":"act","arguments":empty()}),
        _ => json!({"type":"start_child_workflow","workflow_type":"kid","arguments":empty()}),
    }
}

async fn setup(build: Option<&str>) -> (TestDatabase, Runtime, Router) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    runtime.set_maintenance_repair(false);
    let app = router(runtime.clone());
    for (worker, queue, types) in [("worker", "test", json!(["echo"])), ("kids", "test", json!(["kid"]))] {
        let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":queue,"runtime":"php",
            "build_id":build,"supported_workflow_types":types,"supported_activity_types":["act"]})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    (database, runtime, app)
}

async fn turn(app: &Router, commands: Value) {
    let task = poll(app, "worker", "workflow").await;
    let (status, body) = finish_task(app, &task, commands).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Ends the open child or activity, which wakes the run.
async fn finish_step(app: &Router, step: &str) {
    if step == "activity" {
        let task = poll(app, "worker", "activity").await;
        let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":task["lease_owner"],"result":envelope(Payload::Long(1))})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        return;
    }
    let task = poll(app, "kids", "workflow").await;
    let end = if step == "child" {
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])
    } else {
        json!([{"type":"fail_workflow","message":"no","exception_type":"Failed"}])
    };
    let (status, body) = finish_task(app, &task, end).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn observe(app: &Router, run: &Value) -> Value {
    let path = format!("/api/workflows/{}/runs/{}/observation", run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
    let (status, body) = request(app, "GET", &path, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Server #2129: a run had no summary when its worker had a build ID, or when
/// it waited for something after a finished child. The Server then reported a
/// health warning although nothing was wrong.
#[tokio::test]
async fn every_waiting_run_has_a_summary_and_no_warning() {
    for build in [None, Some("v1")] {
        for (steps, state) in WAITS {
            let (database, runtime, app) = setup(build).await;
            let run = start(&app, "waits").await;
            let (before, step) = match steps.strip_prefix('(').and_then(|rest| rest.split_once(") ")) {
                Some((before, step)) => (Some(before), step),
                None => (None, *steps),
            };
            if let Some(before) = before {
                turn(&app, json!([command(before)])).await;
                finish_step(&app, before).await;
            }
            turn(&app, json!([command(step)])).await;
            if async_run_summary() {
                let _ = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
            }
            let seen = observe(&app, &run).await;
            assert_eq!(seen["liveness_state"], *state, "{steps}, build {build:?}: {seen}");
            let (_, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
            assert_eq!(report["repaired_missing_tasks"], 0, "{steps}, build {build:?}: {report}");
            let (_, health) = request(&app, "GET", "/api/system/health", json!(null)).await;
            let checks = health["health"]["checks"].as_array().unwrap_or_else(|| panic!("{health}"));
            for name in ["run_summary_projection", "selected_run_projections", "durable_resume_paths"] {
                let check = checks.iter().find(|check| check["name"] == name).unwrap();
                assert_eq!(check["status"], "ok", "{steps}, build {build:?}: {check}");
            }
            runtime.close().await;
            database.remove().await;
        }
    }
}

/// Server #2129: the repair pass finds a run without a task from its summary,
/// so it found none that had a build ID.
#[tokio::test]
async fn a_run_without_any_task_is_repaired() {
    for build in [None, Some("v1")] {
        for case in ["start", "activity", "signal", "timer", "after an activity", "after a child", "after a failed child"] {
            let (database, runtime, app) = setup(build).await;
            let run = start(&app, "lost").await;
            match case {
                "start" => {}
                "after an activity" | "after a child" | "after a failed child" => {
                    let step = case.trim_start_matches("after a").trim_start_matches('n').trim();
                    turn(&app, json!([command(step)])).await;
                    finish_step(&app, step).await;
                }
                step => turn(&app, json!([command(step)])).await,
            }
            if case == "signal" {
                assert!(request(&app, "POST", "/api/workflows/lost/signal/go", json!({"input": empty()})).await.0.is_success());
            }
            let id = run["run_id"].as_str().unwrap();
            database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM workflow_tasks WHERE workflow_run_id='{id}' AND status IN ('ready','leased')"))).await;
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_run_summaries SET liveness_state='repair_needed',repair_blocked_reason=NULL,next_task_id=NULL WHERE id='{id}'"))).await;
            let (_, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
            assert_eq!(report["repaired_missing_tasks"], 1, "{case}, build {build:?}: {report}");
            let kind = match case {
                "activity" => "activity",
                "timer" => "timer",
                _ => "workflow",
            };
            assert_eq!(observe(&app, &run).await["next_task"]["type"].as_str().unwrap_or(kind), kind, "{case}, build {build:?}");
            if kind != "timer" {
                assert!(poll(&app, "worker", kind).await.is_object(), "{case}, build {build:?}");
            }
            runtime.close().await;
            database.remove().await;
        }
    }
}

fn note() -> Value {
    json!([{"type":"record_side_effect","result":envelope(Payload::Long(1))}])
}

/// The next task records nothing.
async fn nothing(app: &Router) {
    let task = poll(app, "worker", "workflow").await;
    still_waiting(app, &task).await;
}

/// The tasks that the repair pass creates for runs without one.
async fn pass(app: &Router) -> Value {
    request(app, "POST", "/api/system/repair/pass", json!({})).await.1["repaired_missing_tasks"].clone()
}

/// Nothing is open, and that's no fault.
async fn assert_waits_for_unknown(app: &Router, run: &Value) {
    assert_eq!(pass(app).await, 0);
    let seen = observe(app, run).await;
    assert_eq!((&seen["liveness_state"], &seen["repair_blocked_reason"]), (&json!("waiting_for_unknown"), &json!(null)), "{seen}");
    let (_, health) = request(app, "GET", "/api/system/health", json!(null)).await;
    let check = health["health"]["checks"].as_array().unwrap().iter().find(|check| check["name"] == "durable_resume_paths").unwrap().clone();
    assert_eq!(check["status"], "ok", "{check}");
}

/// Server #2225: a task that recorded something and left nothing open is
/// followed by another one at once, until one records nothing.
#[tokio::test]
async fn a_task_that_leaves_nothing_open_is_followed_at_once_while_tasks_record_something() {
    let (database, runtime, app) = setup(None).await;
    // The workflow has a handler for the signal.
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "goes-on").await;
    for _ in 0..3 {
        turn(&app, note()).await;
    }
    nothing(&app).await;
    assert!(poll(&app, "worker", "workflow").await.is_null());
    assert_waits_for_unknown(&app, &run).await;

    // A signal still wakes it. Its task records something, so another one
    // follows, and that one opens a wait.
    assert!(request(&app, "POST", "/api/workflows/goes-on/signal/go", json!({"input": empty()})).await.0.is_success());
    turn(&app, note()).await;
    turn(&app, json!([command("condition")])).await;
    assert!(poll(&app, "worker", "workflow").await.is_null());
    assert_eq!(observe(&app, &run).await["liveness_state"], "waiting_for_condition");
    runtime.close().await;
    database.remove().await;
}

/// A wait that the Server can see costs no other task, whatever else a task
/// records.
#[tokio::test]
async fn an_open_wait_costs_no_further_task() {
    for wait in ["signal", "condition", "timer", "activity", "child"] {
        let (database, runtime, app) = setup(None).await;
        start(&app, "waits").await;
        turn(&app, json!([command("activity"), command(wait)])).await;
        finish_step(&app, "activity").await;
        turn(&app, note()).await;
        assert!(poll(&app, "worker", "workflow").await.is_null(), "{wait}");
        let tasks = task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.task_type='workflow' AND r.workflow_type='echo'").await;
        assert_eq!(tasks, 2, "{wait}");
        runtime.close().await;
        database.remove().await;
    }
}

/// A repair that changes nothing isn't repeated by the pass.
#[tokio::test]
async fn a_run_that_waits_for_nothing_is_repaired_once() {
    let (database, runtime, app) = setup(None).await;
    let run = start(&app, "nothing").await;
    nothing(&app).await;
    assert_eq!(observe(&app, &run).await["liveness_state"], "repair_needed");
    assert_eq!(pass(&app).await, 1);
    nothing(&app).await;
    assert_waits_for_unknown(&app, &run).await;
    let (status, repaired) = request(&app, "POST", "/api/workflows/nothing/repair", json!({})).await;
    assert_eq!((status, &repaired["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{repaired}");
    runtime.close().await;
    database.remove().await;
}

/// A task that waited too long for its worker, or whose worker was lost, counts
/// as repaired. It isn't the repair of a run that waits for nothing.
#[tokio::test]
async fn a_task_that_was_offered_again_is_not_the_repair_of_an_idle_run() {
    let (database, runtime, app) = setup(None).await;
    let run = start(&app, "offered-again").await;
    database.execute("UPDATE workflow_tasks SET repair_count=1 WHERE status='ready' AND task_type='workflow'").await;
    nothing(&app).await;
    assert_eq!(pass(&app).await, 1, "{}", observe(&app, &run).await);
    nothing(&app).await;
    assert_waits_for_unknown(&app, &run).await;
    runtime.close().await;
    database.remove().await;
}

/// A task that waits for a worker doesn't need a repair, however long it waits.
#[tokio::test]
async fn a_task_that_no_worker_takes_is_no_reason_for_a_repair() {
    let (database, runtime, app) = setup(None).await;
    let run = start(&app, "unclaimed").await;
    let long_ago = "'2020-01-02 03:04:05.000000'";
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET created_at={long_ago},available_at={long_ago},last_dispatched_at={long_ago}"))).await;
    assert!(request(&app, "POST", "/api/workflows/unclaimed/signal/go", json!({"input": empty()})).await.0.is_success());
    let seen = observe(&app, &run).await;
    assert_eq!(seen["liveness_state"], "workflow_task_ready", "{seen}");
    runtime.close().await;
    database.remove().await;
}
