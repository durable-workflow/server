//! Server #2063: a run is cancelled while its delivery waits for a child or an
//! activity to stop, and a message arrives meanwhile. An update is held back
//! until the run closes, so its open task may not stand in for the workflow's
//! next turn.
use super::*;

const PROTOCOL: &str = "1.20";
const CLEANED_UP: &str = "cleaned up";

async fn workers(app: &Router) {
    let contracts = json!({"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}],"updates":["set"],
        "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}],"update_validators":[],"update_contracts":[{"name":"set","parameters":[]}]}});
    for (worker, queue, kinds) in [("cleanup-worker", "test", "echo"), ("child-worker", "children", "child")] {
        let mut body = json!({"worker_id":worker,"task_queue":queue,"runtime":"python","supported_workflow_types":[kinds],
            "supported_activity_types":["act"],"capabilities":["cooperative_cancellation","workflow_updates","query_tasks"]});
        if kinds == "echo" {
            body["workflow_command_contracts"] = contracts.clone();
        }
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", body, PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

async fn ok(app: &Router, task: &Value, route: &str, extra: Value) -> Value {
    let (status, body) = call(app, task, route, extra).await;
    assert_eq!(status, StatusCode::OK, "{route}: {body}");
    body
}

async fn waits(app: &Router, task: &Value) {
    ok(app, task, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
}

/// The next workflow task on `queue`, if one comes within three seconds.
async fn turn(app: &Router, worker: &str, queue: &str) -> Value {
    for _ in 0..30 {
        let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["task"].is_object() {
            return body["task"].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Value::Null
}

async fn parent_turn(app: &Router) -> Value {
    turn(app, "cleanup-worker", "test").await
}

async fn send(app: &Router, workflow: &str, message: &str) {
    let (path, body) = match message {
        "update" => ("update/set", json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})),
        _ => ("signal/go", json!({"input":envelope(Payload::Array(vec![]))})),
    };
    let (status, answer) = request(app, "POST", &format!("/api/workflows/{workflow}/{path}"), body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{message}: {answer}");
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/request-cancellation"), json!({"cleanup_timeout_seconds":300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

/// Where the parent waits, and in which scope.
struct Wait {
    kind: &'static str,
    scope: Value,
    request: Value,
}

impl Wait {
    fn sequence(&self) -> i64 {
        if self.scope.is_null() { 1 } else { 2 }
    }

    /// Delivers the cancellation in `task`, as a worker does. False when the
    /// delivery still waits; the task is then over.
    async fn deliver(&self, app: &Router, task: &Value) -> bool {
        if self.scope.is_null() {
            let answer = ok(app, task, "deliver-cancellation",
                json!({"request_id":self.request,"sequence":self.sequence(),"call_kind":self.kind})).await;
            return answer["delivered"] == true;
        }
        let history = ok(app, task, "history", json!({"next_history_page_token":"MA=="})).await;
        let request = history["history_events"].as_array().unwrap().iter()
            .find(|event| event["event_type"] == "CancellationScopeRequested").expect("the scope is cancelled")["payload"]["request_id"].clone();
        let at = json!({"scope_id":self.scope,"request_id":request,"sequence":self.sequence(),"call_kind":self.kind});
        ok(app, task, "cancellation-scopes/prepare", at.clone()).await;
        let (status, answer) = call(app, task, "cancellation-scopes/deliver", at).await;
        assert!(matches!(status, StatusCode::OK | StatusCode::CONFLICT), "{answer}");
        let delivered = status == StatusCode::OK && answer["delivered"] == true;
        if !delivered {
            // The worker still has the task and hands it back. One that
            // carries a message may not wait. Its lease ends it.
            let _ = call(app, task, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
        }
        delivered
    }

    /// Runs the parent until its cleanup is over. Says where it stops.
    async fn finish(&self, app: &Router, workflow: &str) -> &'static str {
        loop {
            let task = parent_turn(app).await;
            if task.is_null() {
                return "no turn after the stop";
            }
            if self.deliver(app, &task).await {
                let (status, _) = call(app, &task, "complete", json!({"commands":[{"type":"schedule_activity","activity_type":"act",
                    "arguments":envelope(Payload::Array(vec![]))}]})).await;
                if status != StatusCode::OK {
                    return "the cleanup's first step is refused";
                }
                break;
            }
        }
        redrive::complete_activity(app, &cooperative_poll(app, "activity").await).await;
        loop {
            let task = parent_turn(app).await;
            if task.is_null() {
                return "no turn after the cleanup's step";
            }
            let (status, answer) = call(app, &task, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
            if status == StatusCode::OK {
                assert_eq!(answer["run_status"], "cancelled", "{workflow}: {answer}");
                return CLEANED_UP;
            }
        }
    }
}

/// One run: waits for a child or an activity, in a scope or not, gets
/// `before`, is cancelled, delivers in vain, gets `after`. Then the child or
/// activity ends as `end` says.
async fn case(app: &Router, workflow: &str, kind: &'static str, scoped: bool, before: &[&str], after: &[&str], end: &str) -> &'static str {
    workers(app).await;
    let run = start(app, workflow).await;
    let first = parent_turn(app).await;
    let scope = if scoped { ok(app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone() } else { Value::Null };
    let mut command = if kind == "child" {
        let mut child = child_command(1);
        child["queue"] = json!("children");
        child
    } else {
        json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"start_to_close_timeout":300})
    };
    command["cancellation_policy"] = json!("wait_cancellation_completed");
    if scoped {
        command["cancellation_scope_id"] = scope.clone();
    }
    ok(app, &first, "complete", json!({"commands":[command]})).await;
    let started = if kind == "child" { turn(app, "child-worker", "children").await } else { cooperative_poll(app, "activity").await };
    assert!(started.is_object(), "{workflow}: {started}");
    for message in before {
        send(app, workflow, message).await;
    }
    let wait = Wait { kind, scope, request: cancel(app, workflow).await };
    let task = parent_turn(app).await;
    assert!(!wait.deliver(app, &task).await, "{workflow}: the delivery waits");
    for message in after {
        send(app, workflow, message).await;
    }
    // A Server that offers the message's task now has the delivery tried there.
    for _ in 0..5 {
        let task = cooperative_poll(app, "workflow").await;
        if task.is_null() {
            break;
        }
        assert!(!wait.deliver(app, &task).await, "{workflow}: the delivery still waits");
    }
    let (status, body) = match end {
        "cancelled" => request(app, "POST", &format!("/api/workflows/{}/runs/{}/cancel", started["workflow_id"].as_str().unwrap(),
            started["run_id"].as_str().unwrap()), json!({"reason":"stopped"})).await,
        "completed" => call(app, &started, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await,
        "failed" => call(app, &started, "complete", json!({"commands":[{"type":"fail_workflow","message":"failed"}]})).await,
        _ => activity_cancellation_ack::acknowledge(app, &started["task_id"], &started["activity_attempt_id"], &started["lease_owner"],
            &json!(activity_request(app, &run).await)).await,
    };
    assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
    let outcome = wait.finish(app, workflow).await;
    if outcome == CLEANED_UP {
        // Each update got one outcome, with the run.
        let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
        let of = |kind: &str| history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind)
            .map(|event| event["payload"]["update_id"].clone()).collect::<Vec<_>>();
        let sent = before.iter().chain(after).filter(|message| **message == "update").count();
        assert_eq!((of("UpdateAccepted").len(), of("UpdateApplied").len()), (sent, 0), "{workflow}: {history}");
        assert_eq!(of("UpdateAccepted"), of("UpdateCompleted"), "{workflow}: {history}");
    } else {
        let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({"reason":"next case"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    outcome
}

/// The request that cancelled the run's activity.
async fn activity_request(app: &Router, run: &Value) -> String {
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let cancelled = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityCancelled").expect("the activity is cancelled");
    let requested = history.as_array().unwrap().iter().rev().find(|event| {
        matches!(event["event_type"].as_str(), Some("CooperativeCancellationRequested" | "CancellationScopeRequested")) && event["sequence"].as_i64() < cancelled["sequence"].as_i64()
    }).expect("a request");
    requested["payload"]["request_id"].as_str().or_else(|| requested["payload"]["workflow_command_id"].as_str()).unwrap().to_owned()
}

#[tokio::test]
async fn a_cancelled_run_cleans_up_when_a_message_arrives_before_its_child_or_activity_stops() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let messages: [(&str, &[&str], &[&str]); 7] = [("none", &[], &[]), ("update", &[], &["update"]), ("two-updates", &[], &["update", "update"]),
        ("update-before", &["update"], &[]), ("signal", &[], &["signal"]), ("update-signal", &[], &["update", "signal"]),
        ("signal-update", &[], &["signal", "update"])];
    let mut lost = Vec::new();
    for (kind, ends) in [("child", &["completed", "failed", "cancelled"][..]), ("activity", &["stopped"][..])] {
        for scoped in [false, true] {
            for (name, before, after) in messages {
                for end in ends {
                    let workflow = format!("{kind}-{}-{name}-{end}", if scoped { "scope" } else { "run" });
                    let outcome = case(&app, &workflow, kind, scoped, before, after, end).await;
                    println!("{workflow}: {outcome}");
                    if outcome != CLEANED_UP {
                        lost.push(format!("{workflow}: {outcome}"));
                    }
                }
            }
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
    runtime.close().await;
    database.remove().await;
}

/// A worker holds the update's task when the cancellation is requested, and
/// longer than the child runs. The parent gets its turn anyway, and the
/// update's task doesn't come back.
#[tokio::test]
async fn a_cancelled_run_cleans_up_while_a_worker_holds_an_updates_task() {
    for answers in [true, false] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        workers(&app).await;
        let run = start(&app, "held-task").await;
        let mut child = child_command(1);
        child["queue"] = json!("children");
        child["cancellation_policy"] = json!("wait_cancellation_completed");
        ok(&app, &parent_turn(&app).await, "complete", json!({"commands":[child]})).await;
        let child = turn(&app, "child-worker", "children").await;
        send(&app, "held-task", "update").await;
        let update = parent_turn(&app).await;
        assert!(update["workflow_update_id"].is_string(), "{update}");
        let wait = Wait { kind: "child", scope: Value::Null, request: cancel(&app, "held-task").await };
        assert!(!wait.deliver(&app, &parent_turn(&app).await).await, "the delivery waits");
        ok(&app, &child, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
        let task = parent_turn(&app).await;
        assert!(task.is_object() && !task["workflow_update_id"].is_string(), "the parent has its own turn: {task}");
        if answers {
            let (status, refused) = call(&app, &update, "complete", json!({"commands":[{"type":"complete_update",
                "update_id":update["workflow_update_id"],"result":envelope(Payload::Null)}]})).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("update_queued_behind_wake")), "{refused}");
        } else {
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE id='{}'",
                update["task_id"].as_str().unwrap()))).await;
            assert!(cooperative_poll(&app, "workflow").await.is_null(), "the update isn't delivered again");
        }
        assert_eq!(open_tasks(&database).await, 1, "only the parent's turn is open");
        assert!(wait.deliver(&app, &task).await);
        ok(&app, &task, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(history.as_array().unwrap().iter().filter(|event| event["event_type"] == "UpdateCompleted").count(), 1, "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

async fn open_tasks(database: &TestDatabase) -> i64 {
    task_retry::rows(database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow' AND status IN ('ready','leased')").await
}

/// Queries wait behind a ready workflow task. A held update must not be one:
/// its run stays open for the whole cleanup time.
#[tokio::test]
async fn a_cancelled_run_answers_a_query_while_it_holds_an_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    start(&app, "queried").await;
    let mut child = child_command(1);
    child["queue"] = json!("children");
    child["cancellation_policy"] = json!("wait_cancellation_completed");
    ok(&app, &parent_turn(&app).await, "complete", json!({"commands":[child]})).await;
    let wait = Wait { kind: "child", scope: Value::Null, request: cancel(&app, "queried").await };
    assert!(!wait.deliver(&app, &parent_turn(&app).await).await, "the delivery waits");
    send(&app, "queried", "update").await;
    let asked = tokio::spawn({
        let app = app.clone();
        async move { request(&app, "POST", "/api/workflows/queried/query/state", json!({"input":envelope(Payload::Array(vec![]))})).await }
    });
    let mut offered = Value::Null;
    for _ in 0..30 {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/query-tasks/poll",
            json!({"worker_id":"cleanup-worker","task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["task"].is_object() {
            offered = body["task"].clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    asked.abort();
    assert!(offered.is_object(), "a worker gets the query");
    runtime.close().await;
    database.remove().await;
}

/// The turn that would deliver the cancellation fails, for example because the
/// worker has the wrong code for a moment. It's tried again beside the update.
#[tokio::test]
async fn a_failed_turn_of_a_cancelled_run_is_tried_again_beside_an_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    start(&app, "failed-turn").await;
    ok(&app, &parent_turn(&app).await, "complete", json!({"commands":[{"type":"start_timer","delay_seconds":3600}]})).await;
    send(&app, "failed-turn", "update").await;
    let wait = Wait { kind: "timer", scope: Value::Null, request: cancel(&app, "failed-turn").await };
    let task = parent_turn(&app).await;
    ok(&app, &task, "fail", json!({"failure":{"type":"RuntimeException","message":"not now"}})).await;
    assert_eq!(wait.finish(&app, "failed-turn").await, CLEANED_UP);
    runtime.close().await;
    database.remove().await;
}

/// A shielded wait doesn't see the run's cancellation. The signal it waits for
/// reaches it although an update came first.
#[tokio::test]
async fn a_shielded_signal_wait_of_a_cancelled_run_gets_its_signal_after_an_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    start(&app, "shielded").await;
    let first = parent_turn(&app).await;
    let scope = ok(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root","shield_parent":true})).await["scope_id"].clone();
    ok(&app, &first, "complete", json!({"commands":[{"type":"open_signal_wait","signal_name":"go","cancellation_scope_id":scope}]})).await;
    cancel(&app, "shielded").await;
    waits(&app, &parent_turn(&app).await).await;
    send(&app, "shielded", "update").await;
    send(&app, "shielded", "signal").await;
    let mut kinds = Vec::new();
    for _ in 0..4 {
        let task = parent_turn(&app).await;
        kinds.push(json!([task["workflow_signal_id"].is_string(), task["workflow_update_id"].is_string(), task["resume_source_kind"]]));
        if task.is_null() || task["workflow_signal_id"].is_string() {
            break;
        }
        let commands = json!([{"type":"complete_update","update_id":task["workflow_update_id"],"result":envelope(Payload::Null)}]);
        let _ = call(&app, &task, "complete", json!({"commands":commands})).await;
    }
    assert!(kinds.last().unwrap()[0] == true, "the signal reaches the wait: {kinds:?}");
    runtime.close().await;
    database.remove().await;
}

/// The same for a condition: its timeout wakes the workflow beside an update.
#[tokio::test]
async fn a_shielded_condition_of_a_cancelled_run_times_out_beside_an_update() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    start(&app, "condition").await;
    let first = parent_turn(&app).await;
    let scope = ok(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root","shield_parent":true})).await["scope_id"].clone();
    ok(&app, &first, "complete", json!({"commands":[{"type":"open_condition_wait","condition_key":"never","timeout_seconds":2,
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64)),"cancellation_scope_id":scope}]})).await;
    cancel(&app, "condition").await;
    waits(&app, &parent_turn(&app).await).await;
    send(&app, "condition", "update").await;
    let mut task = Value::Null;
    for _ in 0..3 {
        task = parent_turn(&app).await;
        if task.is_object() {
            break;
        }
    }
    assert!(task.is_object() && task["workflow_update_id"].is_null(), "the workflow gets its turn: {task}");
    runtime.close().await;
    database.remove().await;
}

/// Server 3.74.0 left the update's task open and lost the parent's wake-up.
/// After an upgrade, the first poll closes that task, and the repair pass then
/// finds the run.
#[tokio::test]
async fn a_run_that_an_earlier_server_left_behind_an_update_cleans_up() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let run = start(&app, "left-behind").await;
    let first = parent_turn(&app).await;
    let scope = ok(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone();
    let mut child = child_command(1);
    child["queue"] = json!("children");
    child["cancellation_policy"] = json!("wait_cancellation_completed");
    child["cancellation_scope_id"] = scope.clone();
    ok(&app, &first, "complete", json!({"commands":[child]})).await;
    let child = turn(&app, "child-worker", "children").await;
    send(&app, "left-behind", "update").await;
    let (_, debug) = request(&app, "GET", "/api/workflows/left-behind/debug", Value::Null).await;
    let update = debug["pending_workflow_tasks"][0]["task_id"].clone();
    let wait = Wait { kind: "child", scope, request: cancel(&app, "left-behind").await };
    assert!(!wait.deliver(&app, &parent_turn(&app).await).await, "the delivery waits");
    ok(&app, &child, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' AND status='ready'",
        run["run_id"].as_str().unwrap()))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET status='ready' WHERE id='{}'", update.as_str().unwrap()))).await;
    assert_eq!(open_tasks(&database).await, 1);

    assert!(cooperative_poll(&app, "workflow").await.is_null(), "no worker gets the update's task");
    assert_eq!(open_tasks(&database).await, 0);
    let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(wait.finish(&app, "left-behind").await, CLEANED_UP);
    runtime.close().await;
    database.remove().await;
}

/// A run that nobody cancels: a turn that fails beside an update's open task is
/// tried again, before the update. Each of the two runs once.
#[tokio::test]
async fn a_failed_turn_and_an_update_of_an_ordinary_run_each_run_once_in_order() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let run = start(&app, "ordinary").await;
    let mut child = child_command(1);
    child["queue"] = json!("children");
    ok(&app, &parent_turn(&app).await, "complete", json!({"commands":[child]})).await;
    let child = turn(&app, "child-worker", "children").await;
    send(&app, "ordinary", "update").await;
    ok(&app, &child, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    assert_eq!(open_tasks(&database).await, 2, "the parent's turn is ready beside the update's task");

    let failed = parent_turn(&app).await;
    assert!(failed["workflow_update_id"].is_null(), "{failed}");
    let answer = ok(&app, &failed, "fail", json!({"failure":{"type":"RuntimeException","message":"not now"}})).await;
    assert!(answer["next_task_id"].is_string(), "the turn is tried again: {answer}");
    assert_eq!(open_tasks(&database).await, 2);
    let again = parent_turn(&app).await;
    assert_eq!(again["task_id"], answer["next_task_id"], "the turn comes before the update: {again}");
    ok(&app, &again, "complete", json!({"commands":[{"type":"start_timer","delay_seconds":3600}]})).await;

    let update = parent_turn(&app).await;
    assert!(update["workflow_update_id"].is_string(), "{update}");
    ok(&app, &update, "complete", json!({"commands":[{"type":"complete_update","update_id":update["workflow_update_id"],"result":envelope(Payload::Null)}]})).await;
    assert!(cooperative_poll(&app, "workflow").await.is_null(), "nothing runs twice");
    assert_eq!(open_tasks(&database).await, 0);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let steps = history.as_array().unwrap().iter().filter_map(|event| event["event_type"].as_str())
        .filter(|kind| matches!(*kind, "ChildRunCompleted" | "TimerScheduled" | "UpdateAccepted" | "UpdateApplied" | "UpdateCompleted")).collect::<Vec<_>>();
    assert_eq!(steps, ["UpdateAccepted", "ChildRunCompleted", "TimerScheduled", "UpdateApplied", "UpdateCompleted"], "{history}");
    runtime.close().await;
    database.remove().await;
}
