use super::*;

// Server #1808 part 2: a prepared local activity as a cancellation scope
// member. Its control stops it under the scope's request, and the worker
// says where the workflow gets the cancellation. A waiting member holds the
// delivery until its hosting worker's stop receipt, which can also come
// before the preparation. Without one it waits as long as for any other step.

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

/// How the wait for the member's stop ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    BeforeThePreparation,
    AfterIt,
    /// The worker never says so.
    Never,
    /// The worker is lost once the member was asked to stop, and the next one
    /// finds only history.
    WorkerLost,
}

#[tokio::test]
async fn a_requested_scope_fences_its_prepared_local_member_and_waits_for_its_stop() {
    for stop in [Stop::BeforeThePreparation, Stop::AfterIt, Stop::Never, Stop::WorkerLost] {
        fences_its_local_member(stop).await;
    }
}

async fn fences_its_local_member(stop: Stop) {
    use steps_before_cancellation::{clean, closes_cancelled, completes, finish_clean};
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "cleanup-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act", "clean"],
        "capabilities": ["cooperative_cancellation", "prepared_local_activities", "prepared_local_activity_cancellation_policies"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, run) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "scope-local", "workflow_type": "echo",
        "task_queue": "test", "input": [], "business_key": "scope-local"})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    let mut task = cooperative_poll(&app, "workflow").await;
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

    let (status, accepted) = request(&app, "POST", "/api/workflows/scope-local/cancel", json!({"cleanup_timeout_seconds": if stop == Stop::Never { 6 } else { 60 }})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scope_request = events_of(&history, "CancellationScopeRequested")[0]["payload"]["request_id"].clone();

    // The member's control fences it
    // under the scope's request, not the run's; asking again reads that fence.
    let (status, fenced) = control(json!({})).await;
    assert_eq!((status, fenced["reason"].clone(), fenced["fenced"].clone(), fenced["cancellation_scope"]["request_id"].clone()),
        (StatusCode::OK, json!("cancellation_scope_requested"), json!(true), scope_request.clone()), "{fenced}");
    let (status, again) = control(json!({})).await;
    assert_eq!((status, again["cancellation_history_event_id"].clone()), (StatusCode::OK, fenced["cancellation_history_event_id"].clone()), "{again}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events_of(&history, "CancellationScopeDeliveryPrepared").is_empty(), "{history}");
    let cancelled = events_of(&history, "ActivityCancelled");
    assert_eq!((cancelled.len(), cancelled[0]["payload"]["cancellation_scope"]["request_id"].clone(), cancelled[0]["payload"]["local_activity"].clone()),
        (1, scope_request.clone(), json!(true)), "{history}");

    // The waiting member holds the scope's delivery until its stop receipt,
    // which names the scope's request.
    let at = json!({"scope_id": scope, "request_id": scope_request, "sequence": 2, "call_kind": "local_activity"});
    let stop_route = format!("local-activities/{attempt}/acknowledge-cancellation");
    let stopped = json!({"request_id": scope_request});
    if stop == Stop::BeforeThePreparation {
        let (status, body) = call(&app, &task, &stop_route, stopped.clone()).await;
        assert_eq!((status, body["acknowledged"].clone()), (StatusCode::OK, json!(true)), "{body}");
    }
    if stop == Stop::WorkerLost {
        for (table, id) in [("workflow_tasks", task["task_id"].as_str().unwrap()), ("activity_attempts", attempt.as_str())] {
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{id}'"))).await;
        }
        task = cooperative_poll(&app, "workflow").await;
        assert_eq!(task["run_id"], run["run_id"], "{task}");
    }
    let (status, prepared) = call(&app, &task, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{stop:?}: {prepared}");
    let deliver = || call(&app, &task, "cancellation-scopes/deliver", at.clone());
    if matches!(stop, Stop::AfterIt | Stop::Never) {
        let (status, held) = deliver().await;
        assert_eq!((status, held["delivered"].clone(), held["reason"].clone()),
            (StatusCode::OK, json!(false), json!("cancellation_scope_activity_stop_not_acknowledged")), "{stop:?}: {held}");
        if stop == Stop::AfterIt {
            let (status, body) = call(&app, &task, &stop_route, stopped).await;
            assert_eq!((status, body["acknowledged"].clone()), (StatusCode::OK, json!(true)), "{body}");
        } else {
            // Half of the cleanup time of a cancelled run.
            tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
        }
    }
    let (status, delivered) = deliver().await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{stop:?}: {delivered}");
    assert_eq!(delivered["activity_cancellations"][0]["history_event_id"], fenced["cancellation_history_event_id"], "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let ends = events_of(&history, "ActivityCancellationAcknowledged");
    let evidence = match stop {
        Stop::BeforeThePreparation | Stop::AfterIt => "workflow_worker",
        Stop::Never => "wait_limit",
        Stop::WorkerLost => "lease_expired",
    };
    assert_eq!((ends.len(), ends[0]["payload"]["evidence_source"].as_str()), (1, Some(evidence)), "{stop:?}: {history}");

    // The cancellation leaves the scope, and the workflow cleans up.
    let run_request = events_of(&history, "CooperativeCancellationRequested")[0]["payload"]["cancellation"]["request_id"].clone();
    let (status, delivered) = call(&app, &task, "deliver-cancellation",
        json!({"request_id": run_request, "sequence": 3, "call_kind": "cancellation_scope"})).await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{stop:?}: {delivered}");
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    closes_cancelled(&app, &cooperative_poll(&app, "workflow").await).await;
}
