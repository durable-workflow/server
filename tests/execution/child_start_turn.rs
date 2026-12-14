use super::*;

// Server #966: `start_child_workflow.await: "started"` gives the parent one
// fresh turn in the transaction that commits the child start, while the
// child is still open. The default, `result`, keeps today's task cost.

async fn count(database: &TestDatabase, sql: String) -> i64 {
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await
}

async fn parent_tasks(database: &TestDatabase, run: &Value) -> i64 {
    let run = run.as_str().unwrap();
    count(database, format!("SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id='{run}' AND task_type='workflow'")).await
}

async fn child_calls(database: &TestDatabase, run: &Value) -> i64 {
    let run = run.as_str().unwrap();
    count(database, format!("SELECT COUNT(*) FROM workflow_child_calls WHERE parent_workflow_run_id='{run}'")).await
}

fn child(mode: Option<&str>) -> Value {
    let mut command = json!({"type":"start_child_workflow","workflow_type":"child","queue":"children",
        "arguments":envelope(Payload::Array(vec![]))});
    if let Some(mode) = mode {
        command["await"] = json!(mode);
    }
    command
}

/// `worker` takes parents on the default queue and `child-worker` children
/// on their own, so a parent poll never claims a child.
async fn workers(app: &Router) {
    // The parent worker also takes the `set` update and `finish` signal.
    update_worker(app, "worker").await;
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":"child-worker","task_queue":"children",
        "runtime":"php","supported_workflow_types":["child"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn child_poll(app: &Router) -> Value {
    let (status, body) = request(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"child-worker","task_queue":"children","timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

fn events<'a>(task: &'a Value, kind: &str) -> Vec<&'a Value> {
    task["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_plain_child_terminal_event_is_applied_to_its_parent_turn_once() {
    let source_db = TestDatabase::new().await;
    let target_db = TestDatabase::new().await;
    let source_runtime = source_db.open().await.unwrap().with_workflow_child_inputs();
    let target_storage = target_db.open().await.unwrap();
    let target_runtime = target_storage.clone().with_workflow_turn_replay();
    let source = router(source_runtime.clone());
    let target = router(target_runtime.clone());
    let target_writer = router(target_storage.clone().with_workflow_child_inputs());
    let group_only = router(target_storage.clone().with_workflow_group_inputs());
    let closed_gate = router(target_storage.with_workflow_turn_negotiation());
    let register = async |app: &Router, worker: &str, supports_child_input| {
        let mut request = json!({
            "worker_id":worker,"task_queue":"test","runtime":"go","supported_workflow_types":["echo","child"],
            "capabilities":["query_tasks"],
            "supported_activity_types":[],"capability_manifest":{
                "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"}
            }
        });
        if supports_child_input {
            request["capability_manifest"]["plain_child_turn_inputs"] = json!({"supported":true,"minimum_protocol_version":"1.24"});
        }
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", request, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["server_capabilities"]["plain_child_turn_inputs"]["supported"] == true, supports_child_input);
    };
    let claim = async |app: &Router, worker: &str, poll_id: &str| {
        let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":poll_id}), "1.24").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    let finish = async |app: &Router, task: &Value, commands: Value| {
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let (status, body) = request_protocol(app, "POST", &path, completion(task, commands), "1.24").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let workflow = "tracked-plain-child-parent";
    register(&source, "source", true).await;
    let parent = start(&source, workflow).await;
    let first = claim(&source, "source", "start-parent").await;
    let child_command = json!({"type":"start_child_workflow","workflow_type":"child",
        "arguments":envelope(Payload::Array(vec![]))});
    let child_result = envelope(Payload::Long(7));
    let terminal = json!([{"type":"complete_workflow","result":child_result}]);
    finish(&source, &first, json!([child_command])).await;
    let child = claim(&source, "source", "run-child").await;
    assert_ne!(child["run_id"], parent["run_id"]);
    finish(&source, &child, terminal.clone()).await;

    let route = format!("/api/workflows/{workflow}/runs/{}/history/export?schema_version=3", parent["run_id"].as_str().unwrap());
    let (status, waiting) = request(&source, "GET", &route, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    assert_eq!(waiting["workflow_task_turn_inputs"], json!([]));
    let result = waiting["history_events"].as_array().unwrap().iter()
        .find(|event| event["type"] == "ChildRunCompleted").expect("the parent retained the child result");
    let expected = json!({"history_sequence":result["sequence"],"turn_sequence":2});
    let import_path = "/api/workflows/import/history";
    for ineligible in [&closed_gate, &group_only] {
        let (status, rejected) = request(ineligible, "POST", import_path, json!({"bundle":waiting})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
        workflow_import_fences::refused(&rejected, "turns.child_inputs_unavailable", "plain child input");
    }
    let (status, imported) = request(&target_writer, "POST", import_path, json!({"bundle":waiting})).await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");

    let (_, discovery) = request(&target, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(discovery["worker_protocol"]["server_capabilities"]["plain_child_turn_inputs"]["supported"], true);
    register(&target, "older-reader", false).await;
    register(&target, "target", true).await;
    assert!(claim(&target, "older-reader", "old-pending").await.is_null());
    let other = start(&target, "unmarked-on-the-same-queue").await;
    let unmarked = claim(&target, "older-reader", "old-unmarked").await;
    assert_eq!(unmarked["run_id"], other["run_id"]);
    finish(&target, &unmarked, terminal.clone()).await;

    let resumed = claim(&target, "target", "resumed-parent").await;
    assert_eq!(resumed["run_id"], parent["run_id"]);
    assert_eq!(resumed["workflow_task_pending_input"], expected);
    assert_eq!(resumed["workflow_task_turn_inputs"], json!([]));
    assert_eq!(claim(&target, "target", "resumed-parent").await, resumed);
    let timer = json!([{"type":"start_timer","delay_seconds":0}]);
    assert_eq!(finish(&target, &resumed, timer.clone()).await["recorded"], true);
    assert_eq!(finish(&target, &resumed, timer).await["recorded"], false);
    // Wait for the ordinary timer wake before checking which reader can lease it.
    let timer_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let history = run_history(&target, &parent["workflow_id"], &parent["run_id"]).await;
        if history.as_array().unwrap().iter().any(|event| event["event_type"] == "TimerFired") {
            break;
        }
        assert!(tokio::time::Instant::now() < timer_deadline, "the timer never fired");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(claim(&target, "older-reader", "old-committed").await.is_null());
    let after_timer = claim(&target, "target", "after-timer").await;
    assert_eq!(after_timer["run_id"], parent["run_id"], "{after_timer}");
    assert_eq!(after_timer["workflow_task_turn_inputs"], json!([expected]));
    finish(&target, &after_timer, terminal).await;
    let (status, completed) = request(&target, "GET", &route, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["history_complete"], true);
    assert_eq!(completed["workflow_task_turn_inputs"][0], expected);
    assert_eq!(completed["workflow_task_turn_inputs"].as_array().unwrap().len(), 2);

    let query_app = target.clone();
    let waiting_query = tokio::spawn(async move {
        request(&query_app, "POST", &format!("/api/workflows/{workflow}/query/state"), json!({"input":[1]})).await
    });
    let poll_query = async |worker: &str| {
        let (status, body) = request_protocol(&target, "POST", "/api/worker/query-tasks/poll",
            json!({"worker_id":worker,"task_queue":"test","timeout_seconds":1}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    };
    assert!(poll_query("older-reader").await.is_null());
    let query = poll_query("target").await;
    assert_eq!(query["run_id"], parent["run_id"], "{query}");
    assert_eq!(query["workflow_task_turn_inputs"][0], expected);
    let (status, answered) = request_protocol(&target, "POST",
        &format!("/api/worker/query-tasks/{}/complete", query["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":query["lease_owner"],"query_task_attempt":query["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(7))}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let (status, answer) = waiting_query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");

    drop(closed_gate);
    drop(group_only);
    drop(target_writer);
    drop(target);
    drop(source);
    target_runtime.close().await;
    source_runtime.close().await;
    target_db.remove().await;
    source_db.remove().await;
}

#[tokio::test]
async fn a_started_child_gives_the_parent_a_fresh_turn_while_it_runs() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "turning").await;
    let first = poll(&app, "worker", "workflow").await;
    let mut command = child(Some("started"));
    command["workflow_id"] = json!("order:104-shipment_1");
    let (status, body) = finish_task(&app, &first, json!([command.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"].as_array().unwrap().len(), 2, "the child's task and the parent's turn: {body}");
    assert_eq!(body["server_capabilities"]["child_workflow_start_turn"], true, "{body}");
    assert_eq!(body["server_capabilities"]["child_workflow_explicit_id"], true, "{body}");

    // The turn is a fresh claim on the parent, with the committed identity in
    // its history; the child has not run yet.
    let turn = poll(&app, "worker", "workflow").await;
    assert_eq!((turn["workflow_id"].clone(), turn["run_id"].clone()), (json!("turning"), started["run_id"].clone()), "{turn}");
    assert_ne!(turn["task_id"], first["task_id"]);
    let scheduled = events(&turn, "ChildWorkflowScheduled");
    let run_started = events(&turn, "ChildRunStarted");
    assert_eq!((scheduled.len(), run_started.len()), (1, 1), "{turn}");
    let call = run_started[0]["payload"]["child_call_id"].clone();
    let initial_run = run_started[0]["payload"]["child_workflow_run_id"].clone();
    assert_eq!(scheduled[0]["payload"]["child_call_id"], call);
    assert_eq!(scheduled[0]["payload"]["requested_child_id"], "order:104-shipment_1");
    assert_eq!(run_started[0]["payload"]["child_workflow_instance_id"], "order:104-shipment_1");
    assert!(events(&turn, "ChildRunCompleted").is_empty());

    // A duplicate of the original completion starts no second child and
    // creates no second turn.
    let (status, duplicate) = finish_task(&app, &first, json!([command])).await;
    assert_eq!((status, duplicate["recorded"].clone(), duplicate["reason"].clone()),
        (StatusCode::OK, json!(false), json!("already_completed")), "{duplicate}");
    assert_eq!((child_calls(&database, &started["run_id"]).await, parent_tasks(&database, &started["run_id"]).await), (1, 2));

    // The turn does other work; the parent then waits on the child.
    let (status, body) = finish_task(&app, &turn, json!([{"type":"record_side_effect","result":envelope(Payload::Long(5))}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("waiting")), "{body}");
    assert!(poll(&app, "worker", "workflow").await.is_null(), "no further parent turn before the child resolves");

    // The child continues as new and then completes: the call keeps its
    // identity, and the parent's later turn carries the result.
    let child_first = child_poll(&app).await;
    assert_eq!(child_first["run_id"], initial_run, "{child_first}");
    let (status, body) = finish_task(&app, &child_first, json!([{"type":"continue_as_new"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let child_next = child_poll(&app).await;
    assert_ne!(child_next["run_id"], initial_run);
    assert_eq!(child_next["workflow_id"], "order:104-shipment_1");
    let (status, body) = finish_task(&app, &child_next, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = poll(&app, "worker", "workflow").await;
    assert_eq!(resumed["workflow_id"], "turning", "{resumed}");
    let completed = events(&resumed, "ChildRunCompleted");
    assert_eq!(completed.len(), 1, "{resumed}");
    assert_eq!(completed[0]["payload"]["child_call_id"], call);
    assert_eq!(events(&resumed, "ChildRunStarted")[0]["payload"]["child_workflow_run_id"], initial_run, "the initial run id is frozen");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_id_collision_rolls_back_the_entire_completion_and_preserves_the_lease() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;

    start(&app, "already-reserved").await;
    let holder = poll(&app, "worker", "workflow").await;
    let (status, closed) = finish_task(&app, &holder, json!([{
        "type":"complete_workflow","result":envelope(Payload::Long(7))
    }])).await;
    assert_eq!(status, StatusCode::OK, "{closed}");

    let loser = start(&app, "losing-parent").await;
    let parent = poll(&app, "worker", "workflow").await;
    let mut first = child(None);
    first["workflow_id"] = json!("reusable-after-rollback");
    let mut second = child(None);
    second["workflow_id"] = json!("already-reserved");
    let (status, rejected) = finish_task(&app, &parent, json!([first.clone(), second.clone()])).await;
    assert_eq!((status, &rejected["reason"]), (StatusCode::CONFLICT, &json!("child_workflow_id_unavailable")), "{rejected}");
    assert_eq!(child_calls(&database, &loser["run_id"]).await, 0);
    assert!(child_poll(&app).await.is_null());

    for invalid in [json!(null), json!("an/id"), json!("x".repeat(129)), json!("."), json!("..")] {
        second["workflow_id"] = invalid;
        let (status, rejected) = finish_task(&app, &parent, json!([second.clone()])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    }

    let (status, accepted) = finish_task(&app, &parent, json!([first])).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(child_calls(&database, &loser["run_id"]).await, 1);
    assert_eq!(child_poll(&app).await["workflow_id"], "reusable-after-rollback");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_default_start_adds_no_parent_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    for (workflow, mode) in [("unflagged", None), ("result", Some("result"))] {
        let started = start(&app, workflow).await;
        let first = poll(&app, "worker", "workflow").await;
        assert_eq!(first["workflow_id"], workflow);
        let (status, body) = finish_task(&app, &first, json!([child(mode)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created_task_ids"].as_array().unwrap().len(), 1, "{workflow}: only the child's task: {body}");
        assert_eq!(parent_tasks(&database, &started["run_id"]).await, 1, "{workflow}");
        assert!(poll(&app, "worker", "workflow").await.is_null(), "{workflow}: no parent turn");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn one_turn_for_several_started_children_and_none_when_the_parent_closes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;

    let several = start(&app, "several").await;
    let first = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &first, json!([child(Some("started")), child(Some("started"))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"].as_array().unwrap().len(), 3, "two children and one turn: {body}");
    assert_eq!((child_calls(&database, &several["run_id"]).await, parent_tasks(&database, &several["run_id"]).await), (2, 2));
    let turn = poll(&app, "worker", "workflow").await;
    assert_eq!(events(&turn, "ChildRunStarted").len(), 2, "{turn}");
    assert_eq!(turn["workflow_id"], "several");
    let (status, _) = finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK);

    let closing = start(&app, "closing").await;
    let first = poll(&app, "worker", "workflow").await;
    assert_eq!(first["workflow_id"], "closing");
    let (status, body) = finish_task(&app, &first,
        json!([child(Some("started")), {"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("completed")), "{body}");
    assert_eq!(parent_tasks(&database, &closing["run_id"]).await, 1, "no turn for a closed parent");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_unknown_await_is_refused_before_any_child_and_the_capability_is_advertised() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "refused").await;
    let first = poll(&app, "worker", "workflow").await;
    for command in [child(Some("eventually")), json!({"type":"start_timer","delay_seconds":5,"await":"started"})] {
        let (status, body) = finish_task(&app, &first, json!([command])).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("commands.0.await"), "{body}");
    }
    assert_eq!(child_calls(&database, &started["run_id"]).await, 0);
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["capabilities"]["child_workflow_start_turn"], true, "{info}");
    runtime.close().await;
    database.remove().await;
}

// An update accepted while the parent's task is claimed gets its own task
// at that task's completion. It does not replay the workflow, so it cannot
// stand in for the start turn: the parent gets both. The update is delivered
// after the start turn, so its history never ends at a start no task has
// consumed (Server #1811).
#[tokio::test]
async fn an_update_task_does_not_replace_the_start_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "updated-turn").await;
    let first = poll(&app, "worker", "workflow").await;
    let (status, update) = request(&app, "POST", "/api/workflows/updated-turn/update/set", json!({"input":[5]})).await;
    assert!(status.is_success(), "{update}");
    let (status, body) = finish_task(&app, &first, json!([child(Some("started"))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let root = poll(&app, "worker", "workflow").await;
    assert!(root["workflow_update_id"].is_null(), "the root start turn first: {root}");
    assert_eq!(events(&root, "ChildRunStarted").len(), 1, "{root}");
    assert_eq!(poll(&app, "worker", "workflow").await, Value::Null, "the update waits for the start turn");
    assert_eq!(parent_tasks(&database, &started["run_id"]).await, 3, "the claim, the update task and the turn");
    let (status, body) = finish_task(&app, &root, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let delivered = poll(&app, "worker", "workflow").await;
    assert_eq!(delivered["workflow_update_id"], update["update_id"], "the update task remains: {delivered}");
    runtime.close().await;
    database.remove().await;
}

// A ready root task, here a declared signal's, replays the parent with the
// committed start in its history, so it carries the turn and none is added.
#[tokio::test]
async fn a_ready_root_task_carries_the_start_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "signalled-turn").await;
    let first = poll(&app, "worker", "workflow").await;
    let (status, body) = request(&app, "POST", "/api/workflows/signalled-turn/signal/finish", json!({"input":[1]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = finish_task(&app, &first, json!([child(Some("started"))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(parent_tasks(&database, &started["run_id"]).await, 2, "the signal's task carries the turn: {body}");
    let carried = poll(&app, "worker", "workflow").await;
    assert_eq!(carried["run_id"], started["run_id"]);
    assert_eq!(events(&carried, "ChildRunStarted").len(), 1, "{carried}");
    assert!(poll(&app, "worker", "workflow").await.is_null(), "no second root turn");
    runtime.close().await;
    database.remove().await;
}

// A leased task's worker may have read history before the start, so it is
// not taken as the turn. The fresh turn is delivered once that lease ends.
#[tokio::test]
async fn a_leased_task_does_not_replace_the_start_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "leased-turn").await;
    let first = poll(&app, "worker", "workflow").await;
    let run = started["run_id"].as_str().unwrap();
    // Another root task of the run, claimed elsewhere before the start by a
    // live worker, so its lease is not recovered as abandoned.
    update_worker(&app, "elsewhere").await;
    database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_tasks(id,workflow_run_id,namespace,task_type,status,payload,queue,lease_owner,lease_expires_at,attempt_count,available_at,created_at,updated_at) \
         SELECT '01M6FZZZZZZZZZZZZZZZZZZZZZ',workflow_run_id,namespace,'workflow','leased',payload,queue,'elsewhere','2037-01-01 00:00:00',1,available_at,created_at,updated_at \
         FROM workflow_tasks WHERE id='{}'", first["task_id"].as_str().unwrap()))).await;
    let (status, body) = finish_task(&app, &first, json!([child(Some("started"))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(parent_tasks(&database, &started["run_id"]).await, 3, "the claim, the leased task and a fresh turn: {body}");
    // One live workflow task lease per run (Server #1282): the fresh turn
    // waits until the other lease completes.
    assert!(poll(&app, "worker", "workflow").await.is_null(), "no second live lease of the run");
    database.execute("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id='01M6FZZZZZZZZZZZZZZZZZZZZZ'").await;
    let turn = poll(&app, "worker", "workflow").await;
    assert_eq!(turn["run_id"], json!(run), "a fresh start turn after the leased task: {body}");
    assert_ne!(turn["task_id"], "01M6FZZZZZZZZZZZZZZZZZZZZZ", "not the leased task");
    assert_eq!(events(&turn, "ChildRunStarted").len(), 1, "{turn}");
    runtime.close().await;
    database.remove().await;
}

// The child finishes before the start turn is claimed: the ready turn
// carries the resolution too, with no second task and no stuck parent.
#[tokio::test]
async fn a_child_finishing_before_the_turn_is_claimed_resolves_in_that_turn() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app).await;
    let started = start(&app, "fast-child").await;
    let first = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &first, json!([child(Some("started"))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let child_task = child_poll(&app).await;
    let (status, body) = finish_task(&app, &child_task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(3))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(parent_tasks(&database, &started["run_id"]).await, 2, "the ready turn is the resume too");
    let turn = poll(&app, "worker", "workflow").await;
    assert_eq!((events(&turn, "ChildRunStarted").len(), events(&turn, "ChildRunCompleted").len()), (1, 1), "{turn}");
    let (status, body) = finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Long(3))}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("completed")), "{body}");
    assert!(poll(&app, "worker", "workflow").await.is_null());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn child_start_records_effective_namespace_timeouts_without_changing_the_command_intent() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    let started = start(&app, "bounded-child-parent").await;
    let (status, namespace) = request(&app, "PUT", "/api/namespaces/default", json!({
        "max_workflow_execution_timeout_seconds":1800,
        "max_workflow_run_timeout_seconds":900,
    })).await;
    assert_eq!(status, StatusCode::OK, "{namespace}");
    let parent = poll(&app, "worker", "workflow").await;
    let mut command = child(Some("started"));
    command["run_timeout_seconds"] = json!(1200);
    let (status, completed) = finish_task(&app, &parent, json!([command])).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let parent_history = run_history(&app, &json!("bounded-child-parent"), &started["run_id"]).await;
    let parent = json!({"history_events":parent_history});
    let scheduled = events(&parent, "ChildWorkflowScheduled");
    assert_eq!(scheduled[0]["payload"]["timeout_policy"]["run_timeout_seconds"], 1200);
    assert!(scheduled[0]["payload"]["timeout_policy"]["execution_timeout_seconds"].is_null());
    let child_started = events(&parent, "ChildRunStarted");
    assert_eq!(child_started[0]["payload"]["run_timeout_seconds"], 900);
    assert_eq!(child_started[0]["payload"]["execution_timeout_seconds"], 1800);
    let child = child_poll(&app).await;
    let child_history = events(&child, "WorkflowStarted");
    let limits = &child_started[0]["payload"]["workflow_timeout_limits"];
    assert_eq!(child_history[0]["payload"]["workflow_timeout_limits"], *limits);
    assert_eq!(limits["run"]["clamped"], true);
}
