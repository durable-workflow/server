//! Server #2063: a run goes on, whatever arrives beside the outcome it waits
//! for.
use super::*;

const PROTOCOL: &str = "1.20";

fn contracts(signals: Value) -> Value {
    json!({"echo":{"signals":signals,"updates":["set"],"update_validators":[],
        "update_contracts":[{"name":"set","parameters":[]}]}})
}

async fn workers(app: &Router) {
    let child = child_command(1)["workflow_type"].clone();
    for (worker, queue, types, declared) in [("cleanup-worker", "test", json!(["echo"]), contracts(json!([]))),
        ("child-worker", "children", json!([child]), json!({}))] {
        let mut body = json!({"worker_id":worker,"task_queue":queue,"runtime":"python","supported_workflow_types":types,
            "supported_activity_types":["act"],"capabilities":["cooperative_cancellation","workflow_updates"]});
        if declared != json!({}) {
            body["workflow_command_contracts"] = declared;
        }
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", body, PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> Value {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    let (status, body) = request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{extra}: {body}");
    body
}

async fn send_update(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/update/set"),
        json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["update_id"].clone()
}

fn settle_update(update: &Value, fails: bool) -> Value {
    if fails {
        json!([{"type":"fail_update","update_id":update,"message":"handler failed"}])
    } else {
        json!([{"type":"complete_update","update_id":update,"result":envelope(Payload::Null)}])
    }
}

/// The members of one group, as `kinds` names them, from `base` on.
fn group(kinds: [&str; 2], base: i64, scope: &Value) -> Value {
    let (prefix, kind) = match kinds {
        ["timer", "timer"] => ("parallel-timers", "timer"),
        ["child", "child"] => ("parallel-children", "child"),
        _ => ("parallel-calls", "mixed"),
    };
    json!(kinds.iter().enumerate().map(|(index, member)| {
        let mut command = match *member {
            "timer" => json!({"type":"start_timer","delay_seconds":3600}),
            "child" => { let mut child = child_command(index as i64); child["queue"] = json!("children"); child }
            _ => json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}),
        };
        let frame = json!({"parallel_group_id":format!("{prefix}:{base}:2"),"parallel_group_kind":kind,
            "parallel_group_base_sequence":base,"parallel_group_size":2,"parallel_group_index":index});
        for (field, value) in frame.as_object().unwrap() {
            command[field] = value.clone();
        }
        command["parallel_group_path"] = json!([frame]);
        if !scope.is_null() {
            command["cancellation_scope_id"] = scope.clone();
        }
        command
    }).collect::<Vec<_>>())
}

fn count(history: &Value, kind: &str) -> usize {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).count()
}

/// The member at `sequence` finishes successfully.
async fn finishes(database: &TestDatabase, app: &Router, run: &Value, kind: &str, sequence: i64) {
    let event = match kind { "timer" => "TimerFired", "child" => "ChildRunCompleted", _ => "ActivityCompleted" };
    let before = count(&run_history(app, &run["workflow_id"], &run["run_id"]).await, event);
    match kind {
        "timer" => database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00' \
            WHERE status='pending' AND sequence={sequence} AND workflow_run_id='{}'", run["run_id"].as_str().unwrap()))).await,
        "child" => {
            let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id":"child-worker","task_queue":"children","timeout_seconds":0}), PROTOCOL).await;
            assert!(status == StatusCode::OK && body["task"].is_object(), "{body}");
            call(app, &body["task"], "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
        }
        _ => redrive::complete_activity(app, &cooperative_poll(app, "activity").await).await,
    }
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while count(&run_history(app, &run["workflow_id"], &run["run_id"]).await, event) == before {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }).await.expect("the member finishes");
}

#[tokio::test]
async fn a_group_continues_when_an_update_arrives_around_its_outcomes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let mut stopped = Vec::new();
    for kinds in [["timer", "timer"], ["timer", "activity"], ["activity", "child"], ["child", "child"]] {
        for scoped in [false, true] {
            // The update arrives before, between or after the two outcomes.
            for arrives in 0..3 {
                for fails in [false, true] {
                    let workflow = format!("{}-{}-{scoped}-{arrives}-{fails}", kinds[0], kinds[1]);
                    let run = start(&app, &workflow).await;
                    let first = cooperative_poll(&app, "workflow").await;
                    let (scope, base) = if scoped {
                        let opened = call(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await;
                        (opened["scope_id"].clone(), 2)
                    } else {
                        (Value::Null, 1)
                    };
                    call(&app, &first, "complete", json!({"commands":group(kinds, base, &scope)})).await;
                    let mut update = Value::Null;
                    for step in 0..3 {
                        if step == arrives {
                            update = send_update(&app, &workflow).await;
                        }
                        if step < 2 {
                            finishes(&database, &app, &run, kinds[step], base + step as i64).await;
                        }
                    }
                    let (mut advanced, mut updated) = (false, false);
                    while !(advanced && updated) {
                        let task = cooperative_poll(&app, "workflow").await;
                        if task.is_null() {
                            break;
                        }
                        assert_eq!(task["run_id"], run["run_id"], "{task}");
                        let mut commands = json!([]);
                        if applied_update(&task) == update {
                            updated = true;
                            commands = settle_update(&update, fails);
                        }
                        let ended = ["TimerFired", "ActivityCompleted", "ChildRunCompleted"].map(|kind| count(&task["history_events"], kind));
                        if !advanced && ended.iter().sum::<usize>() == 2 {
                            advanced = true;
                            commands.as_array_mut().unwrap().push(json!({"type":"open_signal_wait","signal_name":"never"}));
                        }
                        assert_ne!(commands, json!([]), "{workflow}: a task with nothing new");
                        call(&app, &task, "complete", json!({"commands":commands})).await;
                    }
                    if !(advanced && updated) {
                        stopped.push(format!("{workflow} (advanced {advanced}, updated {updated})"));
                    }
                    let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({})).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
            }
        }
    }
    assert!(stopped.is_empty(), "these runs stopped: {stopped:#?}");
    runtime.close().await;
    database.remove().await;
}

fn condition() -> Value {
    json!({"type":"open_condition_wait","condition_key":"ready"})
}

async fn condition_worker(app: &Router) {
    let mut declared = contracts(json!(["go"]));
    declared["echo"]["signal_contracts"] = json!([{"name":"go","parameters":[]}]);
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":["cooperative_cancellation", "workflow_updates"],"workflow_command_contracts":declared}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// An update arrives while a worker names its true condition. The next task
/// holds both.
#[tokio::test]
async fn a_confirmed_condition_continues_when_an_update_is_next() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app).await;
    start(&app, "confirmed").await;
    let first = cooperative_poll(&app, "workflow").await;
    call(&app, &first, "complete", json!({"commands":[condition()]})).await;
    let (status, body) = request(&app, "POST", "/api/workflows/confirmed/signal/go", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let signalled = cooperative_poll(&app, "workflow").await;
    let update = send_update(&app, "confirmed").await;
    call(&app, &signalled, "complete", json!({"commands":[{"type":"resolve_condition_wait","sequence":1}]})).await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!((count(&task["history_events"], "ConditionWaitSatisfied"), applied_update(&task)), (1, update), "{task}");
    runtime.close().await;
    database.remove().await;
}

/// The workflow's own turn, which comes before the update's.
async fn own_turn(app: &Router) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert!(task.is_object() && !applied_update(&task).is_string(), "the workflow has a turn: {task}");
    task
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/request-cancellation"), json!({"cleanup_timeout_seconds":300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

fn update_events<'a>(history: &'a Value, update: &Value) -> Vec<&'a str> {
    history.as_array().unwrap().iter().filter(|event| &event["payload"]["update_id"] == update)
        .map(|event| event["event_type"].as_str().unwrap()).collect()
}

/// Takes the cancellation at the run's timer, answers `update` if the turn
/// has one, cleans up with an activity and closes. An update that arrives
/// during the cleanup stays pending and closes with the run.
async fn cleans_up(app: &Router, run: &Value, request_id: &Value, update: &Value) {
    let turn = cooperative_poll(app, "workflow").await;
    assert_eq!((&turn["cancellation_request"]["request_id"], &applied_update(&turn)), (request_id, update), "{turn}");
    call(app, &turn, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"timer"})).await;
    call(app, &turn, "complete", json!({"commands": answering(&turn, json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}]))})).await;
    let late = send_update(app, run["workflow_id"].as_str().unwrap()).await;
    // The request's own task may still be there. It has nothing new, and the update isn't delivered during cleanup.
    let extra = cooperative_poll(app, "workflow").await;
    if extra.is_object() {
        assert!(applied_updates(&extra).iter().all(|applied| applied == update), "{extra}");
        call(app, &extra, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
    }
    redrive::complete_activity(app, &cooperative_poll(app, "activity").await).await;
    let last = own_turn(app).await;
    let closed = call(app, &last, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(update_events(&history, &late), ["UpdateAccepted", "UpdateCompleted"], "{history}");
}

#[tokio::test]
async fn a_cancellation_gets_its_turn_while_an_update_waits() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let timer = || json!({"commands":[{"type":"start_timer","delay_seconds":3600}]});

    // Both arrived before the task: the workflow gets them together.
    let run = start(&app, "ready").await;
    call(&app, &own_turn(&app).await, "complete", timer()).await;
    let update = send_update(&app, "ready").await;
    let request_id = cancel(&app, "ready").await;
    cleans_up(&app, &run, &request_id, &update).await;

    // A worker has the update's task and answers after the request.
    let run = start(&app, "leased").await;
    call(&app, &own_turn(&app).await, "complete", timer()).await;
    let update = send_update(&app, "leased").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(applied_update(&task), update, "{task}");
    let request_id = cancel(&app, "leased").await;
    call(&app, &task, "complete", json!({"commands": answering(&task, json!([]))})).await;
    cleans_up(&app, &run, &request_id, &Value::Null).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(update_events(&history, &update), ["UpdateAccepted", "UpdateApplied", "UpdateCompleted"], "{history}");
    runtime.close().await;
    database.remove().await;
}

/// The wait is inside a scope, whose cancellation is delivered. The run's own
/// request stays undelivered while the scope cleans up.
#[tokio::test]
async fn an_update_waits_while_a_scope_cleans_up_after_the_runs_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let run = start(&app, "scoped").await;
    let first = own_turn(&app).await;
    let scope = call(&app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone();
    call(&app, &first, "complete", json!({"commands":[{"type":"start_timer","delay_seconds":3600,"cancellation_scope_id":scope}]})).await;
    cancel(&app, "scoped").await;
    let turn = own_turn(&app).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request_id = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap()["payload"]["request_id"].clone();
    let at = json!({"scope_id":scope,"request_id":request_id,"sequence":2,"call_kind":"timer"});
    call(&app, &turn, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(call(&app, &turn, "cancellation-scopes/deliver", at).await["delivered"], true);
    call(&app, &turn, "complete", json!({"commands":[{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}]})).await;
    let update = send_update(&app, "scoped").await;
    // The run's own request, still undelivered, gets a turn. The update doesn't.
    let turn = own_turn(&app).await;
    let waiting = call(&app, &turn, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"cleaning up"}})).await;
    assert_eq!(waiting["outcome"], "waiting_for_history", "{waiting}");
    assert!(cooperative_poll(&app, "workflow").await.is_null(), "the update isn't delivered during cleanup");
    redrive::complete_activity(&app, &cooperative_poll(&app, "activity").await).await;
    let last = own_turn(&app).await;
    call(&app, &last, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(update_events(&history, &update), ["UpdateAccepted", "UpdateCompleted"], "{history}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_stop_that_a_cancellation_waits_for_arrives_while_an_update_waits() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    // The worker says that the activity stopped, or its late result does (#2165).
    for workflow in ["stopped", "finished"] {
        let (_, activity, request_id) = activity_cancellation_ack::cancel_with_policy(&app, workflow,
            json!({"cancellation_policy":"wait_cancellation_completed"})).await;
        let delivering = own_turn(&app).await;
        let (status, held) = activity_cancellation_ack::deliver(&app, &delivering, &request_id).await;
        assert_eq!((status, &held["delivered"]), (StatusCode::OK, &json!(false)), "{workflow}: {held}");
        send_update(&app, workflow).await;
        if workflow == "stopped" {
            let (status, stopped) = activity_cancellation_ack::acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"],
                &activity["lease_owner"], &request_id).await;
            assert_eq!(status, StatusCode::OK, "{stopped}");
        } else {
            let (status, refused) = scope_execution::report(&app, &activity, scope_execution::Outcome::Complete).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{refused}");
        }
        let turn = own_turn(&app).await;
        let (status, delivered) = activity_cancellation_ack::deliver(&app, &turn, &request_id).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {delivered}");
        call(&app, &turn, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    }
    runtime.close().await;
    database.remove().await;
}

/// Server #2129: an update beside a signal's task has no task of its own. The
/// run needs no repair then, although an activity's task is the oldest one
/// that is open.
#[tokio::test]
async fn an_update_beside_a_signals_task_needs_no_repair() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app).await;
    start(&app, "behind").await;
    let first = cooperative_poll(&app, "workflow").await;
    let (status, body) = request(&app, "POST", "/api/workflows/behind/signal/go", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let update = send_update(&app, "behind").await;
    call(&app, &first, "complete", json!({"commands":[
        {"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))},
        {"type":"open_signal_wait","signal_name":"go"}]})).await;
    let open = async || {
        let (_, debug) = request(&app, "GET", "/api/workflows/behind/debug", Value::Null).await;
        assert_eq!(debug["pending_workflow_tasks"].as_array().unwrap().len(), 1, "{debug}");
        (debug["pending_workflow_tasks"][0]["task_id"].clone(), debug["execution"]["liveness_state"].clone())
    };
    let before = open().await;
    assert_eq!(before.1, "workflow_task_ready");
    let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    assert_eq!((status, &report["repaired_missing_tasks"]), (StatusCode::OK, &json!(0)), "{report}");
    assert_eq!(open().await, before);

    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!((&task["task_id"], &applied_update(&task)), (&before.0, &update), "{task}");
    call(&app, &task, "complete", json!({"commands":settle_update(&update, false)})).await;
    runtime.close().await;
    database.remove().await;
}
