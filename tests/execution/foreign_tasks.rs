//! Server #2384: a worker gets its tasks, however many others wait in front of
//! them in the same queue.
use super::*;

async fn worker(app: &Router, id: &str, workflows: Value, activities: Value) {
    let unsupported = json!({"supported":false,"minimum_protocol_version":"1.18"});
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":id,"task_queue":"test","runtime":"python",
        "supported_workflow_types":workflows,"supported_activity_types":activities,"capabilities":["worker_sessions","workflow_updates","update_validation_tasks"],
        "capability_manifest":{"local_activities":unsupported,"sticky_execution":unsupported,
            "worker_sessions":{"supported":true,"minimum_protocol_version":"1.18"}}}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn takes(app: &Router, worker: &str, kind: &str, more: Value) -> Value {
    let mut body = json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0});
    body.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"), body, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

fn activity(name: &str, session: Option<&str>) -> Value {
    let mut command = json!({"type":"schedule_activity","activity_type":name,"arguments":envelope(Payload::Array(vec![]))});
    if let Some(session) = session {
        command["worker_session"] = json!({"session_id":session,"max_concurrent_activities":1});
    }
    command
}

async fn starts(app: &Router, id: &str, name: &str) {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id":id,"workflow_type":name,"task_queue":"test"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_worker_gets_its_tasks_behind_many_of_other_types() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "mine", json!(["mine"]), json!(["mine"])).await;
    for index in 0..150 {
        starts(&app, &format!("other-{index}"), if index % 2 == 0 { "other" } else { "Mine" }).await;
    }
    for (id, more) in [("plain", json!({})), ("both-kinds", json!({"task_kinds":["workflow","update_validation"]}))] {
        starts(&app, id, "mine").await;
        let task = takes(&app, "mine", "workflow", more).await;
        assert_eq!(task["workflow_id"], id, "{task}");
        let mut commands = vec![activity("other", None); 150];
        commands.push(activity("mine", None));
        let (status, body) = finish_task(&app, &task, json!(commands)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let task = takes(&app, "mine", "activity", json!({})).await;
        assert_eq!(task["activity_type"], "mine", "{task}");
        assert!(takes(&app, "mine", "activity", json!({})).await.is_null());
        assert!(takes(&app, "mine", "workflow", json!({})).await.is_null());
    }
    // The other workers get theirs when they are back.
    worker(&app, "other", json!(["other"]), json!(["other"])).await;
    assert_eq!(takes(&app, "other", "workflow", json!({})).await["workflow_id"], "other-0");
    assert_eq!(takes(&app, "other", "activity", json!({})).await["activity_type"], "other");
    runtime.close().await;
}

/// Only the claim can find out that a session is full. It gives up after a
/// page, and the next one goes on behind it.
#[tokio::test]
async fn a_full_session_does_not_block_the_tasks_behind_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for id in ["holder", "free"] {
        worker(&app, id, json!(["mine"]), json!(["mine"])).await;
    }
    starts(&app, "sessions", "mine").await;
    let task = takes(&app, "holder", "workflow", json!({})).await;
    let mut commands = vec![activity("mine", Some("gpu")); 250];
    commands.extend([activity("mine", None), activity("mine", None)]);
    let (status, body) = finish_task(&app, &task, json!(commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let held = takes(&app, "holder", "activity", json!({})).await;
    assert_eq!(held["worker_session"]["session_id"], "gpu", "{held}");
    for id in ["free", "holder"] {
        let mut polls = 0;
        let task = loop {
            polls += 1;
            let task = takes(&app, id, "activity", json!({})).await;
            if !task.is_null() {
                break task;
            }
            assert!(polls < 3, "{id}: 249 tasks are in front, and a poll looks at 110");
        };
        assert!(task["worker_session"].is_null(), "{id}: {task}");
        assert_eq!(polls, 3, "{id}");
    }
    // At the end of the queue, a poll starts at the front again.
    let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", held["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":held["activity_attempt_id"],"lease_owner":"holder","result":envelope(Payload::Null)}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = takes(&app, "holder", "activity", json!({})).await;
    assert_eq!(next["worker_session"]["session_id"], "gpu", "{next}");
    runtime.close().await;
}

/// A schedule that buffers waits for its last run, which may take days.
#[tokio::test]
async fn a_buffered_start_does_not_wait_for_other_schedules() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app, "mine", json!(["mine"]), json!([])).await;
    let mut last = Value::Null;
    for index in 0..=100 {
        let schedule = format!("buffers-{index}");
        let (status, body) = request(&app, "POST", "/api/schedules", json!({"schedule_id":schedule,"spec":{"intervals":[{"every":"P1D"}]},
            "action":{"workflow_type":if index == 100 { "mine" } else { "other" },"task_queue":"test"},"overlap_policy":"buffer_one"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        for outcome in ["triggered", "buffered"] {
            let (status, body) = request(&app, "POST", &format!("/api/schedules/{schedule}/trigger"), json!({})).await;
            assert!(status.is_success() && body["outcome"] == outcome, "{status} {body}");
            last = if outcome == "triggered" { body["workflow_id"].clone() } else { last };
        }
    }
    let task = takes(&app, "mine", "workflow", json!({})).await;
    assert_eq!(task["workflow_id"], last, "{task}");
    let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.simulation_maintenance_tick().await.unwrap();
    let next = takes(&app, "mine", "workflow", json!({})).await;
    assert!(next.is_object() && next["workflow_id"] != last, "the buffered start follows at once: {next}");
    runtime.close().await;
}

/// Callers of updates wait for a worker of each type.
#[tokio::test]
async fn a_validation_gets_its_worker_behind_many_of_other_types() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let unsupported = json!({"supported":false,"minimum_protocol_version":"1.18"});
    for name in ["other", "mine"] {
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":name,"task_queue":"test","runtime":"python",
            "supported_workflow_types":[name],"supported_activity_types":[],"capabilities":["workflow_updates","update_validation_tasks"],
            "workflow_command_contracts":{name:{"signals":[],"signal_contracts":[],"queries":[],"query_contracts":[],"updates":["u"],
                "update_contracts":[{"name":"u","parameters":[]}],"update_validators":["u"]}},
            "capability_manifest":{"local_activities":unsupported,"sticky_execution":unsupported,"worker_sessions":unsupported}}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        starts(&app, name, name).await;
        let task = takes(&app, name, "workflow", json!({})).await;
        let (status, body) = finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let mut callers = tokio::task::JoinSet::new();
    let update = |target: &'static str, id: String| {
        let app = app.clone();
        async move { request(&app, "POST", &format!("/api/workflows/{target}/update/u"), json!({"input":[],"request_id":id})).await }
    };
    for index in 0..30 {
        callers.spawn(update("other", format!("other-{index}")));
    }
    let waiting = "SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE status='pending'";
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while task_retry::rows(&database, waiting).await < 30 {
        assert!(tokio::time::Instant::now() < deadline, "30 updates wait for the other worker");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    callers.spawn(update("mine", "mine".into()));
    while task_retry::rows(&database, waiting).await < 31 {
        assert!(tokio::time::Instant::now() < deadline, "the update waits for its worker");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let task = takes(&app, "mine", "update-validation", json!({})).await;
    assert_eq!(task["workflow_id"], "mine", "{task}");
    callers.abort_all();
    runtime.close().await;
}
