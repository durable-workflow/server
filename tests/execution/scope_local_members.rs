use super::*;

// Server #1808 part 2: a prepared local activity as a cancellation scope
// member. Its control prepares the scope's delivery at the member's
// sequence and fences it under the scope's request
// (`PortableLocalActivityControl::observe`); a waiting member holds the
// delivery until its hosting worker's stop receipt.

const PROTOCOL: &str = "1.20";

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

#[tokio::test]
async fn a_requested_scope_fences_its_prepared_local_member_and_waits_for_its_stop() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "prepared_local_activities", "prepared_local_activity_cancellation_policies"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, run) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "scope-local", "workflow_type": "echo",
        "task_queue": "test", "input": [], "business_key": "scope-local"})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    let (status, polled) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "scope-worker", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = polled["task"].clone();
    let (status, opened) = call(&app, &task, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let scope = opened["scope_id"].clone();

    // A member of a scope that was never recorded is refused.
    let descriptor = |scope: &Value| json!({"type": "record_local_activity", "activity_type": "greet", "arguments": envelope(Payload::Long(3)),
        "cancellation_scope_id": scope, "cancellation_policy": "wait_cancellation_completed"});
    let (status, unknown) = call(&app, &task, "local-activities/prepare",
        json!({"sequence": 2, "worker_attempt_id": "member", "descriptor": descriptor(&json!("no-such-scope"))})).await;
    assert_eq!((status, unknown["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_scope_not_recorded")), "{unknown}");
    let (status, prepared) = call(&app, &task, "local-activities/prepare",
        json!({"sequence": 2, "worker_attempt_id": "member", "descriptor": descriptor(&scope)})).await;
    assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{prepared}");
    let attempt = prepared["activity_attempt_id"].as_str().unwrap().to_owned();
    let control_route = format!("local-activities/{attempt}/control");
    let control = |fields: Value| call(&app, &task, &control_route, fields);
    let (status, live) = control(json!({})).await;
    assert_eq!((status, live["active"].clone()), (StatusCode::OK, json!(true)), "{live}");

    let (status, accepted) = request(&app, "POST", "/api/workflows/scope-local/request-cancellation", json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scope_request = events_of(&history, "CancellationScopeRequested")[0]["payload"]["request_id"].clone();

    // The member's control prepares the scope at its sequence and fences it
    // under the scope's request, not the run's; asking again reads that fence.
    let (status, fenced) = control(json!({})).await;
    assert_eq!((status, fenced["reason"].clone(), fenced["fenced"].clone(), fenced["cancellation_scope"]["request_id"].clone()),
        (StatusCode::OK, json!("cancellation_scope_requested"), json!(true), scope_request.clone()), "{fenced}");
    let (status, again) = control(json!({})).await;
    assert_eq!((status, again["cancellation_history_event_id"].clone()), (StatusCode::OK, fenced["cancellation_history_event_id"].clone()), "{again}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let preparation = events_of(&history, "CancellationScopeDeliveryPrepared");
    assert_eq!((preparation.len(), preparation[0]["payload"]["sequence"].clone(), preparation[0]["payload"]["call_kind"].clone()),
        (1, json!(2), json!("local_activity")), "{history}");
    let cancelled = events_of(&history, "ActivityCancelled");
    assert_eq!((cancelled.len(), cancelled[0]["payload"]["cancellation_scope"]["request_id"].clone(), cancelled[0]["payload"]["local_activity"].clone()),
        (1, scope_request.clone(), json!(true)), "{history}");

    // The waiting member holds the scope's delivery until its stop receipt,
    // which names the scope's request.
    let at = json!({"scope_id": scope, "request_id": scope_request, "sequence": 2, "call_kind": "local_activity"});
    let (status, held) = call(&app, &task, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, held["delivered"].clone(), held["reason"].clone()),
        (StatusCode::OK, json!(false), json!("cancellation_scope_activity_stop_not_acknowledged")), "{held}");
    let (status, stopped) = call(&app, &task, &format!("local-activities/{attempt}/acknowledge-cancellation"), json!({"request_id": scope_request})).await;
    assert_eq!((status, stopped["acknowledged"].clone()), (StatusCode::OK, json!(true)), "{stopped}");
    let (status, delivered) = call(&app, &task, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    assert_eq!(delivered["activity_cancellations"][0]["history_event_id"], fenced["cancellation_history_event_id"], "{delivered}");
}
