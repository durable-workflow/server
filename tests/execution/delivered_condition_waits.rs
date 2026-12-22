//! Server #2053: a run's cancellation delivered at a condition wait closes
//! the wait. A signal that arrives before or after the delivery is applied
//! without it: no confirmation is asked for and no satisfaction is recorded.
use super::*;

async fn worker(app: &Router, declared: bool) {
    let mut registration = json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"rust","supported_workflow_types":["echo"],
        "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation","condition_wait_resolution_clock"]});
    if declared {
        registration["workflow_command_contracts"] = json!({"echo":{"signals":["payload"],
            "signal_contracts":[{"name":"payload","parameters":[]}]}});
    }
    let registered = request_protocol(app, "POST", "/api/worker/register", registration, "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, run: &Value) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(&task["run_id"], run, "{}", event_types(app, run).await);
    task
}

/// The run's recorded events, for a failure message.
async fn event_types(app: &Router, run: &Value) -> String {
    let (_, found) = request(app, "GET", "/api/workflows", Value::Null).await;
    let workflow = found["workflows"].as_array().unwrap().iter().find(|row| &row["run_id"] == run).unwrap()["workflow_id"].clone();
    let history = run_history(app, &workflow, run).await;
    let kinds: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect();
    format!("{workflow}: {kinds:?}")
}

async fn signal(app: &Router, workflow: &str) {
    let sent = request(app, "POST", &format!("/api/workflows/{workflow}/signal/payload"), json!([])).await;
    assert_eq!(sent.0, StatusCode::ACCEPTED, "{}", sent.1);
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/request-cancellation"),
        json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    requested.1["cancellation_request"]["request_id"].clone()
}

/// Delivers the run's cancellation at its first step, a condition wait.
async fn deliver(app: &Router, task: &Value, request_id: &Value) {
    let path = format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap());
    let (status, body) = request_protocol(app, "POST", &path, json!({"lease_owner":task["lease_owner"],
        "workflow_task_attempt":task["workflow_task_attempt"],"request_id":request_id,"sequence":1,"call_kind":"condition"}), "1.20").await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
}

fn events(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
}

/// Two cleanup activities, each in its own workflow task, then the close once
/// every declared signal had its turn.
async fn cleans_up_and_closes(app: &Router, workflow: &str, run: &Value, mut task: Value, applied: usize) -> Value {
    let steps = 2;
    for turn in 0.. {
        assert!(turn < 8, "{workflow}: {}", run_history(app, &json!(workflow), run).await);
        let history = run_history(app, &json!(workflow), run).await;
        // The completion of a signal's own task applies it.
        let turns = events(&history, "SignalApplied").len() + usize::from(task["workflow_signal_id"].is_string());
        if turn >= steps && turns == applied {
            break;
        }
        let commands = if turn < steps {
            json!([{"type":"schedule_activity","activity_type":"clean","arguments":envelope(Payload::Array(vec![]))}])
        } else {
            json!([{"type":"record_side_effect","result":envelope(Payload::Null)}])
        };
        let step = finish_task(app, &task, commands).await;
        assert_eq!(step.0, StatusCode::OK, "{workflow}: {}", step.1);
        if turn < steps {
            let activity = cooperative_poll(app, "activity").await;
            redrive::complete_activity(app, &activity).await;
        }
        task = claim(app, run).await;
    }
    let closed = finish_task(app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!((closed.0, &closed.1["run_status"]), (StatusCode::OK, &json!("cancelled")), "{workflow}: {}", closed.1);
    let history = run_history(app, &json!(workflow), run).await;
    let scheduled: Vec<_> = events(&history, "ActivityScheduled").iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(scheduled, [2, 3], "{workflow}");
    assert_eq!(cooperative_poll(app, "workflow").await, Value::Null, "{workflow}");
    history
}

#[tokio::test]
async fn a_signal_around_a_delivery_at_a_condition_wait_is_applied_without_the_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for case in 0..16 {
        // Undeclared first: a worker that registers again without contracts
        // keeps the ones it had.
        let [marked, timed, signal_first, declared] = [1, 2, 4, 8].map(|bit| case & bit != 0);
        let workflow = format!("delivered-{case}");
        worker(&app, declared).await;
        let run = start(&app, &workflow).await["run_id"].clone();
        let mut open = json!({"type":"open_condition_wait","condition_key":"ready",
            "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64)),"condition_wait_occurrence_id":"wait:0"});
        if marked {
            open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
        }
        if timed {
            open["timeout_seconds"] = json!(600);
        }
        let first = claim(&app, &run).await;
        let opened = finish_task(&app, &first, json!([open])).await;
        assert_eq!(opened.0, StatusCode::OK, "{workflow}: {}", opened.1);
        let request_id = if signal_first {
            signal(&app, &workflow).await;
            cancel(&app, &workflow).await
        } else {
            let request_id = cancel(&app, &workflow).await;
            signal(&app, &workflow).await;
            request_id
        };
        let task = claim(&app, &run).await;
        deliver(&app, &task, &request_id).await;
        // A signal after the delivery finds no wait either.
        signal(&app, &workflow).await;
        let history = cleans_up_and_closes(&app, &workflow, &run, task, if declared { 2 } else { 0 }).await;
        assert!(events(&history, "ConditionWaitSatisfied").is_empty(), "{workflow}: {history}");
        assert!(events(&history, "ConditionWaitCancelled").is_empty(), "{workflow}: {history}");
        let applied = events(&history, "SignalApplied");
        assert_eq!(applied.len(), if declared { 2 } else { 0 }, "{workflow}: {history}");
        assert!(applied.iter().all(|event| event["sequence"].is_null()), "{workflow}: {applied:?}");
        assert_eq!(events(&history, "TimerCancelled").len(), usize::from(timed), "{workflow}: {history}");
    }
    runtime.close().await;
    database.remove().await;
}

// The worker still settles the wait itself when no cancellation was
// delivered at it, also while the run is being cancelled.
#[tokio::test]
async fn a_marked_wait_without_a_delivery_still_needs_its_confirmation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, true).await;
    let run = start(&app, "undelivered").await["run_id"].clone();
    let opened = finish_task(&app, &claim(&app, &run).await, json!([{"type":"open_condition_wait","condition_key":"ready",
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64)),"condition_wait_occurrence_id":"wait:0",
        "condition_wait_resolution_clock_policy":"task_start_v1"}])).await;
    assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
    signal(&app, "undelivered").await;
    cancel(&app, "undelivered").await;
    let task = claim(&app, &run).await;
    let refused = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":5}])).await;
    assert_eq!((refused.0, &refused.1["reason"]),
        (StatusCode::CONFLICT, &json!("condition_wait_resolution_clock_confirmation_required")), "{}", refused.1);
    runtime.close().await;
    database.remove().await;
}
