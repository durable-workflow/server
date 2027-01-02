//! A worker says where its workflow waits, and the Server delivers a
//! cancellation there without a worker (Server #2300).
use super::*;

async fn cooperative(app: &Router) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id": "cleanup-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo", "child"], "supported_activity_types": ["stop-activity"],
        "capabilities": ["cooperative_cancellation"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn activity(policy: &str) -> Value {
    json!({"type": "schedule_activity", "activity_type": "stop-activity", "arguments": envelope(Payload::Array(vec![])),
        "start_to_close_timeout": 300, "heartbeat_timeout": 60, "cancellation_policy": policy})
}

/// Completes a workflow task whose workflow then waits at `point`.
async fn waits(app: &Router, task: &Value, commands: Value, point: Value) -> (StatusCode, Value) {
    let mut body = completion(task, commands);
    body["cancellation_point"] = point;
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await
}

async fn cancel(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason": "stop", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

async fn told_to_stop(app: &Router, activity: &Value) -> bool {
    let (status, beat) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/heartbeat", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": activity["activity_attempt_id"], "lease_owner": activity["lease_owner"]})).await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    beat["cancel_requested"] == true
}

async fn deliver(app: &Router, task: &Value, request_id: &Value, sequence: i64, kind: &str) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "request_id": request_id,
            "sequence": sequence, "call_kind": kind})).await
}

fn kinds(history: &Value) -> Vec<&str> {
    history.as_array().unwrap().iter().filter_map(|event| event["event_type"].as_str())
        .filter(|kind| kind.contains("Cancel")).collect()
}

fn at(sequence: i64, kind: &str) -> Value {
    json!({"sequence": sequence, "call_kind": kind})
}

/// The only worker is busy with the activity that the cancellation should stop.
#[tokio::test]
async fn the_activity_of_a_busy_worker_hears_of_the_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    for (workflow, point, told) in [("says-where", at(1, "activity"), true), ("in-a-shield", Value::Null, false),
        ("wrong-place", at(1, "timer"), false), ("further-on", at(7, "activity"), false)]
    {
        let run = start(&app, workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = waits(&app, &task, json!([activity("try_cancel")]), point).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let busy = cooperative_poll(&app, "activity").await;
        assert!(!told_to_stop(&app, &busy).await, "{workflow}");
        let request_id = cancel(&app, workflow).await;
        assert_eq!(told_to_stop(&app, &busy).await, told, "{workflow}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let delivered = ["CooperativeCancellationRequested", "ActivityCancelled", "CooperativeCancellationDelivered"];
        assert_eq!(kinds(&history), delivered[..if told { 3 } else { 1 }], "{workflow}");

        // The next task has the delivery in its history. A worker that asks for
        // it gets the same answer as before, and history stays as it is.
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = deliver(&app, &task, &request_id, 1, "activity").await;
        assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {body}");
        let after = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(kinds(&after), delivered, "{workflow}");
        if told {
            assert_eq!(after, history, "{workflow}");
        }
        let (status, body) = finish_task(&app, &task, json!([{"type": "record_side_effect", "result": envelope(Payload::Long(1))},
            {"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{workflow}: {body}");
    }
    runtime.close().await;
    database.remove().await;
}

/// The cancellation reaches the activity of a child and of its child, and only
/// a number of runs at once.
#[tokio::test]
async fn children_that_wait_get_theirs_in_the_same_step() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    let child = |id: &str| json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "test", "workflow_id": id,
        "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))}]);
    const RUNS: usize = 34;
    start(&app, "generation-0").await;
    for generation in 1..RUNS {
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = waits(&app, &task, child(&format!("generation-{generation}")), at(1, "child")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    cancel(&app, "generation-0").await;
    let mut delivered = 0;
    for generation in 0..RUNS {
        let (_, run) = request(&app, "GET", &format!("/api/workflows/generation-{generation}"), Value::Null).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let got = kinds(&history).contains(&"CooperativeCancellationDelivered");
        assert_eq!(got, generation < 32, "generation {generation}: {history}");
        assert_eq!(kinds(&history).contains(&"CooperativeCancellationRequested"), generation <= 32, "generation {generation}");
        delivered += usize::from(got);
    }
    assert_eq!(delivered, 32);
    runtime.close().await;
    database.remove().await;
}

/// A step that holds the cancellation until it has stopped holds the Server's
/// delivery, too, and the worker delivers after it.
#[tokio::test]
async fn an_activity_that_has_to_stop_first_holds_the_servers_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    let run = start(&app, "stops-first").await;
    let task = cooperative_poll(&app, "workflow").await;
    let (status, body) = waits(&app, &task, json!([activity("wait_cancellation_completed")]), at(1, "activity")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let busy = cooperative_poll(&app, "activity").await;
    let request_id = cancel(&app, "stops-first").await;
    assert!(told_to_stop(&app, &busy).await);
    assert!(cooperative_poll(&app, "workflow").await.is_null(), "no task before the activity has stopped");
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", busy["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id": busy["activity_attempt_id"], "lease_owner": busy["lease_owner"], "result": envelope(Payload::Long(1))})).await;
    assert!(status.is_success() || status == StatusCode::CONFLICT, "{status} {body}");
    let task = cooperative_poll(&app, "workflow").await;
    let (status, body) = deliver(&app, &task, &request_id, 1, "activity").await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(kinds(&history), ["CooperativeCancellationRequested", "ActivityCancelled", "ActivityCancellationAcknowledged",
        "CooperativeCancellationDelivered"], "{history}");
    runtime.close().await;
    database.remove().await;
}

/// The worker sends the commands that follow an activity with its result, so
/// the workflow moves on without a worker that fetches its task.
#[tokio::test]
async fn an_activity_after_another_hears_of_the_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let entry = json!({"supported": true, "minimum_protocol_version": "1.18"});
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id": "cleanup-worker", "task_queue": "test",
        "runtime": "php", "build_id": "build-1", "supported_workflow_types": ["echo"], "supported_activity_types": ["stop-activity"],
        "capabilities": ["cooperative_cancellation", "sticky_execution", "sticky_history_suffix"],
        "capability_manifest": {"local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
            "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"}, "sticky_execution": entry,
            "sticky_history_suffix": {"supported": true, "minimum_protocol_version": "1.18", "version": 1}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // The run is cancelled during its last activity.
    for (version, activities, last) in [(1, 2, "named"), (1, 3, "named"), (2, 2, "named"), (2, 3, "named"),
        (1, 2, "unnamed"), (2, 2, "unnamed"), (1, 2, "declined"), (2, 2, "declined")]
    {
        let workflow = format!("v{version}-{activities}-{last}");
        let run = start(&app, &workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = waits(&app, &task, json!([activity("try_cancel")]), at(1, "activity")).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let mut busy = cooperative_poll(&app, "activity").await;
        for step in 2..=activities {
            let path = format!("/api/worker/activity-tasks/{}/continuation", busy["task_id"].as_str().unwrap());
            let (status, read) = request(&app, "POST", &format!("{path}/history"),
                json!({"lease_owner": busy["lease_owner"], "activity_attempt_id": busy["activity_attempt_id"]})).await;
            assert_eq!(status, StatusCode::OK, "{workflow}: {read}");
            let mut body = json!({"lease_owner": busy["lease_owner"], "activity_attempt_id": busy["activity_attempt_id"],
                "result": envelope(Payload::Long(1)), "workflow_poll": {"worker_id": "cleanup-worker", "task_queue": "test",
                    "poll_request_id": format!("{workflow}-{step}"), "timeout_seconds": 0},
                "continuation": {"version": version, "history_through_sequence": read["history_through_sequence"],
                    "history_last_event_id": read["history_last_event_id"], "commands": [activity("try_cancel")]}});
            if version == 2 {
                body["continuation"]["sticky_cache"] = json!({"worker_id": busy["lease_owner"], "workflow_id": workflow, "run_id": run["run_id"],
                    "build_id": "build-1", "ttl_seconds": 300, "history_last_sequence": read["history_through_sequence"]});
            }
            let complete = format!("{path}/complete");
            body["continuation"]["cancellation_point"] = at(0, "activity");
            let (status, answer) = published_schemas::in_own_task({
                let (app, complete, body) = (app.clone(), complete.clone(), body.clone());
                async move { request_protocol_with(&app, "POST", &complete, body, "1.20", Some("an invalid cancellation point")).await }
            }).await;
            assert_eq!((status, &answer["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_cancellation_delivery")), "{workflow}: {answer}");
            body["continuation"]["cancellation_point"] = if last == "unnamed" { Value::Null } else { at(step, "activity") };
            if last == "declined" {
                body["continuation"]["history_last_event_id"] = json!("another-event");
            }
            let (status, answer) = published_schemas::in_own_task({
                let app = app.clone();
                async move { request(&app, "POST", &complete, body).await }
            }).await;
            assert_eq!((status, &answer["continuation"]["outcome"]), (StatusCode::OK, &json!(if last == "declined" { "declined" } else { "accepted" })),
                "{workflow}: {answer}");
            if last != "declined" {
                busy = cooperative_poll(&app, "activity").await;
            }
        }
        cancel(&app, &workflow).await;
        if last != "declined" {
            assert_eq!(told_to_stop(&app, &busy).await, last == "named", "{workflow}");
        }
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let delivered: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "CooperativeCancellationDelivered")
            .map(|event| event["payload"]["sequence"].clone()).collect();
        assert_eq!(delivered, if last == "named" { vec![json!(activities)] } else { vec![] }, "{workflow}: {history}");
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({"reason": "done"})).await;
        assert!(status.is_success(), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

/// A step whose stored record is incomplete refuses the delivery. The steps
/// before it, and the child, then hear nothing of it, as with a worker's
/// delivery.
#[tokio::test]
async fn a_refused_delivery_of_the_server_leaves_nothing_behind() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    let run = start(&app, "refused-delivery").await;
    let task = cooperative_poll(&app, "workflow").await;
    let child = json!({"type": "start_child_workflow", "workflow_type": "child", "queue": "test", "workflow_id": "refused-child",
        "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))});
    let mut abandoned = activity("abandon");
    abandoned["schedule_to_close_timeout"] = json!(600);
    let steps: Vec<_> = [activity("try_cancel"), child, abandoned].into_iter().enumerate().map(|(index, mut step)| {
        let group = json!({"parallel_group_id": "parallel-calls:1:3", "parallel_group_kind": "mixed", "parallel_group_base_sequence": 1,
            "parallel_group_size": 3, "parallel_group_index": index});
        step.as_object_mut().unwrap().extend(group.as_object().unwrap().clone());
        step["parallel_group_path"] = json!([group]);
        step
    }).collect();
    let point = json!({"sequence": 1, "call_kind": "parallel", "sequence_span": 3});
    let (status, body) = waits(&app, &task, json!(steps), point.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let busy = cooperative_poll(&app, "activity").await;
    let task = cooperative_poll(&app, "workflow").await;
    assert_eq!(task["workflow_id"], "refused-child", "{task}");
    let (status, body) = waits(&app, &task, json!([{"type": "start_timer", "delay_seconds": 60}]), at(1, "timer")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Without its deadline, an activity can't be abandoned.
    database.execute("UPDATE activity_executions SET schedule_to_close_deadline_at=NULL WHERE sequence=3").await;
    let request_id = cancel(&app, "refused-delivery").await;
    for by_the_worker in [false, true] {
        if by_the_worker {
            let task = cooperative_poll(&app, "workflow").await;
            assert_eq!(task["workflow_id"], "refused-delivery", "{task}");
            let mut body = point.clone();
            for (field, value) in [("lease_owner", &task["lease_owner"]), ("workflow_task_attempt", &task["workflow_task_attempt"]), ("request_id", &request_id)] {
                body[field] = value.clone();
            }
            let (status, answer) = request(&app, "POST",
                &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()), body).await;
            assert_eq!((status, &answer["reason"]), (StatusCode::CONFLICT, &json!("cancellation_activity_abandon_not_supported")), "{answer}");
        }
        assert!(!told_to_stop(&app, &busy).await, "by the worker: {by_the_worker}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(kinds(&history), ["CooperativeCancellationRequested"], "{history}");
        let (_, child) = request(&app, "GET", "/api/workflows/refused-child", Value::Null).await;
        let history = run_history(&app, &child["workflow_id"], &child["run_id"]).await;
        assert!(kinds(&history).is_empty(), "{history}");
    }
    runtime.close().await;
    database.remove().await;
}

/// Only the place of the run's last task counts, and only while the run has no
/// other task. A worker that answers that the workflow waits says it again.
#[tokio::test]
async fn a_place_counts_until_the_next_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    for (workflow, answers, again, expected) in [("woken", false, false, false), ("waits-on", true, true, true), ("now-in-a-shield", true, false, false),
        ("two-servers", true, false, false)] {
        let run = start(&app, workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let waiting = json!([{"type": "open_condition_wait", "condition_key": "ready"}]);
        let (status, body) = waits(&app, &task, waiting, at(1, "condition")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!({"input": envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        if answers {
            let task = cooperative_poll(&app, "workflow").await;
            let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
                "failure": {"type": "WorkflowTaskWaitingForHistory", "message": "Workflow task waiting for scheduled history."}});
            if again {
                body["cancellation_point"] = at(1, "condition");
            }
            let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()), body).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        if workflow == "two-servers" {
            two_clocks::from_two_servers(&database, &task).await;
        }
        cancel(&app, workflow).await;
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(kinds(&history).contains(&"CooperativeCancellationDelivered"), expected, "{workflow}: {history}");
        assert!(cooperative_poll(&app, "workflow").await.is_object(), "{workflow}: the worker gets its task");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_invalid_place_refuses_the_completion() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    start(&app, "invalid-place").await;
    let task = cooperative_poll(&app, "workflow").await;
    for (point, reason) in [(json!([]), "unsupported_request_field"), (json!({"sequence": 0, "call_kind": "timer"}), "invalid_cancellation_delivery"),
        (json!({"sequence": 1, "call_kind": "nap"}), "cancellation_delivery_boundary_not_available"),
        (json!({"sequence": 1, "call_kind": "timer", "request_id": "r"}), "unsupported_request_field"),
        (json!({"sequence": 1, "call_kind": "timer", "scope_id": "s", "awaited": [1]}), "invalid_cancellation_delivery")]
    {
        let mut body = completion(&task, json!([{"type": "start_timer", "delay_seconds": 60}]));
        body["cancellation_point"] = point.clone();
        let (status, answer) = request_protocol_with(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            body, "1.20", Some("an invalid cancellation point")).await;
        assert_eq!((status, &answer["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!(reason)), "{point}: {answer}");
    }
    runtime.close().await;
    database.remove().await;
}

/// The workflow waits outside a scope that is still open.
#[tokio::test]
async fn an_open_scope_beside_the_wait_changes_nothing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    let run = start(&app, "beside-a-scope").await;
    let task = cooperative_poll(&app, "workflow").await;
    let scope = scope_execution::open_scope(&app, &task, 1, "root").await;
    let (status, body) = waits(&app, &task, json!([scope_execution::timer(&scope), activity("try_cancel")]), at(3, "activity")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let busy = cooperative_poll(&app, "activity").await;
    cancel(&app, "beside-a-scope").await;
    assert!(told_to_stop(&app, &busy).await);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(kinds(&history).contains(&"CooperativeCancellationDelivered"), "{history}");
    assert!(cooperative_poll(&app, "workflow").await.is_object());
    runtime.close().await;
    database.remove().await;
}

/// The same in a scope: the scope gets the cancellation from the Server, and
/// the worker delivers the run's own where the scope ends.
#[tokio::test]
async fn a_scope_gets_the_cancellation_without_a_free_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative(&app).await;
    for (workflow, policy, named) in [("scope-named", "try_cancel", true), ("scope-stops-first", "wait_cancellation_completed", true),
        ("scope-in-a-shield", "try_cancel", false)]
    {
        let run = start(&app, workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let scope = scope_execution::open_scope(&app, &task, 1, "root").await;
        let mut command = activity(policy);
        command["cancellation_scope_id"] = json!(scope);
        let point = json!({"scope_id": scope, "sequence": 2, "call_kind": "activity"});
        let (status, body) = waits(&app, &task, json!([command]), if named { point.clone() } else { Value::Null }).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let busy = cooperative_poll(&app, "activity").await;
        let request_id = cancel(&app, workflow).await;
        assert_eq!(told_to_stop(&app, &busy).await, named, "{workflow}");
        if policy != "try_cancel" {
            let path = format!("/api/worker/activity-tasks/{}/complete", busy["task_id"].as_str().unwrap());
            request(&app, "POST", &path, json!({"activity_attempt_id": busy["activity_attempt_id"], "lease_owner": busy["lease_owner"],
                "result": envelope(Payload::Long(1))})).await;
        }
        let task = cooperative_poll(&app, "workflow").await;
        assert_eq!(task["workflow_task_attempt"], 1, "{workflow}: {task}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(kinds(&history).contains(&"CancellationScopeDelivered"), named && policy == "try_cancel", "{workflow}: {history}");
        if !kinds(&history).contains(&"CancellationScopeDelivered") {
            let requested = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap();
            let mut body = point;
            body["request_id"] = requested["payload"]["request_id"].clone();
            for route in ["prepare", "deliver"] {
                let (status, answer) = scope_execution::task_call(&app, &task, &format!("cancellation-scopes/{route}"), body.clone()).await;
                assert_eq!(status, StatusCode::OK, "{workflow} {route}: {answer}");
            }
        }
        let (status, body) = deliver(&app, &task, &request_id, 3, "cancellation_scope").await;
        assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {body}");
        let (status, body) = finish_task(&app, &task, json!([{"type": "record_side_effect", "result": envelope(Payload::Long(1))},
            {"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{workflow}: {body}");
    }
    runtime.close().await;
    database.remove().await;
}
