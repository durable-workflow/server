use super::*;
use scope_execution::{Outcome, PROTOCOL, activity, activity_poll, boundary, cancel, claim, complete, events_of, open_scope, register_scope_workers, report, task_call, timer};

// durable-workflow/.github#904: a run is cancelled while its workflow waits in
// a scope. The scope gets the cancellation first. The run's own one arrives
// where the scope's error leaves the outermost scope, at the next sequence, so
// the step after the scope is a normal cleanup step.

const REFUSED: [&str; 3] = ["cancellation_delivery_not_eligible", "cancellation_delivery_sequence_mismatch", "cancellation_delivery_mismatch"];

async fn request_run(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"reason": "Sold out", "cleanup_timeout_seconds": 300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body["cancellation_request"]["request_id"].clone()
}

async fn exit(app: &Router, task: &Value, request_id: &Value, sequence: i64) -> (StatusCode, Value) {
    task_call(app, task, "deliver-cancellation", json!({"request_id": request_id, "sequence": sequence, "call_kind": "cancellation_scope"})).await
}

/// The Server refuses the delivery and records nothing.
async fn refused(app: &Router, run: &Value, task: &Value, body: Value, reason: &str) {
    assert!(REFUSED.contains(&reason));
    let before = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let (status, answer) = task_call(app, task, "deliver-cancellation", body.clone()).await;
    assert_eq!((status, &answer["delivered"], &answer["reason"]), (StatusCode::CONFLICT, &json!(false), &json!(reason)), "{body}: {answer}");
    assert_eq!(run_history(app, &run["workflow_id"], &run["run_id"]).await, before, "{body}: a refusal records nothing");
}

/// The request that the run's cancellation left for this scope.
async fn scope_request(app: &Router, run: &Value, scope: &str) -> Value {
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let requests = events_of(&history, "CancellationScopeRequested");
    let request = requests.iter().find(|event| event["payload"]["scope_id"] == scope).unwrap_or_else(|| panic!("{scope}: {history}"));
    request["payload"]["request_id"].clone()
}

async fn close(app: &Router, run: &Value, task: &Value, end: Value) -> Value {
    let (status, body) = complete(app, task, json!([end])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    events_of(&history, "WorkflowCancelled")[0]["payload"].clone()
}

#[tokio::test]
async fn the_run_cancellation_arrives_where_the_scope_ends() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_scope_workers(&app).await;
    let run = start(&app, "scope-exit").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([timer(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = request_run(&app, "scope-exit").await;
    let task = claim(&app, "scope-worker", "test").await;
    let at = |sequence: i64, kind: &str| json!({"request_id": request_id, "sequence": sequence, "call_kind": kind});

    // Not before the scope has the cancellation, whether or not it's prepared.
    let inside = boundary(&scope, &scope_request(&app, &run, &scope).await, 2, "timer");
    refused(&app, &run, &task, at(3, "cancellation_scope"), "cancellation_delivery_not_eligible").await;
    let (status, body) = task_call(&app, &task, "cancellation-scopes/prepare", inside.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    refused(&app, &run, &task, at(3, "cancellation_scope"), "cancellation_delivery_not_eligible").await;
    let (status, body) = task_call(&app, &task, "cancellation-scopes/deliver", inside).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");

    // Only at the next sequence, and it has no span and no operation.
    for sequence in [1, 2, 4] {
        refused(&app, &run, &task, at(sequence, "cancellation_scope"), "cancellation_delivery_sequence_mismatch").await;
    }
    for (field, value) in [("sequence_span", 2), ("operation_sequence", 2), ("operation_sequence_span", 2)] {
        let mut body = at(3, "cancellation_scope");
        body[field] = json!(value);
        let (status, answer) = task_call(&app, &task, "deliver-cancellation", body).await;
        assert_eq!((status, &answer["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_cancellation_delivery")), "{field}: {answer}");
    }

    let (status, delivered) = exit(&app, &task, &request_id, 3).await;
    assert_eq!((status, &delivered["delivered"], &delivered["sequence"], &delivered["call_kind"]),
        (StatusCode::OK, &json!(true), &json!(3), &json!("cancellation_scope")), "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let event = &events_of(&history, "CooperativeCancellationDelivered")[0]["payload"];
    assert_eq!((&event["sequence"], &event["call_kind"], &event["workflow_command_id"]), (&json!(3), &json!("cancellation_scope"), &request_id), "{event}");
    assert!(["sequence_span", "operation_sequence", "operation_sequence_span"].iter().all(|field| event.get(field).is_none()), "{event}");

    // Once per run. The same request gets the same answer.
    let (status, again) = exit(&app, &task, &request_id, 3).await;
    assert_eq!((status, &again), (StatusCode::OK, &delivered));
    refused(&app, &run, &task, at(4, "cancellation_scope"), "cancellation_delivery_mismatch").await;
    refused(&app, &run, &task, at(3, "timer"), "cancellation_delivery_mismatch").await;

    // The step after the scope starts, and the run says how many followed.
    let mut cleanup = activity("root");
    cleanup.as_object_mut().unwrap().remove("cancellation_scope_id");
    let (status, body) = complete(&app, &task, json!([cleanup, {"type": "start_timer", "delay_seconds": 3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leased = activity_poll(&app).await;
    assert!(leased.is_object(), "the cleanup step starts");
    let (status, body) = report(&app, &leased, Outcome::Complete).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "ActivityScheduled")[0]["payload"]["sequence"], 4, "{history}");
    let task = claim(&app, "scope-worker", "test").await;
    let closed = close(&app, &run, &task, json!({"type": "complete_workflow", "result": envelope(Payload::Null)})).await;
    let ended = &closed["cancellation_cleanup"];
    assert_eq!((&ended["outcome"], &ended["delivery_sequence"], &ended["steps"]), (&json!("completed"), &json!(3), &json!(2)), "{closed}");
    let (_, described) = request(&app, "GET", "/api/workflows/scope-exit", Value::Null).await;
    assert_eq!(described["cleanup_steps"], 2, "{described}");
    let (_, debug) = request(&app, "GET", &format!("/api/workflows/scope-exit/runs/{}/debug", run["run_id"].as_str().unwrap()), Value::Null).await;
    let node = &debug["cancellation_cascade"]["runs"][0];
    assert_eq!((&node["cleanup"]["steps"], &node["delivery"]["call_kind"]), (&json!(2), &json!("cancellation_scope")), "{node}");
    runtime.close().await;
    database.remove().await;
}

/// A scope that the workflow cancelled itself never received the run's request.
#[tokio::test]
async fn a_scope_with_another_request_does_not_deliver_the_run_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_scope_workers(&app).await;
    let run = start(&app, "own-scope").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([timer(&scope), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim(&app, "scope-worker", "test").await;
    let inside = boundary(&scope, &scope_request(&app, &run, &scope).await, 2, "timer");
    for route in ["prepare", "deliver"] {
        let (status, body) = task_call(&app, &task, &format!("cancellation-scopes/{route}"), inside.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = complete(&app, &task, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = request_run(&app, "own-scope").await;
    let task = claim(&app, "scope-worker", "test").await;
    refused(&app, &run, &task, json!({"request_id": request_id, "sequence": 5, "call_kind": "cancellation_scope"}), "cancellation_delivery_not_eligible").await;
    // It arrives at the wait outside, as for a workflow without a scope.
    let (status, body) = task_call(&app, &task, "deliver-cancellation", json!({"request_id": request_id, "sequence": 4, "call_kind": "timer"})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let closed = close(&app, &run, &task, json!({"type": "fail_workflow", "exception_type": "Cancelled", "message": "cancelled",
        "failure": {"interruption": "cancellation"}})).await;
    let ended = &closed["cancellation_cleanup"];
    assert_eq!((&ended["outcome"], &ended["steps"]), (&json!("completed"), &json!(0)), "{closed}");
    runtime.close().await;
    database.remove().await;
}

/// The inner scope waits until its activity has stopped. Until then no scope
/// has the cancellation, and so the outer one can't pass it on.
#[tokio::test]
async fn a_waiting_inner_scope_holds_the_run_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_scope_workers(&app).await;
    let run = start(&app, "inner-waits").await;
    let first = claim(&app, "scope-worker", "test").await;
    let outer = open_scope(&app, &first, 1, "root").await;
    let inner = open_scope(&app, &first, 2, &outer).await;
    let mut waited = activity(&inner);
    waited["cancellation_policy"] = json!("wait_cancellation_completed");
    waited["start_to_close_timeout"] = json!(300);
    let (status, body) = complete(&app, &first, json!([waited])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let leased = activity_poll(&app).await;
    let request_id = request_run(&app, "inner-waits").await;
    let task = claim(&app, "scope-worker", "test").await;
    let inside = boundary(&inner, &scope_request(&app, &run, &inner).await, 3, "activity");
    let (status, body) = task_call(&app, &task, "cancellation-scopes/prepare", inside.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, held) = task_call(&app, &task, "cancellation-scopes/deliver", inside.clone()).await;
    assert_eq!((status, &held["delivered"], &held["reason"]),
        (StatusCode::OK, &json!(false), &json!("cancellation_scope_activity_stop_not_acknowledged")), "{held}");
    refused(&app, &run, &task, json!({"request_id": request_id, "sequence": 4, "call_kind": "cancellation_scope"}), "cancellation_delivery_not_eligible").await;
    let (status, late) = report(&app, &leased, Outcome::Complete).await;
    assert_eq!((status, &late["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{late}");
    let (status, body) = task_call(&app, &task, "cancellation-scopes/deliver", inside).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let (status, body) = exit(&app, &task, &request_id, 4).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let closed = close(&app, &run, &task, json!({"type": "complete_workflow", "result": envelope(Payload::Null)})).await;
    assert_eq!((&closed["cancellation_cleanup"]["outcome"], &closed["cancellation_cleanup"]["steps"]), (&json!("completed"), &json!(0)), "{closed}");
    runtime.close().await;
    database.remove().await;
}

/// Without a delivery at the exit, what the workflow does after the scope's
/// delivery counts as its steps, too.
#[tokio::test]
async fn steps_count_from_the_first_delivery_in_a_scope() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_scope_workers(&app).await;
    let run = start(&app, "steps-in-scope").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([timer(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    request_run(&app, "steps-in-scope").await;
    let task = claim(&app, "scope-worker", "test").await;
    let inside = boundary(&scope, &scope_request(&app, &run, &scope).await, 2, "timer");
    for route in ["prepare", "deliver"] {
        let (status, body) = task_call(&app, &task, &format!("cancellation-scopes/{route}"), inside.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "commands": [
            {"type": "record_side_effect", "result": envelope(Payload::Null)},
            {"type": "complete_workflow", "result": envelope(Payload::Null)}]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let ended = &events_of(&history, "WorkflowCancelled")[0]["payload"]["cancellation_cleanup"];
    assert_eq!((&ended["outcome"], &ended["steps"]), (&json!("completed"), &json!(1)), "{ended}");
    runtime.close().await;
    database.remove().await;
}
