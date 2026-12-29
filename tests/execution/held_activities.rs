//! Server #2199: an activity that a cancellation may end is out of its queue
//! until the workflow has answered. Whatever the answer is, and however late it
//! comes, the activity is back at once if the answer left it open.
use super::reserved_before_cancellation::{takes, takes_nothing, waits};
use super::steps_before_cancellation::{call, cancel, claim, clean, closes_cancelled, completes, delivers, opens, payloads, worker};
use super::strict_cleanup_activities::{count, does, lose, registers, strict};
use super::*;
use std::time::{Duration, Instant};

/// The waiting activities that are out of their queues.
async fn held(database: &TestDatabase) -> i64 {
    task_retry::rows(database, "SELECT COUNT(*) FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id \
        WHERE t.task_type='activity' AND t.status='ready' AND t.available_at=r.cancellation_deadline_at").await
}

/// The next activity, without a wait that a safety net could use.
async fn takes_at_once(app: &Router, token: &Value, way: &str) -> Value {
    eprintln!("{way}: takes the activity");
    let began = Instant::now();
    let task = takes(app, "first", token).await;
    assert!(began.elapsed() < Duration::from_secs(2), "{way}: the activity came after {:?}", began.elapsed());
    task
}

/// The workflow's task once more, after the pause of a failed one.
async fn claims_again(app: &Router, run: &Value) -> Value {
    for _ in 0..200 {
        let task = cooperative_poll(app, "workflow").await;
        if task.is_object() {
            assert_eq!(&task["run_id"], run, "{task}");
            return task;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the workflow never got its task again");
}

fn timer() -> Value {
    json!({"type":"start_timer","delay_seconds":3600})
}

#[tokio::test]
async fn every_answer_to_a_cancellation_puts_the_held_activity_back() {
    for way in ["waits in its own shield", "takes another step", "gets it at another step", "gets it in a scope first",
        "fails first", "loses its lease first", "loses its worker first"] {
        let database = TestDatabase::new().await;
        let runtime = strict(database.open().await.unwrap());
        let app = router(runtime.clone());
        worker(&app).await;
        let first = registers(&app, "first", false).await;
        let run = start(&app, "holds").await["run_id"].clone();
        let task = claim(&app, &run).await;
        let scoped = way == "gets it in a scope first";
        if scoped {
            let scope = opens(&app, &task, 1, "root", false).await;
            let mut inside = timer();
            inside["cancellation_scope_id"] = json!(scope);
            completes(&app, &task, json!([clean(), inside])).await;
        } else if way == "gets it at another step" {
            completes(&app, &task, json!([clean(), timer()])).await;
        } else {
            completes(&app, &task, json!([clean()])).await;
        }
        let request_id = cancel(&app, &database, "holds").await;
        assert_eq!(held(&database).await, 1, "{way}: no poll has to look at it");
        takes_nothing(&app, "first", &first, way).await;
        let mut task = claim(&app, &run).await;
        match way {
            "takes another step" => {
                completes(&app, &task, json!([timer()])).await;
                // The next task brings the cancellation again, at once.
                takes_nothing(&app, "first", &first, "the workflow can still take it at the new step").await;
                waits(&app, &claim(&app, &run).await).await;
            }
            "gets it at another step" => delivers(&app, &task, &request_id, 2).await,
            "gets it in a scope first" => {
                let history = run_history(&app, &json!("holds"), &run).await;
                let requested = &payloads(&history, "CancellationScopeRequested")[0];
                let at = json!({"scope_id":requested["scope_id"],"request_id":requested["request_id"],"sequence":3,"call_kind":"timer"});
                for route in ["prepare", "deliver"] {
                    let (status, body) = call(&app, &task, &format!("cancellation-scopes/{route}"), at.clone()).await;
                    assert_eq!(status, StatusCode::OK, "{route}: {body}");
                }
                takes_nothing(&app, "first", &first, "the run's own cancellation can still end it").await;
                waits(&app, &task).await;
            }
            _ => {
                match way {
                    "fails first" => {
                        let (status, body) = call(&app, &task, "fail", json!({"failure":{"type":"Bug","message":"not yet"}})).await;
                        assert_eq!(status, StatusCode::OK, "{body}");
                    }
                    "loses its lease first" => lose(&database, &task).await,
                    "loses its worker first" => worker(&app).await,
                    _ => {}
                }
                if way != "waits in its own shield" {
                    takes_nothing(&app, "first", &first, way).await;
                    task = claims_again(&app, &run).await;
                }
                waits(&app, &task).await;
            }
        }
        assert_eq!(held(&database).await, 0, "{way}");
        let taken = takes_at_once(&app, &first, way).await;
        does(&app, &taken, &first, "admit", json!({})).await;
        does(&app, &taken, &first, "complete", json!({"result":envelope(Payload::Null)})).await;
        assert_eq!(count(&app, "holds", &run, "ActivityCompleted").await, 1, "{way}");
        let (_, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!(report["repaired_missing_tasks"], 0, "{way}: {report}");
        runtime.close().await;
        database.remove().await;
    }
}

// A run that ends without having had its cancellation takes its waiting
// activity with it.
#[tokio::test]
async fn a_run_that_ends_before_its_answer_leaves_nothing_held() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    for end in ["complete_workflow", "fail_workflow", "continue_as_new", "terminate"] {
        let run = start(&app, end).await["run_id"].clone();
        completes(&app, &claim(&app, &run).await, json!([clean()])).await;
        cancel(&app, &database, end).await;
        assert_eq!(held(&database).await, 1, "{end}");
        if end == "terminate" {
            let (status, body) = request(&app, "POST", "/api/workflows/terminate/terminate", json!({"reason":"stop"})).await;
            assert!(status.is_success(), "{body}");
        } else {
            let command = match end {
                "complete_workflow" => json!({"type":end,"result":envelope(Payload::Null)}),
                "fail_workflow" => json!({"type":end,"exception_type":"CardError","message":"declined"}),
                _ => json!({"type":end}),
            };
            completes(&app, &claim(&app, &run).await, json!([command])).await;
        }
        assert_eq!(held(&database).await, 0, "{end}");
        takes_nothing(&app, "first", &first, end).await;
        assert_eq!(count(&app, end, &run, "ActivityStarted").await, 0, "{end}");
        if end == "continue_as_new" {
            // The new run has the request, and ends with it.
            let (_, next) = request(&app, "GET", &format!("/api/workflows/{end}"), Value::Null).await;
            if next["status"] != "cancelled" {
                let task = claim(&app, &next["run_id"]).await;
                delivers(&app, &task, &task["cancellation_request"]["request_id"], 1).await;
                closes_cancelled(&app, &task).await;
            }
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_held_activity_times_out_on_time() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    for timeout in ["schedule_to_start_timeout", "schedule_to_close_timeout"] {
        let workflow = timeout.replace('_', "-");
        let run = start(&app, &workflow).await["run_id"].clone();
        let mut step = clean();
        step[timeout] = json!(2);
        let task = claim(&app, &run).await;
        let began = Instant::now();
        completes(&app, &task, json!([step])).await;
        let request_id = cancel(&app, &database, &workflow).await;
        assert_eq!(held(&database).await, 1, "{timeout}");
        while count(&app, &workflow, &run, "ActivityTimedOut").await == 0 {
            assert!(began.elapsed() < Duration::from_secs(12), "{timeout}: it never timed out");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(began.elapsed() >= Duration::from_millis(1900), "{timeout}: after {:?}", began.elapsed());
        assert_eq!(held(&database).await, 0, "{timeout}");
        let task = claim(&app, &run).await;
        delivers(&app, &task, &request_id, 2).await;
        closes_cancelled(&app, &task).await;
    }
    runtime.close().await;
    database.remove().await;
}

// One that waits for its next attempt keeps its pause, whatever happens to
// the held one beside it.
#[tokio::test]
async fn a_cancellation_and_its_answer_change_no_pause_before_a_retry() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let run = start(&app, "pausing").await["run_id"].clone();
    let mut step = clean();
    step["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[4]});
    completes(&app, &claim(&app, &run).await, json!([step, step])).await;
    let failing = takes(&app, "first", &first).await;
    does(&app, &failing, &first, "admit", json!({})).await;
    does(&app, &failing, &first, "fail", json!({"failure":{"message":"declined","type":"CardError"}})).await;
    let failed = Instant::now();
    cancel(&app, &database, "pausing").await;
    assert_eq!(held(&database).await, 1, "only the one that could start");
    waits(&app, &claim(&app, &run).await).await;
    let other = takes_at_once(&app, &first, "the other one").await;
    assert_eq!(other["attempt_number"], 1, "{other}");
    takes_nothing(&app, "first", &first, "the pause isn't over").await;
    let retried = takes(&app, "first", &first).await;
    assert_eq!(retried["attempt_number"], 2, "{retried}");
    assert!(failed.elapsed() >= Duration::from_millis(3500), "after {:?}", failed.elapsed());
    runtime.close().await;
    database.remove().await;
}

// If the Server ever forgets one, the look every ten seconds or an operator's
// repair pass puts it back.
#[tokio::test]
async fn a_forgotten_hold_ends_with_the_next_repair_pass() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let run = start(&app, "forgotten").await["run_id"].clone();
    completes(&app, &claim(&app, &run).await, json!([clean()])).await;
    cancel(&app, &database, "forgotten").await;
    let pass = async || request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    pass().await;
    assert_eq!(held(&database).await, 1, "the workflow hasn't answered");
    waits(&app, &claim(&app, &run).await).await;
    database.execute("UPDATE workflow_tasks SET available_at=(SELECT cancellation_deadline_at FROM workflow_runs) WHERE task_type='activity'").await;
    takes_nothing(&app, "first", &first, "held again by hand").await;
    pass().await;
    assert_eq!(held(&database).await, 0);
    takes_at_once(&app, &first, "after the pass").await;
    runtime.close().await;
    database.remove().await;
}

// More activities than one statement holds. One of them must go on.
#[tokio::test]
async fn a_request_holds_every_activity_that_it_may_end() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let run = start(&app, "many").await["run_id"].clone();
    let mut steps = vec![clean(); 120];
    (steps[70]["cancellation_policy"], steps[70]["schedule_to_close_timeout"]) = (json!("abandon"), json!(600));
    completes(&app, &claim(&app, &run).await, json!(steps)).await;
    cancel(&app, &database, "many").await;
    assert_eq!(held(&database).await, 119);
    let task = takes_at_once(&app, &first, "the one that goes on").await;
    does(&app, &task, &first, "admit", json!({})).await;
    does(&app, &task, &first, "heartbeat", json!({})).await;
    takes_nothing(&app, "first", &first, "the others wait").await;
    waits(&app, &claim(&app, &run).await).await;
    assert_eq!(held(&database).await, 0);
    takes_at_once(&app, &first, "the workflow leaves them open").await;
    runtime.close().await;
    database.remove().await;
}

// A task for an update that no worker has yet keeps nothing held, so it doesn't
// hide a forgotten activity either.
#[tokio::test]
async fn a_forgotten_hold_is_found_beside_a_ready_update_task() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let run = start(&app, "beside").await["run_id"].clone();
    completes(&app, &claim(&app, &run).await, json!([clean()])).await;
    cancel(&app, &database, "beside").await;
    waits(&app, &claim(&app, &run).await).await;
    database.execute("UPDATE workflow_tasks SET available_at=(SELECT cancellation_deadline_at FROM workflow_runs) WHERE task_type='activity'").await;
    database.execute("UPDATE workflow_tasks SET status='ready',payload='{\"resume_source_kind\":\"workflow_update\"}' WHERE task_type='workflow'").await;
    assert_eq!(held(&database).await, 1);
    let (status, body) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    assert!(status.is_success(), "{body}");
    assert_eq!(held(&database).await, 0);
    takes_at_once(&app, &first, "after the pass").await;
    runtime.close().await;
    database.remove().await;
}

// The export has the activity's own place in the queue. Another Server derives
// the schedule-to-start timeout from it, and an older one holds nothing.
#[tokio::test]
async fn an_exported_run_leaves_its_hold_behind() {
    let (source_db, target_db) = (TestDatabase::new().await, TestDatabase::new().await);
    let source_runtime = strict(source_db.open().await.unwrap().with_workflow_turn_negotiation());
    let source = router(source_runtime.clone());
    turn_reader(&source).await;
    let run = start(&source, "moves").await["run_id"].clone();
    let mut step = clean();
    step["schedule_to_start_timeout"] = json!(600);
    let task = turn_claim(&source).await;
    turn_completes(&source, &task, json!([step])).await;
    let scheduled = chrono::Utc::now();
    cancel(&source, &source_db, "moves").await;
    assert_eq!(held(&source_db).await, 1);
    let (status, bundle) = request(&source, "GET",
        &format!("/api/workflows/moves/runs/{}/history/export?schema_version=3", run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    let exported = bundle["tasks"].as_array().unwrap().iter().find(|task| task["type"] == "activity").unwrap();
    let available = chrono::DateTime::parse_from_rfc3339(exported["available_at"].as_str().unwrap()).unwrap();
    assert!(available <= scheduled, "{exported}");
    assert_eq!(held(&source_db).await, 1, "the export changes nothing here");

    let target_runtime = strict(target_db.open().await.unwrap().with_workflow_turn_negotiation());
    let target = router(target_runtime.clone());
    let (status, imported) = request(&target, "POST", "/api/workflows/import/history", json!({"bundle":bundle})).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    turn_reader(&target).await;
    let first = registers(&target, "first", false).await;
    let task = turn_claim(&target).await;
    let (status, body) = request_protocol(&target, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let taken = takes_at_once(&target, &first, "on the other Server").await;
    let start_by = chrono::DateTime::parse_from_rfc3339(taken["deadlines"]["schedule_to_start"].as_str().unwrap()).unwrap();
    assert!(start_by <= scheduled + chrono::Duration::seconds(600), "its own timeout: {taken}");
    source_runtime.close().await;
    target_runtime.close().await;
    source_db.remove().await;
    target_db.remove().await;
}

/// A worker that reads the turns which a portable history needs.
async fn turn_reader(app: &Router) {
    let (yes, no) = (json!({"supported":true,"minimum_protocol_version":"1.24"}), json!({"supported":false,"minimum_protocol_version":"1.18"}));
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":"turns","task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation"],
        "capability_manifest":{"local_activities":no,"worker_sessions":no,"sticky_execution":no,"workflow_task_turns":yes}}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn turn_claim(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"turns","task_queue":"test","timeout_seconds":0}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["task"].is_object(), "{body}");
    body["task"].clone()
}

async fn turn_completes(app: &Router, task: &Value, commands: Value) {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(task, commands), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn turn_deliver(app: &Router, task: &Value, request_id: &Value, sequence: i64, call_kind: &str) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":request_id,"sequence":sequence,"call_kind":call_kind}), "1.20").await
}

// Server #2245: a portable history import keeps a pending cancellation with
// the same request ID and cleanup deadline, and lets the target Server deliver it.
#[tokio::test]
async fn a_portable_import_keeps_a_pending_cancellation() {
    let (source_db, target_db) = (TestDatabase::new().await, TestDatabase::new().await);
    let source_runtime = strict(source_db.open().await.unwrap().with_workflow_turn_negotiation());
    let source = router(source_runtime.clone());
    turn_reader(&source).await;
    let run = start(&source, "pending-cancel").await["run_id"].clone();
    let task = turn_claim(&source).await;
    turn_completes(&source, &task, json!([clean()])).await;
    picked_up(&source_db).await;
    let (status, cancelled) = request(&source, "POST", "/api/workflows/pending-cancel/cancel",
        json!({"reason":"stop","cleanup_timeout_seconds":180})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancelled}");
    let expected_request_id = cancelled["cancellation_request"]["request_id"].clone();
    let expected_deadline = cancelled["cancellation_request"]["cleanup_deadline_at"].clone();

    let (status, bundle) = request(&source, "GET",
        &format!("/api/workflows/pending-cancel/runs/{}/history/export?schema_version=3", run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");

    let target_runtime = strict(target_db.open().await.unwrap().with_workflow_turn_negotiation());
    let target = router(target_runtime.clone());
    let (status, imported) = request(&target, "POST", "/api/workflows/import/history", json!({"bundle":bundle})).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    turn_reader(&target).await;
    let task = turn_claim(&target).await;
    assert_eq!(task["resume_source_kind"], "cancellation_request", "{task}");
    assert_eq!(task["cancellation_request"]["request_id"], expected_request_id, "{task}");
    assert_eq!(task["cancellation_request"]["cleanup_deadline_at"], expected_deadline, "{task}");
    assert!(task["cancellation_request"]["delivery_sequence"].is_null(), "{task}");
    assert!(task["cancellation_request"]["delivered_at"].is_null(), "{task}");
    let (status, delivered) = turn_deliver(&target, &task, &expected_request_id, 1, "activity").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, closed) = request_protocol(&target, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(&task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
    source_runtime.close().await;
    target_runtime.close().await;
    source_db.remove().await;
    target_db.remove().await;
}

// Server #2245: a cancellation that was already delivered before export stays
// delivered on the target Server and is not delivered a second time.
#[tokio::test]
async fn a_portable_import_does_not_redeliver_a_cancellation() {
    let (source_db, target_db) = (TestDatabase::new().await, TestDatabase::new().await);
    let source_runtime = strict(source_db.open().await.unwrap().with_workflow_turn_negotiation());
    let source = router(source_runtime.clone());
    turn_reader(&source).await;
    let run = start(&source, "delivered-cancel").await["run_id"].clone();
    let task = turn_claim(&source).await;
    turn_completes(&source, &task, json!([clean()])).await;
    picked_up(&source_db).await;
    let (status, cancelled) = request(&source, "POST", "/api/workflows/delivered-cancel/cancel",
        json!({"reason":"stop","cleanup_timeout_seconds":180})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancelled}");
    let expected_request_id = cancelled["cancellation_request"]["request_id"].clone();
    let expected_deadline = cancelled["cancellation_request"]["cleanup_deadline_at"].clone();

    let task = turn_claim(&source).await;
    let (status, delivered) = turn_deliver(&source, &task, &expected_request_id, 1, "activity").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    turn_completes(&source, &task, json!([clean()])).await;

    let (status, bundle) = request(&source, "GET",
        &format!("/api/workflows/delivered-cancel/runs/{}/history/export?schema_version=3", run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");

    let target_runtime = strict(target_db.open().await.unwrap().with_workflow_turn_negotiation());
    let target = router(target_runtime.clone());
    let (status, imported) = request(&target, "POST", "/api/workflows/import/history", json!({"bundle":bundle})).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    turn_reader(&target).await;
    let first = registers(&target, "first", false).await;
    let cleanup = takes_at_once(&target, &first, "cleanup activity on target").await;
    does(&target, &cleanup, &first, "admit", json!({})).await;
    does(&target, &cleanup, &first, "complete", json!({"result":envelope(Payload::Null)})).await;

    let task = turn_claim(&target).await;
    assert_eq!(task["cancellation_request"]["request_id"], expected_request_id, "{task}");
    assert_eq!(task["cancellation_request"]["cleanup_deadline_at"], expected_deadline, "{task}");
    assert_eq!(task["cancellation_request"]["delivery_sequence"], 1, "{task}");
    assert!(task["cancellation_request"]["delivered_at"].is_string(), "{task}");
    let (status, second) = turn_deliver(&target, &task, &expected_request_id, 2, "activity").await;
    assert_eq!(status, StatusCode::CONFLICT, "{second}");
    assert_eq!(second["reason"], "cancellation_delivery_mismatch", "{second}");
    let (status, closed) = request_protocol(&target, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(&task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
    assert_eq!(count(&target, "delivered-cancel", &run, "CooperativeCancellationDelivered").await, 1);
    source_runtime.close().await;
    target_runtime.close().await;
    source_db.remove().await;
    target_db.remove().await;
}
