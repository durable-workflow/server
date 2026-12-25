use super::*;
use cooperative_children::deliver;
use std::time::Duration;

// Server #2183: cancel asks a workflow to stop and gives it the time to clean
// up, whoever asks. Terminate closes it at once.

async fn worker(app: &Router, name: &str, capabilities: Value) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": name, "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo", "child"], "supported_activity_types": ["act"],
        "capabilities": capabilities}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn finish(app: &Router, task: &Value, commands: Value) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": commands}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A run that a worker took up and that now waits for a timer.
async fn waiting(app: &Router, workflow: &str) -> Value {
    let run = start(app, workflow).await;
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    finish(app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    run
}

async fn cancel(app: &Router, workflow: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), body).await
}

async fn described(app: &Router, workflow: &str) -> Value {
    request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await.1
}

fn kinds(history: &Value) -> Vec<&str> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_second_cancel_changes_nothing_and_terminate_ends_the_cleanup() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let run = waiting(&app, "twice").await;

    let (status, first) = cancel(&app, "twice", json!({"reason": "customer", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    assert_eq!((&first["outcome"], &first["accepted"], &first["duplicate"], &first["run_id"], &first["control_plane"]["operation"]),
        (&json!("cancellation_requested"), &json!(true), &json!(false), &run["run_id"], &json!("cancel")), "{first}");
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(described(&app, "twice").await["cancellation_request"], first["cancellation_request"]);

    let (status, second) = cancel(&app, "twice", json!({"reason": "again", "cleanup_timeout_seconds": 3600})).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!((&second["outcome"], &second["duplicate"], &second["cancellation_request"]),
        (&json!("cancellation_requested"), &json!(true), &first["cancellation_request"]), "{second}");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);

    let (status, ended) = request(&app, "POST", "/api/workflows/twice/terminate", json!({})).await;
    assert_eq!((status, &ended["outcome"]), (StatusCode::OK, &json!("terminated")), "{ended}");
    let closed = described(&app, "twice").await;
    assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("terminated"), &json!("terminated")), "{closed}");
    assert_eq!(closed.get("cancellation_request"), None, "{closed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_run_with_nothing_to_clean_up_closes_at_once() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;

    // No worker has picked this run up.
    let run = start(&app, "untouched").await;
    let (status, body) = cancel(&app, "untouched", json!({"reason": "changed my mind"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((&body["outcome"], &body["duplicate"], &body["run_status"], &body["cancellation_request"]),
        (&json!("cancelled"), &json!(false), &json!("cancelled"), &Value::Null), "{body}");
    let closed = described(&app, "untouched").await;
    assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cancelled")), "{closed}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(&kinds(&history)[2..], ["CancelRequested", "WorkflowCancelled"]);
    let (status, again) = cancel(&app, "untouched", json!({})).await;
    assert_eq!((status, &again["reason"], &again["message"]),
        (StatusCode::CONFLICT, &json!("run_not_active"), &json!("The workflow is already closed.")), "{again}");

    // A worker has the first task of this one.
    start(&app, "taken").await;
    assert!(cooperative_poll(&app, "workflow").await.is_object());
    let (status, body) = cancel(&app, "taken", json!({})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::ACCEPTED, &json!("cancellation_requested")), "{body}");

    // No worker has this run yet, but the run before it did something.
    let first = start(&app, "continued").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["run_id"], first["run_id"], "{task}");
    finish(&app, &task, json!([{"type": "continue_as_new"}])).await;
    let (status, body) = cancel(&app, "continued", json!({})).await;
    assert_eq!((status, &body["outcome"]), (StatusCode::ACCEPTED, &json!("cancellation_requested")), "{body}");
    assert_ne!(body["run_id"], first["run_id"], "{body}");

    // A standalone activity has no workflow code, also while a worker runs it.
    let (status, started) = request(&app, "POST", "/api/activities", json!({"activity_id": "alone", "activity_type": "act", "task_queue": "test"})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = cooperative_poll(&app, "activity").await;
    assert_eq!(task["workflow_id"], "alone", "{task}");
    let (status, body) = cancel(&app, "alone", json!({})).await;
    assert_eq!((status, &body["outcome"], &body["cancellation_request"]), (StatusCode::OK, &json!("cancelled"), &Value::Null), "{body}");
    assert_eq!(request(&app, "GET", "/api/activities/alone", Value::Null).await.1["activity_status"], "cancelled");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_run_says_when_its_cleanup_time_was_over() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let run = waiting(&app, "too-slow").await;
    let (status, body) = cancel(&app, "too-slow", json!({"cleanup_timeout_seconds": 1})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let mut closed = Value::Null;
    for _ in 0..200 {
        closed = described(&app, "too-slow").await;
        if closed["status"] == "cancelled" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cleanup_timed_out")), "{closed}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let last = history.as_array().unwrap().last().unwrap();
    assert_eq!((&last["event_type"], &last["payload"]["closed_reason"], &last["payload"]["reason"]),
        (&json!("WorkflowCancelled"), &json!("cleanup_timed_out"), &json!("The time for the cleanup was over.")), "{last}");
    runtime.close().await;
    database.remove().await;
}

// Every refusal names the operation and the run, and says why in words. A
// missing permission is in `role_tokens`.
#[tokio::test]
async fn a_refused_cancel_says_what_it_refuses() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let closed = start(&app, "closed").await;
    assert_eq!(cancel(&app, "closed", json!({})).await.0, StatusCode::OK);
    let first = start(&app, "goes-on").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["run_id"], first["run_id"], "{task}");
    finish(&app, &task, json!([{"type": "continue_as_new"}])).await;
    let (closed, first) = (closed["run_id"].as_str().unwrap(), first["run_id"].as_str().unwrap());
    for (workflow, run, body, status, reason, message) in [
        ("nowhere", None, json!({}), 404, "instance_not_found", "Workflow not found."),
        ("nowhere", Some(closed), json!({}), 404, "instance_not_found", "Workflow not found."),
        ("goes-on", Some(closed), json!({}), 404, "run_not_found", "Workflow run not found."),
        ("goes-on", Some(first), json!({}), 409, "selected_run_not_current", "The workflow goes on in a later run."),
        ("closed", None, json!({}), 409, "run_not_active", "The workflow is already closed."),
        ("closed", Some(closed), json!({}), 409, "run_not_active", "The workflow is already closed."),
        ("goes-on", None, json!({"cleanup_timeout_seconds": 0}), 422, "invalid_cleanup_timeout",
            "cleanup_timeout_seconds must be a whole number from 1 to 3600."),
        ("goes-on", None, json!({"cleanup_timeout_seconds": "60"}), 422, "invalid_cleanup_timeout",
            "cleanup_timeout_seconds must be a whole number from 1 to 3600."),
        ("goes-on", None, json!({"reason": 7}), 422, "invalid_cancellation_reason",
            "The reason must be text of at most 1000 characters."),
    ] {
        let path = match run {
            Some(run) => format!("/api/workflows/{workflow}/runs/{run}/cancel"),
            None => format!("/api/workflows/{workflow}/cancel"),
        };
        let call = request(&app, "POST", &path, body);
        let (answered, refused) = match status {
            422 => published_schemas::refusing("a time limit or reason the specification forbids", call).await,
            _ => call.await,
        };
        assert_eq!((answered.as_u16(), &refused["reason"], &refused["message"]), (status, &json!(reason), &json!(message)), "{refused}");
        let block = &refused["control_plane"];
        assert_eq!((&refused["workflow_id"], &block["workflow_id"], &block["operation"]),
            (&json!(workflow), &json!(workflow), &json!("cancel")), "{refused}");
        if let Some(run) = run {
            assert_eq!((&refused["run_id"], &block["run_id"]), (&json!(run), &json!(run)), "{refused}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// The caller's reason stays, however the cleanup ends.
#[tokio::test]
async fn a_cancelled_run_keeps_the_reason_of_the_caller() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    for (workflow, asked, message) in [
        ("with-reason", json!({"reason": "The customer changed their mind"}), "Workflow cancelled: The customer changed their mind"),
        ("without-reason", json!({}), "Workflow cancelled."),
    ] {
        let run = waiting(&app, workflow).await;
        let (status, body) = cancel(&app, workflow, asked.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let task = cooperative_poll(&app, "workflow").await;
        let (status, delivered) = deliver(&app, &task, &body["cancellation_request"], 1, "timer").await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
        finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let last = history.as_array().unwrap().last().unwrap();
        assert_eq!((&last["event_type"], &last["payload"]["closed_reason"], last["payload"].get("reason"), &last["payload"]["message"]),
            (&json!("WorkflowCancelled"), &json!("cancelled"), asked.get("reason"), &json!(message)), "{last}");
        assert_eq!(described(&app, workflow).await.get("stop_reason"), asked.get("reason"));
    }
    let run = waiting(&app, "too-slow").await;
    let (status, body) = cancel(&app, "too-slow", json!({"reason": "Sold out", "cleanup_timeout_seconds": 30})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    end_cleanup_time(&app, &database, &body).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let last = history.as_array().unwrap().last().unwrap();
    assert_eq!((&last["payload"]["closed_reason"], &last["payload"]["reason"], &last["payload"]["message"]),
        (&json!("cleanup_timed_out"), &json!("Sold out"), &json!("Workflow cancelled: Sold out (The time for the cleanup was over.)")), "{last}");
    let closed = described(&app, "too-slow").await;
    assert_eq!((&closed["closed_reason"], &closed["stop_reason"]), (&json!("cleanup_timed_out"), &json!("Sold out")), "{closed}");
    // Terminate says it too, during a cleanup as well.
    waiting(&app, "stopped").await;
    assert_eq!(cancel(&app, "stopped", json!({"reason": "Sold out"})).await.0, StatusCode::ACCEPTED);
    let (status, body) = request(&app, "POST", "/api/workflows/stopped/terminate", json!({"reason": "Takes too long"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let closed = described(&app, "stopped").await;
    assert_eq!((&closed["status"], &closed["stop_reason"]), (&json!("terminated"), &json!("Takes too long")), "{closed}");
    runtime.close().await;
    database.remove().await;
}

// The request comes while a worker that can't take a cancellation has the
// task, as one from before an upgrade. The next worker gets it.
#[tokio::test]
async fn a_cancel_during_a_claim_without_the_capability_reaches_the_next_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "old-worker", json!([])).await;
    let run = start(&app, "handed-on").await;
    let task = poll(&app, "old-worker", "workflow").await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    let (status, body) = cancel(&app, "handed-on", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    finish(&app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let next = cooperative_poll(&app, "workflow").await;
    assert_eq!((&next["run_id"], &next["cancellation_request"]["request_id"]),
        (&run["run_id"], &body["cancellation_request"]["request_id"]), "{next}");
    let (status, delivered) = deliver(&app, &next, &body["cancellation_request"], 1, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    finish(&app, &next, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    let closed = described(&app, "handed-on").await;
    assert_eq!((&closed["status"], &closed["closed_reason"]), (&json!("cancelled"), &json!("cancelled")), "{closed}");
    runtime.close().await;
    database.remove().await;
}

// A child started before 3.77.0 can hold the policy `request_cancel`, which
// closed it at once.
#[tokio::test]
async fn a_closing_parent_lets_a_child_with_the_former_policy_clean_up() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let parent = start(&app, "former-policy").await;
    let task = cooperative_poll(&app, "workflow").await;
    let child = |policy: &str| json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "test",
        "arguments": envelope(Payload::Array(vec![])), "parent_close_policy": policy}]);
    let (status, refused) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": child("request_cancel")}), "1.20").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    finish(&app, &task, child("request_cancellation")).await;
    for table in ["workflow_links", "workflow_child_calls"] {
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET parent_close_policy='request_cancel' WHERE parent_workflow_run_id='{}'",
            parent["run_id"].as_str().unwrap()))).await;
    }
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["workflow_type"], "child", "{task}");
    finish(&app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/former-policy/terminate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = cooperative_poll(&app, "workflow").await;
    assert!(task["cancellation_request"].is_object(), "{task}");
    let (status, delivered) = deliver(&app, &task, &task["cancellation_request"], 1, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(described(&app, task["workflow_id"].as_str().unwrap()).await["status"], "cancelled");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cancel_other_waits_for_the_cleanup_and_keeps_one_start() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let (status, created) = request(&app, "POST", "/api/schedules", json!({"schedule_id": "every-second",
        "spec": {"intervals": [{"every": "PT1S"}], "timezone": "UTC"}, "overlap_policy": "cancel_other", "jitter_seconds": 0,
        "action": {"workflow_type": "echo", "task_queue": "test"}})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let mut task = Value::Null;
    for _ in 0..200 {
        task = cooperative_poll(&app, "workflow").await;
        if task.is_object() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let first = task["run_id"].clone();
    assert!(first.is_string(), "{task}");
    finish(&app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;

    // Three more times pass during the cleanup. Only the latest one waits.
    let mut schedule = Value::Null;
    for _ in 0..400 {
        schedule = request(&app, "GET", "/api/schedules/every-second", Value::Null).await.1;
        if schedule["info"]["skipped_trigger_count"].as_i64().unwrap_or(0) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(schedule["info"]["last_skip_reason"], "replaced_by_later_start", "{schedule}");
    let waiting = schedule["info"]["buffered_actions"].as_array().unwrap();
    assert_eq!((waiting.len(), &schedule["info"]["fires_count"]), (1, &json!(1)), "{schedule}");
    let open = "SELECT COUNT(*) FROM workflow_runs WHERE status IN ('pending','running','waiting')";
    assert_eq!(task_retry::rows(&database, open).await, 1);
    let (status, body) = request(&app, "POST", "/api/schedules/every-second/pause", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let paused = request(&app, "GET", "/api/schedules/every-second", Value::Null).await.1;
    let latest = paused["info"]["buffered_actions"][0]["occurrence_time"].clone();
    assert!(latest.as_str() >= waiting[0]["occurrence_time"].as_str(), "{paused}");

    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["run_id"], first, "{task}");
    let (status, delivered) = deliver(&app, &task, &task["cancellation_request"], 1, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    finish(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(task_retry::rows(&database, open).await, 0);

    let (status, body) = request(&app, "POST", "/api/schedules/every-second/resume", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut next = Value::Null;
    for _ in 0..200 {
        next = cooperative_poll(&app, "workflow").await;
        if next.is_object() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_ne!(next["run_id"], first);
    let history = run_history(&app, &next["workflow_id"], &next["run_id"]).await;
    let fired = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ScheduleTriggered").unwrap();
    assert!(fired["payload"]["occurrence_time"].as_str() >= latest.as_str(), "{fired} {latest}");
    runtime.close().await;
    database.remove().await;
}

// Server #2195: an error in the cleanup is part of how the run ended. Only the
// cancellation itself, which the worker marks, ends it as a completed cleanup.
#[tokio::test]
async fn a_cancelled_run_says_that_its_cleanup_failed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "cleanup-worker", json!(["cooperative_cancellation"])).await;
    let long = "λ".repeat(1500);
    let given = json!({"reason": "Sold out"});
    let fails = |kind: Value, message: &str| json!({"type": "fail_workflow", "exception_type": kind, "message": message});
    let mut marked = fails(json!("CancelledError"), "The run was cancelled.");
    marked["failure"] = json!({"interruption": "cancellation"});
    for (workflow, asked, command, message, failure) in [
        ("own-error", &given, fails(json!("KeyError"), "no such order"),
            "Workflow cancelled: Sold out (The cleanup failed: KeyError: no such order)".to_owned(), json!({"type": "KeyError", "message": "no such order"})),
        ("no-reason", &json!({}), fails(Value::Null, "no such order"),
            "Workflow cancelled: The cleanup failed: no such order".to_owned(), json!({"type": null, "message": "no such order"})),
        ("long", &given, fails(json!("KeyError"), &long),
            format!("Workflow cancelled: Sold out (The cleanup failed: KeyError: {})", "λ".repeat(1000)), json!({"type": "KeyError", "message": long})),
        ("marked", &given, marked.clone(), "Workflow cancelled: Sold out".to_owned(), Value::Null),
    ] {
        let run = waiting(&app, workflow).await;
        let task = cleaning(&app, workflow, asked).await;
        finish(&app, &task, json!([command])).await;
        closes(&app, &run, asked.get("reason"), &message, &failure).await;
    }

    // A refund that fails for good, named by the activity it came from.
    let run = waiting(&app, "refund").await;
    let task = cleaning(&app, "refund", &given).await;
    finish(&app, &task, json!([{"type": "schedule_activity", "activity_type": "act", "queue": "test", "arguments": envelope(Payload::Array(vec![]))}])).await;
    let refund = cooperative_poll(&app, "activity").await;
    let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", refund["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": refund["activity_attempt_id"], "lease_owner": refund["lease_owner"],
            "failure": {"message": "declined", "type": "CardError", "non_retryable": true}}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = cooperative_poll(&app, "workflow").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let failed = &history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityFailed").unwrap()["payload"];
    let mut command = fails(json!("CardError"), "declined");
    command["failed_step_sequence"] = failed["sequence"].clone();
    command["failed_activity_execution_id"] = failed["activity_execution_id"].clone();
    finish(&app, &task, json!([command])).await;
    closes(&app, &run, Some(&json!("Sold out")), "Workflow cancelled: Sold out (The cleanup failed: CardError: declined)",
        &json!({"type": "CardError", "message": "declined", "activity_execution_id": failed["activity_execution_id"],
            "activity_type": "act", "sequence": failed["sequence"]})).await;

    // The workflow failed before it got the cancellation: that is how the run
    // ends, and no cleanup began (Server #2233).
    let run = start(&app, "not-delivered").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(cancel(&app, "not-delivered", given.clone()).await.0, StatusCode::ACCEPTED);
    finish(&app, &task, json!([fails(json!("KeyError"), "no such order")])).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let last = history.as_array().unwrap().last().unwrap();
    assert_eq!((&last["event_type"], &last["payload"]["message"], &last["payload"]["cancellation_too_late"]["reason"]),
        (&json!("WorkflowFailed"), &json!("no such order"), &json!("Sold out")), "{last}");
    let shown = described(&app, "not-delivered").await;
    assert_eq!((&shown["status"], shown.get("cleanup_failure")), (&json!("failed"), None), "{shown}");

    // Without a cancellation there is nothing that the marker could mean.
    start(&app, "not-cancelled").await;
    let task = cooperative_poll(&app, "workflow").await;
    let (status, refused) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": [marked]}), "1.20").await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("cancellation_interruption_not_active")), "{refused}");
    runtime.close().await;
    database.remove().await;
}

/// Cancels a run that waits for its first timer, and gives its worker the
/// cancellation.
async fn cleaning(app: &Router, workflow: &str, asked: &Value) -> Value {
    let (status, body) = cancel(app, workflow, asked.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = cooperative_poll(app, "workflow").await;
    let (status, delivered) = deliver(app, &task, &body["cancellation_request"], 1, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    task
}

/// The run is cancelled, and its last event and its description say the same
/// about its cleanup. `failure` is null for a cleanup that was completed.
async fn closes(app: &Router, run: &Value, reason: Option<&Value>, message: &str, failure: &Value) {
    let (outcome, closed_as) = if failure.is_null() { ("completed", "cancelled") } else { ("failed", "cleanup_failed") };
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let last = history.as_array().unwrap().last().unwrap();
    let payload = &last["payload"];
    assert_eq!((&last["event_type"], &payload["closed_reason"], payload.get("reason"), &payload["message"]),
        (&json!("WorkflowCancelled"), &json!(closed_as), reason, &json!(message)), "{last}");
    assert_eq!((&payload["cancellation_cleanup"]["outcome"], &payload["cancellation_cleanup"]["failure"]), (&json!(outcome), failure), "{last}");
    let shown = described(app, run["workflow_id"].as_str().unwrap()).await;
    assert_eq!((&shown["status"], &shown["closed_reason"], shown.get("stop_reason"), &shown["cleanup_failure"]),
        (&json!("cancelled"), &json!(closed_as), reason, failure), "{shown}");
}
