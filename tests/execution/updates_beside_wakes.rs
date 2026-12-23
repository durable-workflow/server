//! Server #2063: an update's task runs only the update's handler. It doesn't
//! advance the workflow, so no wake-up may be dropped because one is open.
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
async fn a_group_continues_when_an_update_waits_as_its_last_member_finishes() {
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
                        let commands = if task["workflow_update_id"].is_string() {
                            updated = true;
                            settle_update(&update, fails)
                        } else {
                            advanced = true;
                            json!([{"type":"open_signal_wait","signal_name":"never"}])
                        };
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

fn condition(clocked: bool) -> Value {
    let mut open = json!({"type":"open_condition_wait","condition_key":"ready",
        "condition_definition_fingerprint":format!("sha256:{}", "b".repeat(64)),"condition_wait_occurrence_id":"python:condition-wait:0"});
    if clocked {
        open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    }
    open
}

async fn condition_worker(app: &Router, clocked: bool) {
    let mut capabilities = vec!["cooperative_cancellation", "workflow_updates"];
    if clocked {
        capabilities.extend(["condition_wait_input_order", "condition_wait_resolution_clock"]);
    }
    let mut declared = contracts(json!(["go"]));
    declared["echo"]["signal_contracts"] = json!([{"name":"go","parameters":[]}]);
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":capabilities,
        "workflow_command_contracts":declared}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// The first update can make the condition true. The second one's handler
/// fails, and the workflow still has to look at the condition.
#[tokio::test]
async fn a_condition_is_evaluated_after_an_update_when_the_next_update_fails() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app, false).await;
    start(&app, "two-updates").await;
    let first = cooperative_poll(&app, "workflow").await;
    call(&app, &first, "complete", json!({"commands":[condition(false)]})).await;
    let updates = [send_update(&app, "two-updates").await, send_update(&app, "two-updates").await];
    let mut settled = 0;
    let evaluation = loop {
        let task = cooperative_poll(&app, "workflow").await;
        if !task["workflow_update_id"].is_string() {
            break task;
        }
        assert_eq!(task["workflow_update_id"], updates[settled], "{task}");
        call(&app, &task, "complete", json!({"commands":settle_update(&updates[settled], settled == 1)})).await;
        settled += 1;
    };
    assert_eq!(settled, 2);
    assert_eq!(evaluation["resume_source_kind"], "condition_input", "{evaluation}");
    runtime.close().await;
    database.remove().await;
}

/// A worker confirms that the condition holds and records nothing else. The
/// replay after that confirmation isn't the update's task.
#[tokio::test]
async fn a_confirmed_condition_continues_when_an_update_is_next() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app, true).await;
    start(&app, "confirmed").await;
    let first = cooperative_poll(&app, "workflow").await;
    call(&app, &first, "complete", json!({"commands":[condition(true)]})).await;
    let (status, body) = request(&app, "POST", "/api/workflows/confirmed/signal/go", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let signalled = cooperative_poll(&app, "workflow").await;
    let wait = signalled["condition_wait_resolution_clock_wait_id"].clone();
    assert!(wait.is_string(), "{signalled}");
    let update = send_update(&app, "confirmed").await;
    call(&app, &signalled, "complete", json!({"commands":[],"condition_wait_resolution_clock_wait_id":wait})).await;
    let mut updated = false;
    let replay = loop {
        let task = cooperative_poll(&app, "workflow").await;
        if !task["workflow_update_id"].is_string() {
            break task;
        }
        call(&app, &task, "complete", json!({"commands":settle_update(&update, false)})).await;
        updated = true;
    };
    assert!(replay.is_object(), "the workflow never continues after its condition (update done: {updated})");
    runtime.close().await;
    database.remove().await;
}

/// Leaves the run as an earlier Server left it: its wake-up was dropped
/// because the update's task was open, and that task then completed.
async fn stop(database: &TestDatabase, app: &Router, run: &Value, updates: &[(Value, bool)]) {
    for (update, fails) in updates {
        // The wake-up goes before the update, so remove it first.
        database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' \
            AND status='ready' AND id NOT IN (SELECT task_id FROM (SELECT task_id FROM workflow_run_waits WHERE kind='update' AND status='open' \
            AND task_id IS NOT NULL) AS updates)", run["run_id"].as_str().unwrap()))).await;
        let task = cooperative_poll(app, "workflow").await;
        assert_eq!(&task["workflow_update_id"], update, "{task}");
        call(app, &task, "complete", json!({"commands":settle_update(update, *fails)})).await;
    }
    database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' \
        AND status='ready'", run["run_id"].as_str().unwrap()))).await;
    assert!(cooperative_poll(app, "workflow").await.is_null(), "the run is stopped");
}

async fn stopped_group(database: &TestDatabase, app: &Router, workflow: &str, scoped: bool) -> Value {
    let run = start(app, workflow).await;
    let first = cooperative_poll(app, "workflow").await;
    let (scope, base) = if scoped {
        (call(app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone(), 2)
    } else {
        (Value::Null, 1)
    };
    call(app, &first, "complete", json!({"commands":group(["timer", "timer"], base, &scope)})).await;
    finishes(database, app, &run, "timer", base).await;
    let update = send_update(app, workflow).await;
    finishes(database, app, &run, "timer", base + 1).await;
    stop(database, app, &run, &[(update, false)]).await;
    run
}

/// A run waits for its second timer after an update: nothing was lost.
async fn healthy(database: &TestDatabase, app: &Router, workflow: &str) -> Value {
    let run = start(app, workflow).await;
    let first = cooperative_poll(app, "workflow").await;
    let scope = call(app, &first, "cancellation-scopes/open", json!({"sequence":1,"parent_scope_id":"root"})).await["scope_id"].clone();
    call(app, &first, "complete", json!({"commands":group(["timer", "timer"], 2, &scope)})).await;
    finishes(database, app, &run, "timer", 2).await;
    let update = send_update(app, workflow).await;
    let task = cooperative_poll(app, "workflow").await;
    call(app, &task, "complete", json!({"commands":settle_update(&update, false)})).await;
    run
}

async fn continues(app: &Router, run: &Value) {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    let done = call(app, &task, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    assert_eq!(done["run_status"], "completed", "{done}");
}

#[tokio::test]
async fn a_run_that_lost_its_wake_up_continues_after_an_upgrade_a_pass_or_a_repair() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let waiting = healthy(&database, &app, "healthy").await;

    for scoped in [true, false] {
        let run = stopped_group(&database, &app, &format!("pass-{scoped}"), scoped).await;
        let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!((status, &report["missing_run_failures"]), (StatusCode::OK, &json!([])), "{report}");
        continues(&app, &run).await;

        let run = stopped_group(&database, &app, &format!("repair-{scoped}"), scoped).await;
        let (status, repaired) = request(&app, "POST", &format!("/api/workflows/repair-{scoped}/repair"), json!({})).await;
        assert_eq!((status, &repaired["outcome"]), (StatusCode::OK, &json!("repair_dispatched")), "{repaired}");
        continues(&app, &run).await;
    }
    // Repeated passes and a repair leave the healthy run alone.
    for _ in 0..2 {
        let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!((status, &report["repaired_missing_tasks"]), (StatusCode::OK, &json!(0)), "{report}");
    }
    let (status, repaired) = request(&app, "POST", "/api/workflows/healthy/repair", json!({})).await;
    assert_eq!((status, &repaired["outcome"]), (StatusCode::OK, &json!("repair_not_needed")), "{repaired}");
    assert!(cooperative_poll(&app, "workflow").await.is_null());

    // An upgrade: the new Server finds the run without anyone asking.
    let run = stopped_group(&database, &app, "upgrade", true).await;
    runtime.close().await;
    let runtime = database.open().await.unwrap();
    runtime.set_maintenance_repair(true);
    let app = router(runtime.clone());
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let (_, debug) = request(&app, "GET", "/api/workflows/upgrade/debug", Value::Null).await;
            if debug["pending_workflow_tasks"].as_array().is_some_and(|tasks| !tasks.is_empty()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }).await.expect("the new Server wakes the run");
    continues(&app, &run).await;
    let open = run_history(&app, &waiting["workflow_id"], &waiting["run_id"]).await;
    assert_eq!(count(&open, "TimerFired"), 1, "{open}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_condition_that_lost_its_evaluation_or_replay_is_found_by_a_pass() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for clocked in [false, true] {
        condition_worker(&app, clocked).await;
        let workflow = format!("lost-{clocked}");
        let run = start(&app, &workflow).await;
        let first = cooperative_poll(&app, "workflow").await;
        call(&app, &first, "complete", json!({"commands":[condition(clocked)]})).await;
        if clocked {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!([])).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let signalled = cooperative_poll(&app, "workflow").await;
            let wait = signalled["condition_wait_resolution_clock_wait_id"].clone();
            let update = send_update(&app, &workflow).await;
            call(&app, &signalled, "complete", json!({"commands":[],"condition_wait_resolution_clock_wait_id":wait})).await;
            stop(&database, &app, &run, &[(update, false)]).await;
        } else {
            let updates = [(send_update(&app, &workflow).await, false), (send_update(&app, &workflow).await, true)];
            stop(&database, &app, &run, &updates).await;
        }
        let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
        assert_eq!((status, &report["repaired_missing_tasks"]), (StatusCode::OK, &json!(1)), "{clocked}: {report}");
        let evaluation = cooperative_poll(&app, "workflow").await;
        assert_eq!(evaluation["run_id"], run["run_id"], "{clocked}: {evaluation}");
        if !clocked {
            // Still false: the workflow waits again, and no pass wakes it twice.
            call(&app, &evaluation, "complete", json!({"commands":[condition(false)]})).await;
            let (_, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
            assert_eq!(report["repaired_missing_tasks"], 0, "{report}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

/// The embedded engine runs an update's handler and the workflow in one task.
/// In a run imported from it, the workflow has already acted on that update.
#[tokio::test]
async fn an_update_whose_task_also_ran_the_workflow_leaves_no_wake_up_to_find() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app, false).await;
    // The update leads to the next condition, or meets the one it waits for.
    for met in [false, true] {
        let workflow = format!("imported-{met}");
        let run = start(&app, &workflow).await;
        let first = cooperative_poll(&app, "workflow").await;
        call(&app, &first, "complete", json!({"commands":[condition(false)]})).await;
        let update = send_update(&app, &workflow).await;
        let handler = cooperative_poll(&app, "workflow").await;
        assert_eq!(handler["workflow_update_id"], update, "{handler}");
        call(&app, &handler, "complete", json!({"commands":settle_update(&update, false)})).await;
        let mut turn = cooperative_poll(&app, "workflow").await;
        if met {
            call(&app, &turn, "complete", json!({"commands":[condition(false)]})).await;
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!([])).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            turn = cooperative_poll(&app, "workflow").await;
            call(&app, &turn, "complete", json!({"commands":[{"type":"start_timer","delay_seconds":3600}]})).await;
        } else {
            let mut next = condition(false);
            next["condition_key"] = json!("next");
            next["condition_wait_occurrence_id"] = json!("python:condition-wait:1");
            call(&app, &turn, "complete", json!({"commands":[next]})).await;
        }
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(count(&history, "ConditionWaitSatisfied"), usize::from(met), "{history}");
        // Every turn since the update becomes an update's task, as in an export.
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET payload='{{\"resume_source_kind\":\"workflow_update\"}}' \
            WHERE task_type='workflow' AND workflow_run_id='{}' AND id<>'{}'", run["run_id"].as_str().unwrap(), first["task_id"].as_str().unwrap()))).await;
    }
    let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    assert_eq!((status, &report["repaired_missing_tasks"]), (StatusCode::OK, &json!(0)), "{report}");
    assert!(cooperative_poll(&app, "workflow").await.is_null());
    runtime.close().await;
    database.remove().await;
}

/// The workflow's own turn, which comes before the update's.
async fn own_turn(app: &Router) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert!(task.is_object() && !task["workflow_update_id"].is_string(), "the workflow has a turn: {task}");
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

/// Takes the cancellation at the run's timer, cleans up with an activity and
/// closes. The update stays pending meanwhile and closes with the run.
async fn cleans_up(app: &Router, run: &Value, request_id: &Value, update: &Value) {
    let turn = own_turn(app).await;
    assert_eq!(&turn["cancellation_request"]["request_id"], request_id, "{turn}");
    call(app, &turn, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"timer"})).await;
    call(app, &turn, "complete", json!({"commands":[{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}]})).await;
    assert!(cooperative_poll(app, "workflow").await.is_null(), "the update isn't delivered during cleanup");
    redrive::complete_activity(app, &cooperative_poll(app, "activity").await).await;
    let last = own_turn(app).await;
    let closed = call(app, &last, "complete", json!({"commands":[{"type":"complete_workflow","result":envelope(Payload::Null)}]})).await;
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(update_events(&history, update), ["UpdateAccepted", "UpdateCompleted"], "{history}");
}

#[tokio::test]
async fn a_cancellation_gets_its_turn_while_an_update_waits() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let timer = || json!({"commands":[{"type":"start_timer","delay_seconds":3600}]});

    // The update's task is ready when the cancellation is requested.
    let run = start(&app, "ready").await;
    call(&app, &own_turn(&app).await, "complete", timer()).await;
    let update = send_update(&app, "ready").await;
    let request_id = cancel(&app, "ready").await;
    cleans_up(&app, &run, &request_id, &update).await;

    // A worker has the update's task and completes it after the request.
    let run = start(&app, "leased").await;
    call(&app, &own_turn(&app).await, "complete", timer()).await;
    let update = send_update(&app, "leased").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["workflow_update_id"], update, "{task}");
    let request_id = cancel(&app, "leased").await;
    let (status, released) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":settle_update(&update, false)}), PROTOCOL).await;
    assert_eq!((status, &released["reason"], &released["recorded"]),
        (StatusCode::CONFLICT, &json!("update_queued_behind_wake"), &json!(false)), "{released}");
    cleans_up(&app, &run, &request_id, &update).await;

    // An earlier Server left the cancellation without a turn. The update's
    // next completion gives it one.
    let run = start(&app, "stranded").await;
    call(&app, &own_turn(&app).await, "complete", timer()).await;
    let update = send_update(&app, "stranded").await;
    let request_id = cancel(&app, "stranded").await;
    let (_, debug) = request(&app, "GET", "/api/workflows/stranded/debug", Value::Null).await;
    let turn = debug["pending_workflow_tasks"].as_array().unwrap().iter()
        .find(|task| task["workflow_resume_source_kind"] != "workflow_update").expect("the cancellation's turn")["task_id"].clone();
    database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM workflow_tasks WHERE id='{}'", turn.as_str().unwrap()))).await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["workflow_update_id"], update, "{task}");
    let (status, released) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":settle_update(&update, true)}), PROTOCOL).await;
    assert_eq!((status, &released["reason"]), (StatusCode::CONFLICT, &json!("update_queued_behind_wake")), "{released}");
    cleans_up(&app, &run, &request_id, &update).await;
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
    let update = send_update(&app, "scoped").await;
    cancel(&app, "scoped").await;
    let turn = own_turn(&app).await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request_id = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap()["payload"]["request_id"].clone();
    let at = json!({"scope_id":scope,"request_id":request_id,"sequence":2,"call_kind":"timer"});
    call(&app, &turn, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(call(&app, &turn, "cancellation-scopes/deliver", at).await["delivered"], true);
    call(&app, &turn, "complete", json!({"commands":[{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}]})).await;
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
    let (_, activity, request_id) = activity_cancellation_ack::cancel_with_policy(&app, "stopped",
        json!({"cancellation_policy":"wait_cancellation_completed"})).await;
    let delivering = own_turn(&app).await;
    let (status, held) = activity_cancellation_ack::deliver(&app, &delivering, &request_id).await;
    assert_eq!((status, &held["delivered"]), (StatusCode::OK, &json!(false)), "{held}");
    send_update(&app, "stopped").await;
    let (status, stopped) = activity_cancellation_ack::acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"],
        &activity["lease_owner"], &request_id).await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    let turn = own_turn(&app).await;
    let (status, delivered) = activity_cancellation_ack::deliver(&app, &turn, &request_id).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    runtime.close().await;
    database.remove().await;
}

/// Server #2129: an update that waits behind a signal's task has no task of its
/// own yet. The run needs no repair then, although an activity's task is the
/// oldest one that is open.
#[tokio::test]
async fn an_update_that_waits_behind_a_signals_task_needs_no_repair() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    condition_worker(&app, false).await;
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

    let turn = own_turn(&app).await;
    assert_eq!(turn["task_id"], before.0);
    call(&app, &turn, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waits for the activity"}})).await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["workflow_update_id"], update, "{task}");
    call(&app, &task, "complete", json!({"commands":settle_update(&update, false)})).await;
    runtime.close().await;
    database.remove().await;
}
