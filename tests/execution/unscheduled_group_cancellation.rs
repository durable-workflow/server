//! Server #2050: where cleanup starts after a cancellation delivered at a
//! parallel group that was never scheduled. PHP, Python and Rust replay skips
//! every member, so their first step follows the group's last one. Go's replay
//! takes such a group as one step, and any other runtime keeps that count.
use super::*;

/// Each runtime a worker can register, and how many sequences its replay gives
/// a group of `span` that was never scheduled.
fn counted(runtime: &str, span: i64) -> i64 {
    if matches!(runtime, "php" | "python" | "rust") { span } else { 1 }
}

const PROTOCOL: &str = "1.20";

async fn worker(app: &Router, runtime: &str) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":runtime,"supported_workflow_types":["echo"],
            "supported_activity_types":["a","b","clean"],"capabilities":["cooperative_cancellation"]}), PROTOCOL).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, run: &Value) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(&task["run_id"], run, "{task}");
    task
}

async fn cancel(app: &Router, database: &TestDatabase, workflow: &str) -> Value {
    picked_up(database).await;
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    requested.1["cancellation_request"]["request_id"].clone()
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> Value {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    let path = format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap());
    let (status, body) = request_protocol(app, "POST", &path, body, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{route}: {body}");
    body
}

async fn deliver(app: &Router, task: &Value, request_id: &Value, sequence: i64, span: i64) {
    let delivered = call(app, task, "deliver-cancellation",
        json!({"request_id":request_id,"sequence":sequence,"call_kind":"parallel","sequence_span":span})).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
}

fn clean() -> Value {
    json!({"type":"schedule_activity","activity_type":"clean","arguments":envelope(Payload::Array(vec![]))})
}

/// A timer in a group of `size` that starts at `base`.
fn timer(base: i64, size: i64, index: i64) -> Value {
    let group = json!({"parallel_group_id":format!("parallel-timers:{base}:{size}"),"parallel_group_kind":"timer",
        "parallel_group_base_sequence":base,"parallel_group_size":size,"parallel_group_index":index});
    let mut command = json!({"type":"start_timer","delay_seconds":3600});
    for (field, value) in group.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([group]);
    command
}

async fn finish_clean(app: &Router) {
    let activity = cooperative_poll(app, "activity").await;
    assert_eq!(activity["activity_type"], "clean", "{activity}");
    redrive::complete_activity(app, &activity).await;
}

/// Waits for the run's only timer.
async fn until_fired(app: &Router, workflow: &str, run: &Value) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !run_history(app, &json!(workflow), run).await.as_array().unwrap().iter().any(|event| event["event_type"] == "TimerFired") {
        assert!(tokio::time::Instant::now() < deadline, "the timer never fired");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// The authored sequences of `kind`'s events.
async fn sequences(app: &Router, workflow: &str, run: &Value, kind: &str) -> Vec<i64> {
    run_history(app, &json!(workflow), run).await.as_array().unwrap().iter().filter(|event| event["event_type"] == kind)
        .map(|event| event["payload"]["sequence"].as_i64().unwrap()).collect()
}

async fn closes_cancelled(app: &Router, task: &Value) {
    let finished = finish_task(app, task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!((finished.0, finished.1["run_status"].clone()), (StatusCode::OK, json!("cancelled")), "{}", finished.1);
}

/// Two cleanup activities and a cleanup group follow a delivery whose span
/// ends at `last`, each in its own workflow task.
async fn cleans_up_after(app: &Router, workflow: &str, run: &Value, task: Value, last: i64) {
    let step = finish_task(app, &task, json!([clean()])).await;
    assert_eq!(step.0, StatusCode::OK, "{}", step.1);
    finish_clean(app).await;
    let task = claim(app, run).await;
    let step = finish_task(app, &task, json!([clean()])).await;
    assert_eq!(step.0, StatusCode::OK, "{}", step.1);
    let scheduled = sequences(app, workflow, run, "ActivityScheduled").await;
    assert!(scheduled.ends_with(&[last + 1, last + 2]), "{workflow}: {scheduled:?}");
    finish_clean(app).await;
    closes_cancelled(app, &claim(app, run).await).await;
}

#[tokio::test]
async fn cleanup_starts_where_each_runtime_replays_an_unscheduled_group() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for language in ["go", "php", "python", "rust", "typescript", "other"] {
        worker(&app, language).await;
        for span in [1, 2, 40] {
            let workflow = format!("early-{language}-{span}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let request_id = cancel(&app, &database, &workflow).await;
            let task = claim(&app, &run).await;
            deliver(&app, &task, &request_id, 1, span).await;
            cleans_up_after(&app, &workflow, &run, task, counted(language, span)).await;
        }
        // After an earlier step the group starts at that step's successor.
        let workflow = format!("later-{language}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = claim(&app, &run).await;
        assert_eq!(finish_task(&app, &task, json!([clean()])).await.0, StatusCode::OK);
        finish_clean(&app).await;
        let request_id = cancel(&app, &database, &workflow).await;
        let task = claim(&app, &run).await;
        deliver(&app, &task, &request_id, 2, 3).await;
        cleans_up_after(&app, &workflow, &run, task, 1 + counted(language, 3)).await;
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cleanup_after_a_scheduled_group_keeps_its_sequence() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for language in ["go", "php", "python", "rust", "typescript", "other"] {
        worker(&app, language).await;
        let workflow = format!("scheduled-{language}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = claim(&app, &run).await;
        let scheduled = finish_task(&app, &task, json!([timer(1, 3, 0), timer(1, 3, 1), timer(1, 3, 2)])).await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
        let request_id = cancel(&app, &database, &workflow).await;
        let task = claim(&app, &run).await;
        deliver(&app, &task, &request_id, 1, 3).await;
        cleans_up_after(&app, &workflow, &run, task, 3).await;
    }
    runtime.close().await;
    database.remove().await;
}

async fn poll_as(app: &Router, worker: &str, run: &Value) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
    assert_eq!((status, &body["task"]["run_id"]), (StatusCode::OK, run), "{worker}: {body}");
    body["task"].clone()
}

async fn register_as(app: &Router, worker: &str, runtime: &str) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":runtime,"supported_workflow_types":["echo"],
            "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation"]}), PROTOCOL).await;
    assert!(status.is_success(), "{body}");
}

const END_LEASES: &str = "UPDATE workflow_tasks SET lease_expires_at=created_at WHERE task_type='workflow' AND status='leased'";

// A run can have its delivery recorded and no cleanup step yet when the
// Server is upgraded or its worker changes. The count then comes from the
// recorded delivery and the worker that holds the task now.
#[tokio::test]
async fn a_recorded_delivery_continues_under_whichever_worker_holds_the_task() {
    for language in ["go", "php", "python", "rust", "other"] {
        for change in ["restart", "register-again", "another-worker", "register-again-while-held"] {
            let database = TestDatabase::new().await;
            let mut runtime = database.open().await.unwrap();
            let mut app = router(runtime.clone());
            register_as(&app, "cleanup-worker", language).await;
            let run = start(&app, "handover").await["run_id"].clone();
            let request_id = cancel(&app, &database, "handover").await;
            let first = poll_as(&app, "cleanup-worker", &run).await;
            deliver(&app, &first, &request_id, 1, 3).await;
            let task = match change {
                "restart" => {
                    runtime.close().await;
                    runtime = database.open().await.unwrap();
                    app = router(runtime.clone());
                    // The same claim goes on after the restart.
                    first
                }
                "register-again" => {
                    database.execute(sqlx::AssertSqlSafe(END_LEASES.to_owned())).await;
                    register_as(&app, "cleanup-worker", language).await;
                    poll_as(&app, "cleanup-worker", &run).await
                }
                "register-again-while-held" => {
                    // A new registration gives the workflow task back.
                    register_as(&app, "cleanup-worker", language).await;
                    poll_as(&app, "cleanup-worker", &run).await
                }
                _ => {
                    let left = request_protocol(&app, "DELETE", "/api/workers/cleanup-worker", Value::Null, PROTOCOL).await;
                    assert!(left.0.is_success(), "{}", left.1);
                    register_as(&app, "second-worker", language).await;
                    poll_as(&app, "second-worker", &run).await
                }
            };
            // A repeated delivery gets the recorded one.
            deliver(&app, &task, &request_id, 1, 3).await;
            let step = finish_task(&app, &task, json!([clean()])).await;
            assert_eq!(step.0, StatusCode::OK, "{language} {change}: {}", step.1);
            assert_eq!(sequences(&app, "handover", &run, "ActivityScheduled").await, [counted(language, 3) + 1], "{language} {change}");
            assert_eq!(sequences(&app, "handover", &run, "CooperativeCancellationDelivered").await, [1], "{language} {change}");
            runtime.close().await;
            database.remove().await;
        }
    }
}

// A run whose first cleanup step was recorded inside the span keeps its
// history. The next step goes after the span, and the deadline still closes it.
#[tokio::test]
async fn a_step_recorded_inside_the_span_does_not_move_the_count_back() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "python").await;
    let run = start(&app, "stuck-group").await["run_id"].clone();
    let request_id = cancel(&app, &database, "stuck-group").await;
    let task = claim(&app, &run).await;
    deliver(&app, &task, &request_id, 1, 1).await;
    assert_eq!(finish_task(&app, &task, json!([clean()])).await.0, StatusCode::OK);
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    assert_eq!(finish_task(&app, &task, json!([clean()])).await.0, StatusCode::OK);
    assert_eq!(sequences(&app, "stuck-group", &run, "ActivityScheduled").await, [2, 3]);
    finish_clean(&app).await;
    closes_cancelled(&app, &claim(&app, &run).await).await;
    runtime.close().await;
    database.remove().await;
}

// The scope's own delivery already counted its span (`CancellationScopeDelivered`).
#[tokio::test]
async fn a_scope_and_its_run_each_consume_their_own_group() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "python").await;
    let run = start(&app, "scope-early").await["run_id"].clone();
    let first = claim(&app, &run).await;
    let scope = call(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone();
    assert_eq!(finish_task(&app, &first, json!([clean()])).await.0, StatusCode::OK);
    finish_clean(&app).await;
    let request_id = cancel(&app, &database, "scope-early").await;
    let history = run_history(&app, &json!("scope-early"), &run).await;
    let scope_request = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested")
        .unwrap_or_else(|| panic!("{history}"))["payload"]["request_id"].clone();
    let task = claim(&app, &run).await;
    let boundary = json!({"scope_id":scope,"request_id":scope_request,"sequence":3,"call_kind":"parallel","sequence_span":2});
    call(&app, &task, "cancellation-scopes/prepare", boundary.clone()).await;
    let delivered = call(&app, &task, "cancellation-scopes/deliver", boundary).await;
    assert_eq!(delivered["delivered"], true, "{delivered}");
    deliver(&app, &task, &request_id, 5, 3).await;
    cleans_up_after(&app, "scope-early", &run, task, 7).await;
    runtime.close().await;
    database.remove().await;
}

// Histories that published SDKs recorded and replayed. The Go one comes from
// Native 3.57.0, and a Go worker relies on its count.
#[tokio::test]
async fn recorded_histories_keep_their_cleanup_sequences() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (language, recording) in [
        ("go", include_str!("../Fixtures/Execution/unscheduled-group-cancellation/go-native-3.57.0.json")),
        ("php", include_str!("../Fixtures/Execution/unscheduled-group-cancellation/php-timers.json")),
        ("python", include_str!("../Fixtures/Execution/unscheduled-group-cancellation/python-timers.json")),
        ("rust", include_str!("../Fixtures/Execution/unscheduled-group-cancellation/rust-timers.json")),
    ] {
        let recording: Value = serde_json::from_str(recording).unwrap();
        let authored = |events: &Value| -> Vec<(String, Value, Value)> {
            events.as_array().unwrap().iter()
                .map(|event| (event.get("type").filter(|kind| !kind.is_null()).unwrap_or(&event["event_type"]).as_str().unwrap().to_owned(), &event["payload"]))
                .filter(|(kind, _)| matches!(kind.as_str(), "CooperativeCancellationDelivered" | "ActivityScheduled" | "TimerScheduled"))
                .map(|(kind, payload)| (kind, payload["sequence"].clone(), payload["sequence_span"].clone())).collect()
        };
        let events = recording.pointer("/replay_body/history_events").unwrap_or(&recording["history_events"]);
        let recorded = authored(events);
        assert!(recorded.len() >= 2 && recorded[0].0 == "CooperativeCancellationDelivered" && recorded[0].2.as_i64() > Some(1), "{language}: {recorded:?}");
        worker(&app, language).await;
        let workflow = format!("recorded-{language}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let request_id = cancel(&app, &database, &workflow).await;
        let mut task = claim(&app, &run).await;
        deliver(&app, &task, &request_id, recorded[0].1.as_i64().unwrap(), recorded[0].2.as_i64().unwrap()).await;
        for (kind, _, _) in &recorded[1..] {
            let timer = kind == "TimerScheduled";
            let command = if timer { json!({"type":"start_timer","delay_seconds":0}) } else { clean() };
            let step = finish_task(&app, &task, json!([command])).await;
            assert_eq!(step.0, StatusCode::OK, "{language}: {}", step.1);
            if timer {
                until_fired(&app, &workflow, &run).await;
            } else {
                finish_clean(&app).await;
            }
            task = claim(&app, &run).await;
        }
        closes_cancelled(&app, &task).await;
        assert_eq!(authored(&run_history(&app, &json!(workflow), &run).await), recorded, "{language}");
    }
    runtime.close().await;
    database.remove().await;
}
