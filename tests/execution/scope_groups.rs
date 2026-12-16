use super::*;

// Server #1808 part 3: scope delivery at a parallel boundary already
// authored below the next sequence (`parallelEligibility`).

const PROTOCOL: &str = "1.20";

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

async fn poll(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "scope-worker", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

fn timer(scope: &Value, index: i64) -> Value {
    let group = json!({"parallel_group_id": "parallel-timers:2:2", "parallel_group_kind": "timer",
        "parallel_group_base_sequence": 2, "parallel_group_size": 2, "parallel_group_index": index});
    let mut command = json!({"type": "start_timer", "delay_seconds": 3600, "cancellation_scope_id": scope});
    for (field, value) in group.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([group]);
    command
}

#[tokio::test]
async fn a_scope_delivers_at_a_parallel_group_it_already_authored() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "scope-group").await;
    let first = poll(&app).await;
    let (status, opened) = call(&app, &first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let scope = opened["scope_id"].clone();
    let (status, body) = call(&app, &first, "complete", json!({"commands": [timer(&scope, 0), timer(&scope, 1)]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, accepted) = request(&app, "POST", "/api/workflows/scope-group/request-cancellation", json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scope_request = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested")
        .map(|event| event["payload"]["request_id"].clone()).unwrap_or_else(|| panic!("{history}"));
    let resume = poll(&app).await;

    // The span must name the group's actual size.
    let at = |span: i64| json!({"scope_id": scope, "request_id": scope_request, "sequence": 2, "call_kind": "parallel", "sequence_span": span});
    let (status, wrong) = call(&app, &resume, "cancellation-scopes/prepare", at(1)).await;
    assert_eq!((status, wrong["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_shape_mismatch")), "{wrong}");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at(2)).await;
    assert_eq!((status, prepared["prepared"].clone()), (StatusCode::OK, json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at(2)).await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    assert_eq!(delivered["timer_cancellations"].as_array().map(Vec::len), Some(2), "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let delivery = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeDelivered")
        .unwrap_or_else(|| panic!("{history}"));
    assert_eq!((delivery["payload"]["call_kind"].clone(), delivery["payload"]["sequence_span"].clone()), (json!("parallel"), json!(2)), "{delivery}");
}
