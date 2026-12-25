//! Server #2252: a cancellation reaches a workflow that still waits for a group
//! of which a member has already failed. The members that are open then stop.
use super::*;

async fn operate(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
}

/// The workflow has nothing new to do and goes on waiting.
async fn waits(app: &Router, task: &Value) {
    let (status, body) = operate(app, task, "fail", json!({"failure": {"message": "still waiting", "type": "WorkflowTaskWaitingForHistory"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Two members of a group at `base`: what they are, and the group's policy or `select`.
fn members(kinds: [&str; 2], how: &str, base: i64, scope: &Value) -> Value {
    let select = how == "select";
    let (id, kind) = match kinds {
        _ if select => ("select-calls", "mixed"),
        ["child", "child"] => ("parallel-children", "child"),
        ["activity", "activity"] => ("parallel-activities", "activity"),
        _ => ("parallel-calls", "mixed"),
    };
    kinds.iter().zip(0..).map(|(member, index)| {
        let mut frame = json!({"parallel_group_id": format!("{id}:{base}:2"), "parallel_group_kind": kind,
            "parallel_group_base_sequence": base, "parallel_group_size": 2, "parallel_group_index": index});
        let extra = if select {
            json!({"parallel_group_mode": "select", "selection_member_key": format!("m{index}"), "selection_member_index": index,
                "selection_member_base_sequence": base + index, "selection_member_size": 1, "selection_member_kind": member})
        } else if how.is_empty() {
            json!({})
        } else {
            json!({"parallel_group_policy": how})
        };
        frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let mut command = match *member {
            "activity" => json!({"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}),
            "child" => json!({"type": "start_child_workflow", "workflow_type": "kid", "queue": "kids",
                "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))}),
            _ => json!({"type": "start_timer", "delay_seconds": 3600}),
        };
        command.as_object_mut().unwrap().extend(frame.as_object().unwrap().clone());
        command["parallel_group_path"] = json!([frame]);
        if !scope.is_null() {
            command["cancellation_scope_id"] = scope.clone();
        }
        command
    }).collect()
}

async fn worker(app: &Router) {
    let mut manifest = json!({"parallel_group_policies": {"supported": true, "version": 1, "policies": ["propagate", "cancel_remaining", "settle"]}});
    for feature in ["local_activities", "worker_sessions", "sticky_execution"] {
        manifest[feature] = json!({"supported": false, "minimum_protocol_version": "1.18"});
    }
    for (worker, queue, workflow) in [("cleanup-worker", "test", "echo"), ("kid-worker", "kids", "kid")] {
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
            "runtime": "php", "supported_workflow_types": [workflow], "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation", "parallel_group_policies"], "capability_manifest": manifest}), "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

/// Fails the group's first member, as its worker does.
async fn fail_first(app: &Router, kind: &str) {
    if kind == "child" {
        let child = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id": "kid-worker", "task_queue": "kids", "timeout_seconds": 0}), "1.20").await.1["task"].clone();
        assert_eq!(child["workflow_type"], "kid", "{child}");
        let (status, body) = finish_task(app, &child, json!([{"type": "fail_workflow", "message": "broken", "exception_type": "Boom",
            "exception_class": "Boom"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        return;
    }
    let task = cooperative_poll(app, "activity").await;
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"],
            "failure": {"type": "Boom", "message": "broken", "non_retryable": true}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn boundary(how: &str, handle: bool, base: i64) -> Value {
    if how == "select" && handle {
        json!({"sequence": base + 2, "call_kind": "selection_handle", "operation_sequence": base, "operation_sequence_span": 2})
    } else {
        json!({"sequence": base, "call_kind": "parallel", "sequence_span": 2})
    }
}

/// The run's next task that belongs to the parent.
#[track_caller]
fn parent_task(app: &Router) -> impl std::future::Future<Output = Value> + '_ {
    let from = std::panic::Location::caller();
    parent_task_from(app, from)
}

async fn parent_task_from(app: &Router, from: &std::panic::Location<'_>) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(task["workflow_type"], "echo", "{from}: {task}");
    task
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

#[tokio::test]
async fn a_group_with_a_failed_member_takes_the_cancellation_of_its_run_and_of_its_scope() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app).await;
    let mut case = 0;
    for (kinds, how, handle, stopped) in [
        (["activity", "timer"], "settle", false, "TimerCancelled"),
        (["activity", "activity"], "settle", false, "ActivityCancelled"),
        (["child", "child"], "settle", false, "ChildCancellationRequested"),
        (["activity", "timer"], "select", false, "TimerCancelled"),
        (["activity", "timer"], "select", true, "TimerCancelled"),
    ] {
        for scoped in [false, true] {
            // A grouped child can't belong to a scope.
            if scoped && kinds[0] == "child" {
                continue;
            }
            case += 1;
            let name = format!("group-{case}");
            let label = format!("{kinds:?} {how}, handle {handle}, scoped {scoped}");
            let run = start(&app, &name).await;
            let task = parent_task(&app).await;
            let (mut scope, mut base) = (Value::Null, 1);
            if scoped {
                let (status, opened) = operate(&app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
                assert_eq!(status, StatusCode::OK, "{label}: {opened}");
                (scope, base) = (opened["scope_id"].clone(), 2);
            }
            let (status, body) = finish_task(&app, &task, members(kinds, how, base, &scope)).await;
            assert_eq!(status, StatusCode::OK, "{label}: {body}");
            fail_first(&app, kinds[0]).await;
            // The worker sees the failure, and the workflow goes on waiting.
            if how == "select" {
                let task = parent_task(&app).await;
                waits(&app, &task).await;
            }
            let mut at = boundary(how, handle, base);
            at["request_id"] = cancel(&app, &name).await;
            let task = parent_task(&app).await;
            if scoped {
                let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
                at["request_id"] = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested")
                    .unwrap_or_else(|| panic!("{label}: {history}"))["payload"]["request_id"].clone();
                at["scope_id"] = scope;
                let (status, prepared) = operate(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
                assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{label}: {prepared}");
            }
            let route = if scoped { "cancellation-scopes/deliver" } else { "deliver-cancellation" };
            let (status, delivered) = operate(&app, &task, route, at).await;
            assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{label}: {delivered}");
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            let open = history.as_array().unwrap().iter().filter(|event| event["event_type"] == stopped).collect::<Vec<_>>();
            assert_eq!(open.iter().map(|event| &event["payload"]["sequence"]).collect::<Vec<_>>(), [&json!(base + 1)], "{label}: {history}");
            let (status, body) = finish_task(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
            assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{label}: {body}");
        }
    }
}

/// A race is decided by its first failure. A worker whose claim is older than
/// the failure can't know that, so it learns it from its next claim.
#[tokio::test]
async fn a_worker_that_does_not_know_the_failure_yet_delivers_with_its_next_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app).await;
    start(&app, "stale-race").await;
    let task = parent_task(&app).await;
    let mut commands = members(["activity", "timer"], "select", 1, &Value::Null);
    commands.as_array_mut().unwrap().push(json!({"type": "open_signal_wait", "signal_name": "go"}));
    assert_eq!(finish_task(&app, &task, commands).await.0, StatusCode::OK);
    let (status, body) = request(&app, "POST", "/api/workflows/stale-race/signal/go", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let early = parent_task(&app).await;
    fail_first(&app, "activity").await;
    let mut at = boundary("select", false, 1);
    at["request_id"] = cancel(&app, "stale-race").await;
    let (status, refused) = operate(&app, &early, "deliver-cancellation", at.clone()).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_not_eligible")), "{refused}");
    waits(&app, &early).await;
    let next = parent_task(&app).await;
    let (status, delivered) = operate(&app, &next, "deliver-cancellation", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
}

/// A group whose policy lets the first failure decide has passed.
#[tokio::test]
async fn a_group_that_its_first_failure_decided_refuses_the_cancellation() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app).await;
    for how in ["", "propagate"] {
        let name = format!("decided-{how}");
        start(&app, &name).await;
        let task = parent_task(&app).await;
        assert_eq!(finish_task(&app, &task, members(["activity", "timer"], how, 1, &Value::Null)).await.0, StatusCode::OK, "{how}");
        fail_first(&app, "activity").await;
        let mut at = boundary(how, false, 1);
        at["request_id"] = cancel(&app, &name).await;
        let task = parent_task(&app).await;
        let (status, refused) = operate(&app, &task, "deliver-cancellation", at).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_not_eligible")), "{how}: {refused}");
        assert_eq!(finish_task(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await.0, StatusCode::OK);
    }
}
