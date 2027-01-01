//! A child workflow as a member of a mixed all-group (Server #1826): an
//! activity, a timer and a child in one barrier, or a child-only barrier
//! nested in a mixed group. The barrier wakes the parent once every member
//! has closed successfully, at once for a failed member, after every outcome
//! under `settle`, and cancels a child sibling under `cancel_remaining`.
use super::*;

const POLICIES: &str = "parallel_group_policies";

fn frame(kind: &str, base: i64, size: i64, index: i64, policy: Option<&str>) -> Value {
    let prefix = if kind == "child" { "parallel-children" } else { "parallel-calls" };
    let mut frame = json!({"parallel_group_id": format!("{prefix}:{base}:{size}"), "parallel_group_kind": kind,
        "parallel_group_base_sequence": base, "parallel_group_size": size, "parallel_group_index": index});
    if let Some(policy) = policy {
        frame["parallel_group_policy"] = json!(policy);
    }
    frame
}

/// A member as SDKs write it: the innermost frame flattened, then the path.
fn member(mut command: Value, path: Vec<Value>) -> Value {
    for (field, value) in path.last().unwrap().as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!(path);
    command
}

fn activity(value: i64) -> Value {
    json!({"type": "schedule_activity", "activity_type": "echo_activity",
        "arguments": envelope(Payload::Array(vec![Payload::Long(value)]))})
}

fn child(value: i64) -> Value {
    let mut command = child_command(value);
    command["queue"] = json!("children");
    command
}

async fn cooperative_poll(app: &Router, worker: &str, queue: &str, kind: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn cooperative_finish(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
            "commands": commands}), "1.20").await
}

fn timer() -> Value {
    json!({"type": "start_timer", "delay_seconds": 0})
}

/// One mixed group at sequence 1 whose members are the given commands.
fn mixed(policy: Option<&str>, commands: Vec<Value>) -> Value {
    let size = commands.len() as i64;
    json!(commands.into_iter().enumerate()
        .map(|(index, command)| member(command, vec![frame("mixed", 1, size, index as i64, policy)]))
        .collect::<Vec<_>>())
}

fn affinity() -> Value {
    let entry = json!({"supported": false, "minimum_protocol_version": "1.18"});
    json!({"local_activities": entry, "worker_sessions": entry, "sticky_execution": entry})
}

async fn workers(app: &Router, policies: bool) {
    let mut body = json!({"worker_id": "parent-worker", "task_queue": "test", "runtime": "php",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["echo_activity"],
        "capability_manifest": affinity()});
    if policies {
        body["capabilities"] = json!([POLICIES]);
        body["capability_manifest"][POLICIES] = json!({"supported": true, "version": 1,
            "policies": ["propagate", "cancel_remaining", "settle"]});
    }
    let (status, reply) = request_protocol(app, "POST", "/api/worker/register", body, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let (status, reply) = request(app, "POST", "/api/worker/register", json!({"worker_id": "child-worker",
        "task_queue": "children", "runtime": "php", "supported_workflow_types": ["child"],
        "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
}

async fn child_poll(app: &Router) -> Value {
    let (status, body) = request(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "child-worker", "task_queue": "children", "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn ready_parent_tasks(database: &TestDatabase, run: &Value) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id='{}' AND task_type='workflow' AND status='ready'",
        run["run_id"].as_str().unwrap());
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await
}

async fn complete_activity(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "result": envelope(Payload::String("activity-done".into()))})).await
}

async fn fail_activity(app: &Router, task: &Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "failure": {"type": "RuntimeException", "message": "activity member failed", "non_retryable": true}})).await
}

fn fail_child() -> Value {
    json!([{"type": "fail_workflow", "message": "child member failed", "exception_type": "Boom", "exception_class": "Boom"}])
}

fn done(value: i64) -> Value {
    json!([{"type": "complete_workflow", "result": envelope(Payload::Long(value))}])
}

fn events<'a>(history: &'a Value, event_type: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == event_type).collect()
}

async fn wait_for(app: &Router, run: &Value, event_type: &str) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
        if !events(&history, event_type).is_empty() {
            return history;
        }
        assert!(tokio::time::Instant::now() < deadline, "no {event_type} in {history}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A waiting acknowledgment, so a later member's close cannot coalesce into
/// the wakeup the test already consumed.
async fn acknowledge_waiting(app: &Router, task: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
            "failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting on the mixed barrier"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn activity_timer_and_child_wake_the_parent_once_after_every_member_across_a_cold_reopen() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    workers(&app, false).await;
    let run = start(&app, "mixed-child-all").await;
    let initial = poll(&app, "parent-worker", "workflow").await;
    let commands = mixed(None, vec![activity(1), timer(), child(3)]);
    let admitted = finish_task(&app, &initial, commands.clone()).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    assert_eq!(finish_task(&app, &initial, commands.clone()).await.1["recorded"], false);
    let history = wait_for(&app, &run, "TimerFired").await;
    for (event_type, index) in [("ActivityScheduled", 0), ("TimerScheduled", 1), ("ChildWorkflowScheduled", 2)] {
        let scheduled = events(&history, event_type);
        assert_eq!(scheduled.len(), 1, "{event_type}: {history}");
        assert_eq!(scheduled[0]["payload"]["parallel_group_path"], commands[index]["parallel_group_path"], "{event_type}");
        assert_eq!(scheduled[0]["payload"]["parallel_group_id"], "parallel-calls:1:3");
    }
    // The fired timer alone does not wake the parent.
    assert_eq!(ready_parent_tasks(&database, &run).await, 0);
    let task = poll(&app, "parent-worker", "activity").await;
    let completed = complete_activity(&app, &task).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    assert_eq!(ready_parent_tasks(&database, &run).await, 0);
    drop(app);
    first.close().await;

    // A fresh pool reads the open child member back from stored rows.
    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let child_task = child_poll(&app).await;
    assert!(child_task.is_object(), "the child member is claimable after a reopen");
    let closed = finish_task(&app, &child_task, done(3)).await;
    assert_eq!(closed.0, StatusCode::OK, "{}", closed.1);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    let resumed = poll(&app, "parent-worker", "workflow").await;
    assert_eq!(resumed["run_id"], run["run_id"]);
    let delivered = &resumed["history_events"];
    assert_eq!(events(delivered, "ChildRunCompleted")[0]["payload"]["parallel_group_path"], commands[2]["parallel_group_path"]);
    let finished = finish_task(&app, &resumed, done(42)).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    assert!(poll(&app, "parent-worker", "workflow").await.is_null());
    second.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_child_member_wakes_at_once_and_so_does_a_later_activity_success() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app, false).await;
    let run = start(&app, "mixed-child-fail").await;
    let initial = poll(&app, "parent-worker", "workflow").await;
    let admitted = finish_task(&app, &initial, mixed(None, vec![activity(1), child(2)])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let child_task = child_poll(&app).await;
    let failed = finish_task(&app, &child_task, fail_child()).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    let resumed = poll(&app, "parent-worker", "workflow").await;
    assert_eq!(events(&resumed["history_events"], "ChildRunFailed").len(), 1);
    acknowledge_waiting(&app, &resumed).await;
    let task = poll(&app, "parent-worker", "activity").await;
    let completed = complete_activity(&app, &task).await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    assert!(poll(&app, "parent-worker", "workflow").await.is_object(), "the workflow may wait for the activity by itself");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn settle_waits_for_every_outcome_after_a_child_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app, true).await;
    let run = start(&app, "mixed-child-settle").await;
    let initial = poll(&app, "parent-worker", "workflow").await;
    let admitted = finish_task(&app, &initial, mixed(Some("settle"), vec![activity(1), child(2)])).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let child_task = child_poll(&app).await;
    assert_eq!(finish_task(&app, &child_task, fail_child()).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 0, "settle waits for the open activity");
    let task = poll(&app, "parent-worker", "activity").await;
    let failed = fail_activity(&app, &task).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    for event in events(&history, "ChildRunFailed").into_iter().chain(events(&history, "ActivityFailed")) {
        assert_eq!(event["payload"]["parallel_group_policy"], "settle", "{event}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn cancel_remaining_cancels_the_open_child_sibling_and_wakes_once() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let mut body = json!({"worker_id": "cooperative-parent", "task_queue": "test", "runtime": "php",
        "supported_workflow_types": ["echo"], "supported_activity_types": ["echo_activity"],
        "capabilities": [POLICIES, "cooperative_cancellation"], "capability_manifest": affinity()});
    body["capability_manifest"][POLICIES] = json!({"supported": true, "version": 1, "policies": ["cancel_remaining"]});
    let (status, reply) = request_protocol(&app, "POST", "/api/worker/register", body, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let (status, reply) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "cooperative-child",
        "task_queue": "children", "runtime": "php", "supported_workflow_types": ["child"], "supported_activity_types": [],
        "capabilities": ["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let run = start(&app, "mixed-child-cancel-remaining").await;
    let initial = cooperative_poll(&app, "cooperative-parent", "test", "workflow").await;
    let mut cancellable = child(2);
    cancellable["cancellation_policy"] = json!("try_cancel");
    let commands = mixed(Some("cancel_remaining"), vec![activity(1), cancellable]);
    let admitted = cooperative_finish(&app, &initial, commands).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let child_task = cooperative_poll(&app, "cooperative-child", "children", "workflow").await;
    assert!(child_task.is_object(), "the child member started");
    let task = cooperative_poll(&app, "cooperative-parent", "test", "activity").await;
    let failed = fail_activity(&app, &task).await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    // The activity failure records the child sibling's cancellation request
    // under the group's policy, then wakes the parent once.
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let failure = history.as_array().unwrap().iter().position(|event| event["event_type"] == "ActivityFailed").unwrap();
    let request = &history.as_array().unwrap()[failure + 1];
    assert_eq!(request["event_type"], "ChildCancellationRequested", "{history}");
    assert_eq!(request["payload"]["child_workflow_run_id"], child_task["run_id"]);
    assert_eq!(request["payload"]["parallel_group_policy"], "cancel_remaining");
    assert_eq!(request["payload"]["parallel_group_cancellation"]["failed_member_index"], 0);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_child_only_barrier_nested_in_a_mixed_group_is_admitted_and_duplicate_frames_are_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    workers(&app, false).await;
    let run = start(&app, "mixed-nested-children").await;
    let initial = poll(&app, "parent-worker", "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    // all([activity, all([child, child])]): the outer mixed group spans the
    // three leaves; the inner child barrier is its second member.
    let outer = |index| frame("mixed", 1, 3, index, None);
    let nested = vec![
        member(activity(1), vec![outer(0)]),
        member(child(2), vec![outer(1), frame("child", 2, 2, 0, None)]),
        member(child(3), vec![outer(2), frame("child", 2, 2, 1, None)]),
    ];
    let mut duplicate = nested.clone();
    let repeated = duplicate[1]["parallel_group_path"][1].clone();
    duplicate[1]["parallel_group_path"].as_array_mut().unwrap().push(repeated);
    let refused = finish_task(&app, &initial, json!(duplicate)).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);
    let admitted = finish_task(&app, &initial, json!(nested)).await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events(&history, "ChildWorkflowScheduled").len(), 2);
    let first = child_poll(&app).await;
    let second = child_poll(&app).await;
    assert_eq!(finish_task(&app, &first, done(2)).await.0, StatusCode::OK);
    assert_eq!(finish_task(&app, &second, done(3)).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 0, "the activity member is still open");
    let task = poll(&app, "parent-worker", "activity").await;
    assert_eq!(complete_activity(&app, &task).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    runtime.close().await;
    database.remove().await;
}

/// Server #2244: `all([child_a, all([child_b, child_c])])` with the given policy.
fn nested_children_commands(policy: Option<&str>, try_cancel: bool) -> Value {
    let outer = |index| frame("child", 1, 3, index, policy);
    let make = |value: i64| {
        let mut command = child(value);
        if try_cancel {
            command["cancellation_policy"] = json!("try_cancel");
        }
        command
    };
    json!([
        member(make(1), vec![outer(0)]),
        member(make(2), vec![outer(1), frame("child", 2, 2, 0, policy)]),
        member(make(3), vec![outer(2), frame("child", 2, 2, 1, policy)]),
    ])
}

async fn cancel_child_run(app: &Router, child_task: &Value) {
    let workflow_id = child_task["workflow_id"].as_str().unwrap();
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow_id}/cancel"),
        json!({"reason": "cancel nested child", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let request_id = body["cancellation_request"]["request_id"].clone();
    let (status, delivered) = request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", child_task["task_id"].as_str().unwrap()),
        json!({"lease_owner": child_task["lease_owner"], "workflow_task_attempt": child_task["workflow_task_attempt"],
            "request_id": request_id, "sequence": 1, "call_kind": "timer"}), "1.20").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let (status, closed) = cooperative_finish(app, child_task, done(0)).await;
    assert_eq!((status, &closed["run_status"]), (StatusCode::OK, &json!("cancelled")), "{closed}");
}

// Server #2244: a group of children nested inside a group of children works
// across a cold reopen, failing and cancelled children, and propagate,
// cancel_remaining and settle policies.
#[tokio::test]
async fn nested_child_only_barriers_work_across_policies_outcomes_and_cold_reopen() {
    // 1. Cold reopen + all three children succeed (plus invalid mixed-inside-child refused).
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    workers(&app, true).await;
    let run = start(&app, "nested-children-reopen").await;
    let initial = poll(&app, "parent-worker", "workflow").await;
    let invalid_mixed = json!([
        member(child(1), vec![frame("child", 1, 3, 0, None)]),
        member(child(2), vec![frame("child", 1, 3, 1, None), frame("mixed", 2, 2, 0, None)]),
        member(child(3), vec![frame("child", 1, 3, 2, None), frame("mixed", 2, 2, 1, None)]),
    ]);
    let refused = finish_task(&app, &initial, invalid_mixed).await;
    assert_eq!((refused.0, &refused.1["reason"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("development_parallel_group_unqualified")), "{}", refused.1);

    let commands = nested_children_commands(Some("propagate"), false);
    assert_eq!(cooperative_finish(&app, &initial, commands.clone()).await.0, StatusCode::OK);
    let c1 = child_poll(&app).await;
    let c2 = child_poll(&app).await;
    assert_eq!(finish_task(&app, &c1, done(1)).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 0);
    drop(app);
    first.close().await;

    let second = database.open().await.unwrap();
    let app = router(second.clone());
    let c3 = child_poll(&app).await;
    assert_eq!(finish_task(&app, &c2, done(2)).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 0);
    assert_eq!(finish_task(&app, &c3, done(3)).await.0, StatusCode::OK);
    assert_eq!(ready_parent_tasks(&database, &run).await, 1);
    let resumed = poll(&app, "parent-worker", "workflow").await;
    assert_eq!(events(&resumed["history_events"], "ChildRunCompleted").len(), 3);
    assert_eq!(finish_task(&app, &resumed, done(99)).await.0, StatusCode::OK);
    second.close().await;
    database.remove().await;

    // 2. Failing and cancelled children under propagate, cancel_remaining, and settle.
    for (policy, cancelled_outcome) in [
        ("propagate", false),
        ("propagate", true),
        ("cancel_remaining", false),
        ("cancel_remaining", true),
        ("settle", false),
        ("settle", true),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let mut parent_reg = json!({"worker_id": "cooperative-parent", "task_queue": "test", "runtime": "php",
            "supported_workflow_types": ["echo"], "supported_activity_types": ["echo_activity"],
            "capabilities": [POLICIES, "cooperative_cancellation"], "capability_manifest": affinity()});
        parent_reg["capability_manifest"][POLICIES] = json!({"supported": true, "version": 1,
            "policies": ["propagate", "cancel_remaining", "settle"]});
        assert_eq!(request_protocol(&app, "POST", "/api/worker/register", parent_reg, "1.20").await.0, StatusCode::CREATED);
        assert_eq!(request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "cooperative-child",
            "task_queue": "children", "runtime": "php", "supported_workflow_types": ["child"],
            "supported_activity_types": [], "capabilities": ["cooperative_cancellation"]}), "1.20").await.0, StatusCode::CREATED);

        let name = format!("nested-children-{policy}-{}", if cancelled_outcome { "cancel" } else { "fail" });
        let run = start(&app, &name).await;
        let initial = cooperative_poll(&app, "cooperative-parent", "test", "workflow").await;
        let commands = nested_children_commands(Some(policy), policy == "cancel_remaining");
        let (status, body) = cooperative_finish(&app, &initial, commands).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");

        let c1 = cooperative_poll(&app, "cooperative-child", "children", "workflow").await;
        let c2 = cooperative_poll(&app, "cooperative-child", "children", "workflow").await;
        let c3 = cooperative_poll(&app, "cooperative-child", "children", "workflow").await;

        // End an inner-group child (c2) via failure or cancellation.
        if cancelled_outcome {
            cancel_child_run(&app, &c2).await;
        } else {
            assert_eq!(cooperative_finish(&app, &c2, fail_child()).await.0, StatusCode::OK, "{name}");
        }

        if policy == "settle" {
            assert_eq!(ready_parent_tasks(&database, &run).await, 0, "{name}: settle waits for remaining children");
            assert_eq!(cooperative_finish(&app, &c1, done(1)).await.0, StatusCode::OK, "{name}");
            assert_eq!(ready_parent_tasks(&database, &run).await, 0, "{name}: settle still waits for third child");
            assert_eq!(cooperative_finish(&app, &c3, done(3)).await.0, StatusCode::OK, "{name}");
            assert_eq!(ready_parent_tasks(&database, &run).await, 1, "{name}: settle wakes once all three end");
        } else {
            assert_eq!(ready_parent_tasks(&database, &run).await, 1, "{name}: wakes immediately on first error");
            if policy == "cancel_remaining" {
                let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
                let requests = events(&history, "ChildCancellationRequested");
                assert_eq!(requests.len(), 2, "{name}: both outer and inner siblings must be cancelled: {history}");
                for req in &requests {
                    assert_eq!(req["payload"]["parallel_group_policy"], "cancel_remaining", "{name}: {req}");
                }
            }
            let resumed = cooperative_poll(&app, "cooperative-parent", "test", "workflow").await;
            acknowledge_waiting(&app, &resumed).await;
            // The workflow may wait for a later sibling by itself.
            if policy == "propagate" {
                assert_eq!(cooperative_finish(&app, &c1, done(1)).await.0, StatusCode::OK, "{name}");
                assert_eq!(cooperative_finish(&app, &c3, done(3)).await.0, StatusCode::OK, "{name}");
                assert!(cooperative_poll(&app, "cooperative-parent", "test", "workflow").await.is_object(), "{name}");
            }
        }
        runtime.close().await;
        database.remove().await;
    }
}
