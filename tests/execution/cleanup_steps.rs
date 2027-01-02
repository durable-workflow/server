//! Server #2073: once a run's cancellation is delivered, its cleanup may take
//! every step. The time for the cleanup is the only limit.
use super::steps_before_cancellation::{call, cancel, clean, closes_cancelled, completes, condition, delivers, finish_clean, in_group_at, opens, payloads, worker};
use super::service_call_cancellation as nexus;
use super::*;

const PROTOCOL: &str = "1.20";

async fn other_worker(app: &Router) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"other-worker","task_queue":"test","runtime":"go","supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":["cooperative_cancellation"],
            "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}}), PROTOCOL).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

/// The next workflow task, for the worker that has cleaned up so far or for
/// one that replaces it.
#[track_caller]
fn next(app: &Router, replaced: bool) -> impl Future<Output = Value> {
    let from = std::panic::Location::caller();
    async move {
        for _ in 0..200 {
            let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id":if replaced { "other-worker" } else { "cleanup-worker" },"task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["task"].is_object() {
                return body["task"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("no workflow task is ready at {from}");
    }
}

async fn closed(app: &Router, workflow: &str) -> Value {
    let mut seen = Value::Null;
    for _ in 0..200 {
        seen = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await.1;
        if seen["status"] == "cancelled" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    seen
}

/// A cancelled run whose cleanup starts at sequence 2, with its claimed task.
async fn cleaning(app: &Router, database: &TestDatabase, workflow: &str) -> (Value, Value) {
    let run = start(app, workflow).await["run_id"].clone();
    completes(app, &next(app, false).await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    let request_id = cancel(app, database, workflow).await;
    let task = next(app, false).await;
    delivers(app, &task, &request_id, 1).await;
    (run, task)
}

fn child(policy: Option<&str>) -> Value {
    let mut command = json!({"type":"start_child_workflow","workflow_type":"echo","queue":"test","arguments":envelope(Payload::Array(vec![]))});
    if let Some(policy) = policy {
        command["parent_close_policy"] = json!(policy);
    }
    command
}

async fn signals(app: &Router, workflow: &str) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

#[tokio::test]
async fn a_cleanup_can_take_every_step_also_with_another_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    other_worker(&app).await;
    let timer = json!({"type":"start_timer","delay_seconds":3600});
    let limited = |mut wait: Value| {
        wait["timeout_seconds"] = json!(1);
        wait
    };
    let steps = [
        ("group", json!([in_group_at(2, clean(), 0, false), in_group_at(2, clean(), 1, false)]), "ActivityCompleted"),
        ("selection", json!([in_group_at(2, clean(), 0, true), in_group_at(2, timer, 1, true)]), "ActivityCompleted"),
        ("child", json!([child(Some("request_cancellation"))]), "ChildRunCompleted"),
        ("signal", json!([{"type":"open_signal_wait","signal_name":"go"}]), "SignalApplied"),
        ("condition", json!([condition()]), "SignalApplied"),
        ("limited-condition", json!([limited(condition())]), "TimerFired"),
        ("limited-signal", json!([limited(json!({"type":"open_signal_wait","signal_name":"go"}))]), "TimerFired"),
    ];
    for (name, commands, outcome) in steps {
        for replaced in [false, true] {
            let workflow = format!("cleanup-{name}-{replaced}");
            let (run, task) = cleaning(&app, &database, &workflow).await;
            completes(&app, &task, commands.clone()).await;
            match name {
                "group" => {
                    finish_clean(&app).await;
                    finish_clean(&app).await;
                }
                "selection" => finish_clean(&app).await,
                "child" => {
                    let task = next(&app, false).await;
                    assert_ne!(task["run_id"], run, "{workflow}: {task}");
                    assert_eq!(task["cancellation_request"], Value::Null, "{workflow}: the child is new work: {task}");
                    completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
                }
                "signal" | "condition" => signals(&app, &workflow).await,
                _ => {}
            }
            println!("{workflow}");
            let task = next(&app, replaced).await;
            assert_eq!(task["run_id"], run, "{workflow}: {task}");
            assert!(task["cancellation_request"]["delivered_at"].is_string(), "{workflow}: {task}");
            let history = run_history(&app, &json!(workflow), &run).await;
            assert!(!payloads(&history, outcome).is_empty(), "{workflow}: {history}");
            if name == "condition" {
                completes(&app, &task, json!([{"type":"resolve_condition_wait","sequence":2}, clean()])).await;
                finish_clean(&app).await;
                closes_cancelled(&app, &next(&app, replaced).await).await;
            } else {
                closes_cancelled(&app, &task).await;
            }
            let history = run_history(&app, &json!(workflow), &run).await;
            let closed = payloads(&history, "WorkflowCancelled");
            assert_eq!(closed[0]["cancellation_cleanup"]["outcome"], "completed", "{workflow}: {history}");
            assert_eq!(payloads(&history, "CooperativeCancellationDelivered").len(), 1, "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// The run's cancellation is delivered already, so it doesn't reach a scope
// that the cleanup opens. The workflow can cancel that scope and so give up on
// a slow step.
#[tokio::test]
async fn a_cleanup_can_open_a_scope_and_cancel_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    other_worker(&app).await;
    for shield in [false, true] {
        for replaced in [false, true] {
            let workflow = format!("scope-{shield}-{replaced}");
            let (run, task) = cleaning(&app, &database, &workflow).await;
            let scope = opens(&app, &task, 2, "root", shield).await;
            let mut slow = clean();
            slow["cancellation_scope_id"] = json!(scope);
            completes(&app, &task, json!([slow])).await;
            assert!(payloads(&run_history(&app, &json!(workflow), &run).await, "CancellationScopeRequested").is_empty(), "{workflow}: the scope starts open");
            finish_clean(&app).await;
            let task = next(&app, replaced).await;
            slow["queue"] = json!("unpolled");
            completes(&app, &task, json!([slow, {"type":"request_scope_cancellation","scope_id":scope,"reason":"too slow"}])).await;
            let task = next(&app, replaced).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            let request_id = payloads(&history, "CancellationScopeRequested")[0]["request_id"].clone();
            for route in ["prepare", "deliver"] {
                let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
                    json!({"scope_id":scope,"request_id":request_id,"sequence":4,"call_kind":"activity"})).await;
                assert_eq!(status, StatusCode::OK, "{workflow}, {route}: {body}");
            }
            completes(&app, &task, json!([clean()])).await;
            finish_clean(&app).await;
            closes_cancelled(&app, &next(&app, replaced).await).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            assert_eq!(payloads(&history, "CancellationScopeDelivered").len(), 1, "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_deadline_ends_whatever_a_cleanup_left_open() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let timer = json!({"type":"start_timer","delay_seconds":3600});
    let steps = [
        ("group", json!([in_group_at(2, clean(), 0, false), in_group_at(2, timer.clone(), 1, false)])),
        ("selection", json!([in_group_at(2, clean(), 0, true), in_group_at(2, timer, 1, true)])),
        ("child-terminate", json!([child(Some("terminate"))])),
        ("child-request_cancellation", json!([child(Some("request_cancellation"))])),
        ("child-default", json!([child(None)])),
        ("child-abandon", json!([child(Some("abandon"))])),
        ("condition", json!([condition()])),
        ("signal", json!([{"type":"open_signal_wait","signal_name":"go"}])),
        ("scope", Value::Null),
    ];
    for (name, commands) in steps {
        let workflow = format!("over-{name}");
        let (run, task) = cleaning(&app, &database, &workflow).await;
        if name == "scope" {
            let scope = opens(&app, &task, 2, "root", false).await;
            let mut step = clean();
            step["cancellation_scope_id"] = json!(scope);
            completes(&app, &task, json!([step])).await;
        } else {
            completes(&app, &task, commands).await;
        }
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET cancellation_deadline_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
            run.as_str().unwrap()))).await;
        let closed = closed(&app, &workflow).await;
        assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cleanup_timed_out")), "{workflow}: {closed}");
        let history = run_history(&app, &json!(workflow), &run).await;
        assert_eq!(payloads(&history, "WorkflowCancelled")[0]["cancellation_cleanup"]["outcome"], "deadline_expired", "{workflow}: {history}");
        if let Some(policy) = name.strip_prefix("child-") {
            let started = payloads(&history, "ChildRunStarted");
            let id = started[0]["child_workflow_instance_id"].as_str().unwrap();
            let (_, child) = request(&app, "GET", &format!("/api/workflows/{id}"), Value::Null).await;
            // No worker had the child yet, so its cancellation ends it at once.
            // Without a policy, it goes on.
            let expected: &[&str] = match policy {
                "terminate" => &["terminated"],
                "request_cancellation" => &["cancelled"],
                _ => &["pending", "running", "waiting"],
            };
            assert!(expected.contains(&child["status"].as_str().unwrap()), "{workflow}: {child}");
            if matches!(policy, "abandon" | "default") {
                request(&app, "POST", &format!("/api/workflows/{id}/terminate"), json!({})).await;
            }
        }
        assert_eq!(cooperative_poll(&app, "activity").await, Value::Null, "{workflow}: no step is left");
        let (status, late) = call(&app, &task, "complete", json!({"commands":[clean()]})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{workflow}: {late}");
    }
    runtime.close().await;
    database.remove().await;
}

// The cleanup gets an update that arrives, and the caller gets its result. If
// the cleanup runs out of time first, the caller learns that.
#[tokio::test]
async fn the_caller_of_an_update_during_the_cleanup_gets_an_answer() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"go","supported_workflow_types":["echo"],"supported_activity_types":["clean"],
            "capabilities":["cooperative_cancellation","workflow_updates"],
            "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}],
                "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[]}]}}}), PROTOCOL).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    for over in [false, true] {
        let workflow = format!("update-{over}");
        let (run, task) = cleaning(&app, &database, &workflow).await;
        completes(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await;
        let caller = tokio::spawn({
            let (app, workflow) = (app.clone(), workflow.clone());
            async move {
                request(&app, "POST", &format!("/api/workflows/{workflow}/update/set"),
                    json!({"wait_for":"completed","wait_timeout_seconds":20,"input":envelope(Payload::Array(vec![]))})).await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!caller.is_finished(), "{workflow}: the caller waits");
        if over {
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET cancellation_deadline_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
                run.as_str().unwrap()))).await;
        } else {
            let task = next(&app, false).await;
            let applied = payloads(&task["history_events"], "UpdateApplied");
            completes(&app, &task, json!([{"type":"complete_update","update_id":applied[0]["update_id"],"result":envelope(Payload::Null)},
                {"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        }
        assert_eq!(closed(&app, &workflow).await["status"], "cancelled", "{workflow}");
        let (_, answer) = tokio::time::timeout(std::time::Duration::from_secs(5), caller).await.unwrap().unwrap();
        let expected = if over {
            (json!("failed"), json!("Workflow run closed as cleanup_timed_out before accepted update set could be applied."))
        } else {
            (json!("completed"), Value::Null)
        };
        assert_eq!((&answer["update_status"], &answer["failure_message"]), (&expected.0, &expected.1), "{workflow}: {answer}");
    }
    runtime.close().await;
    database.remove().await;
}

/// Fails the activity that the cleanup waits for, for good.
async fn refuse_clean(app: &Router) {
    let activity = cooperative_poll(app, "activity").await;
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
            "failure":{"message":"declined","type":"CardError","non_retryable":true}}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// Server #2195: a run cancelled inside a scope keeps its own request
// undelivered while its cleanup runs in a shield, so each completion is
// followed by one more task. A step that ends while a worker holds that task
// isn't in the history the worker replays: the run needs a task after it.
#[tokio::test]
async fn a_step_of_a_cleanup_that_ends_beside_an_open_task_wakes_the_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    nexus::billing_catalog(&app).await;
    nexus::register_worker(&app, nexus::BILLING, "invoice-worker", "invoices", "invoice", nexus::nexus_capable()).await;
    let ends = json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]);
    let fails = json!([{"type":"fail_workflow","exception_type":"CardError","message":"declined"}]);
    let steps = [
        ("child", child(None), "ChildRunCompleted"),
        ("failed-child", child(None), "ChildRunFailed"),
        ("activity", clean(), "ActivityCompleted"),
        ("failed-activity", clean(), "ActivityFailed"),
        ("timer", json!({"type":"start_timer","delay_seconds":1}), "TimerFired"),
        ("signal", json!({"type":"open_signal_wait","signal_name":"go"}), "SignalReceived"),
        ("condition", condition(), "SignalReceived"),
        ("service", nexus::call_command("invoice", "refund"), "ServiceCallCompleted"),
        ("failed-service", nexus::call_command("invoice", "refund-2"), "ServiceCallFailed"),
    ];
    let mut lost = Vec::new();
    for (name, step, outcome) in steps {
        let workflow = format!("beside-{name}");
        println!("{workflow}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = next(&app, false).await;
        let scope = opens(&app, &task, 1, "root", false).await;
        completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600,"cancellation_scope_id":scope}])).await;
        cancel(&app, &database, &workflow).await;
        let task = next(&app, false).await;
        let request_id = payloads(&run_history(&app, &json!(workflow), &run).await, "CancellationScopeRequested")[0]["request_id"].clone();
        for route in ["prepare", "deliver"] {
            let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"),
                json!({"scope_id":scope,"request_id":request_id,"sequence":2,"call_kind":"timer"})).await;
            assert_eq!(status, StatusCode::OK, "{workflow}, {route}: {body}");
        }
        completes(&app, &task, json!([step])).await;
        // The worker holds the task that follows, and the step ends.
        let mut held = next(&app, false).await;
        let mut started = Value::Null;
        if held["run_id"] != run {
            started = std::mem::replace(&mut held, next(&app, false).await);
        }
        assert_eq!(held["run_id"], run, "{workflow}: {held}");
        let commands = if name.starts_with("failed") { &fails } else { &ends };
        match name {
            "child" | "failed-child" => {
                if started.is_null() {
                    started = next(&app, false).await;
                }
                completes(&app, &started, commands.clone()).await;
            }
            "activity" => finish_clean(&app).await,
            "failed-activity" => refuse_clean(&app).await,
            "signal" | "condition" => signals(&app, &workflow).await,
            "service" | "failed-service" => {
                let task = nexus::claim(&app, nexus::BILLING, "invoice-worker", "invoices").await;
                let (status, body) = nexus::complete(&app, nexus::BILLING, &task, commands.clone()).await;
                assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
            }
            _ => {}
        }
        for _ in 0..200 {
            if !payloads(&run_history(&app, &json!(workflow), &run).await, outcome).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let history = run_history(&app, &json!(workflow), &run).await;
        assert!(!payloads(&history, outcome).is_empty(), "{workflow}: {history}");
        let (status, body) = call(&app, &held, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let task = cooperative_poll(&app, "workflow").await;
        if task["run_id"] == run {
            closes_cancelled(&app, &task).await;
        } else {
            lost.push(workflow);
        }
    }
    // An ordinary cleanup, whose cancellation is delivered: the second of two
    // children ends while a worker holds the task that the first one left.
    let (run, task) = cleaning(&app, &database, "beside-children").await;
    completes(&app, &task, json!([child(None), child(None)])).await;
    let (first, second) = (next(&app, false).await, next(&app, false).await);
    completes(&app, &first, ends.clone()).await;
    let held = next(&app, false).await;
    assert_eq!(held["run_id"], run, "{held}");
    completes(&app, &second, ends).await;
    let (status, body) = call(&app, &held, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = cooperative_poll(&app, "workflow").await;
    if task["run_id"] == run {
        closes_cancelled(&app, &task).await;
    } else {
        lost.push("beside-children".to_owned());
    }
    assert!(lost.is_empty(), "no task follows: {lost:?}");
    runtime.close().await;
    database.remove().await;
}
