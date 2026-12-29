//! Cooperative cancellation delivered with an `awaited` list of root-scope
//! steps awaited concurrently without a parallel group (Server #2215).
use super::*;

async fn register_cooperative(app: &Router) {
    let registered = request_protocol(
        app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": "cleanup-worker",
            "task_queue": "test",
            "runtime": "typescript",
            "supported_workflow_types": ["echo"],
            "supported_activity_types": ["stop-activity"],
            "capabilities": ["cooperative_cancellation"],
        }),
        "1.20",
    )
    .await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn deliver(app: &Router, task: &Value, payload: Value) -> (StatusCode, Value) {
    let mut body = json!({
        "lease_owner": task["lease_owner"],
        "workflow_task_attempt": task["workflow_task_attempt"],
    });
    if let (Some(dst), Value::Object(src)) = (body.as_object_mut(), payload) {
        dst.extend(src);
    }
    request_protocol(
        app,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/deliver-cancellation",
            task["task_id"].as_str().unwrap()
        ),
        body,
        "1.20",
    )
    .await
}

fn plain_activity(policy: Option<&str>, schedule_to_close: Option<i64>) -> Value {
    let mut command = json!({
        "type": "schedule_activity",
        "activity_type": "stop-activity",
        "arguments": envelope(Payload::Array(vec![])),
        "start_to_close_timeout": 300,
    });
    if let Some(policy) = policy {
        command["cancellation_policy"] = json!(policy);
    }
    if let Some(timeout) = schedule_to_close {
        command["schedule_to_close_timeout"] = json!(timeout);
    }
    command
}

#[tokio::test]
async fn awaited_cancels_plain_activities_and_mixed_steps_together() {
    // Part A: two plain activities awaited concurrently without a group.
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "awaited-two-activities").await;
    let task = cooperative_poll(&app, "workflow").await;
    let scheduled = finish_task(
        &app,
        &task,
        json!([plain_activity(None, None), plain_activity(None, None)]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let requested = request(
        &app,
        "POST",
        "/api/workflows/awaited-two-activities/cancel",
        json!({"reason": "stop both", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();
    let resumed = cooperative_poll(&app, "workflow").await;

    let delivered = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "activity", "awaited": [1, 2]}),
    )
    .await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));
    assert_eq!(delivered.1["awaited"], json!([1, 2]));

    // Neither cancelled activity can be polled during cleanup.
    let empty_poll = request_protocol(
        &app,
        "POST",
        "/api/worker/activity-tasks/poll",
        json!({"worker_id": "cleanup-worker", "task_queue": "test", "timeout_seconds": 0}),
        "1.20",
    )
    .await;
    assert_eq!(empty_poll.0, StatusCode::OK, "{}", empty_poll.1);
    assert_eq!(empty_poll.1["poll_status"], json!("empty"), "{}", empty_poll.1);

    let finished = finish_task(
        &app,
        &resumed,
        json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}]),
    )
    .await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let events = history.as_array().unwrap();
    let types: Vec<_> = events.iter().map(|e| e["event_type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "StartAccepted",
            "WorkflowStarted",
            "ActivityScheduled",
            "ActivityScheduled",
            "CooperativeCancellationRequested",
            "ActivityCancelled",
            "ActivityCancelled",
            "CooperativeCancellationDelivered",
            "WorkflowCancelled",
        ]
    );
    let cancelled_sequences: Vec<i64> = events
        .iter()
        .filter(|e| e["event_type"] == "ActivityCancelled")
        .map(|e| e["payload"]["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(cancelled_sequences, vec![1, 2]);
    let delivery_event = events
        .iter()
        .find(|e| e["event_type"] == "CooperativeCancellationDelivered")
        .unwrap();
    assert_eq!(delivery_event["payload"]["awaited"], json!([1, 2]));
    runtime.close().await;
    database.remove().await;

    // Part B: activity (1), timer (2), child (3), and timed signal wait (4).
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "awaited-mixed-four").await;
    let task = cooperative_poll(&app, "workflow").await;
    let scheduled = finish_task(
        &app,
        &task,
        json!([
            plain_activity(None, None),
            {"type": "start_timer", "delay_seconds": 3600},
            {"type": "start_child_workflow", "workflow_type": "echo", "workflow_id": "awaited-mixed-child", "cancellation_policy": "try_cancel", "arguments": envelope(Payload::Array(vec![]))},
            {"type": "open_signal_wait", "signal_name": "go", "timeout_seconds": 3600},
        ]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let requested = request(
        &app,
        "POST",
        "/api/workflows/awaited-mixed-four/cancel",
        json!({"reason": "stop all four", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();
    // Poll the parent workflow task (the child also has an open workflow task).
    let mut parent_task = None;
    for _ in 0..4 {
        let polled = cooperative_poll(&app, "workflow").await;
        if polled["workflow_id"] == "awaited-mixed-four" {
            parent_task = Some(polled);
            break;
        }
        // Keep child running by scheduling a timer.
        let _ = finish_task(&app, &polled, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    }
    let resumed = parent_task.expect("parent workflow task");
    let delivered = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "activity", "awaited": [1, 2, 3, 4]}),
    )
    .await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));
    assert_eq!(delivered.1["awaited"], json!([1, 2, 3, 4]));

    // A signal sent during cleanup must not be captured by the cancelled wait at seq 4.
    let signaled = request(
        &app,
        "POST",
        "/api/workflows/awaited-mixed-four/signal/go",
        json!({"input": envelope(Payload::Array(vec![Payload::String("during-cleanup".into())]))}),
    )
    .await;
    assert_eq!(signaled.0, StatusCode::ACCEPTED, "{}", signaled.1);
    // Cleanup opens a fresh signal wait for "go"; claiming the next workflow
    // task applies the pending signal to the new wait at sequence 5.
    let cleanup_wait = finish_task(
        &app,
        &resumed,
        json!([{"type": "open_signal_wait", "signal_name": "go"}]),
    )
    .await;
    assert_eq!(cleanup_wait.0, StatusCode::OK, "{}", cleanup_wait.1);
    for _ in 0..4 {
        let polled = cooperative_poll(&app, "workflow").await;
        if polled["workflow_id"] == "awaited-mixed-four" {
            break;
        }
        let _ = finish_task(&app, &polled, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    }

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let events = history.as_array().unwrap();
    let after_request: Vec<_> = events
        .iter()
        .skip_while(|e| e["event_type"] != "CooperativeCancellationRequested")
        .skip(1)
        .take_while(|e| e["event_type"] != "SignalReceived")
        .map(|e| (e["event_type"].as_str().unwrap(), e["payload"]["sequence"].as_i64()))
        .collect();
    assert_eq!(
        after_request,
        vec![
            ("ActivityCancelled", Some(1)),
            ("TimerCancelled", Some(2)),
            ("ChildCancellationRequested", Some(3)),
            ("TimerCancelled", Some(4)),
            ("CooperativeCancellationDelivered", Some(1)),
        ]
    );
    let applied = events
        .iter()
        .find(|e| e["event_type"] == "SignalApplied")
        .expect("cleanup signal wait receives the signal");
    assert_eq!(applied["payload"]["sequence"], json!(5), "{applied}");

    // Child workflow received its cancellation request.
    let child_run = request(&app, "GET", "/api/workflows/awaited-mixed-child", Value::Null).await;
    assert_eq!(child_run.0, StatusCode::OK, "{}", child_run.1);
    let child_history = run_history(&app, &json!("awaited-mixed-child"), &child_run.1["run_id"]).await;
    assert!(
        child_history
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_type"] == "CooperativeCancellationRequested"),
        "child should receive cancellation: {child_history}"
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn awaited_cancels_non_adjacent_steps_group_beside_plain_step_and_checks_retry() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "awaited-group-and-plain").await;
    let task = cooperative_poll(&app, "workflow").await;
    let group_entry = |index: i64| {
        json!({
            "parallel_group_id": "parallel-calls:1:2",
            "parallel_group_kind": "mixed",
            "parallel_group_base_sequence": 1,
            "parallel_group_size": 2,
            "parallel_group_index": index,
        })
    };
    let mut grouped_activity = plain_activity(None, None);
    let g0 = group_entry(0);
    for (k, v) in g0.as_object().unwrap() {
        grouped_activity[k] = v.clone();
    }
    grouped_activity["parallel_group_path"] = json!([g0]);

    let mut grouped_timer = json!({"type": "start_timer", "delay_seconds": 3600});
    let g1 = group_entry(1);
    for (k, v) in g1.as_object().unwrap() {
        grouped_timer[k] = v.clone();
    }
    grouped_timer["parallel_group_path"] = json!([g1]);

    // Seq 1 & 2: parallel group; Seq 3: side effect (not awaited); Seq 4: plain activity.
    let scheduled = finish_task(
        &app,
        &task,
        json!([
            grouped_activity,
            grouped_timer,
            {"type": "record_side_effect", "result": envelope(Payload::String("kept".into()))},
            plain_activity(None, None),
        ]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let requested = request(
        &app,
        "POST",
        "/api/workflows/awaited-group-and-plain/cancel",
        json!({"reason": "stop group and plain", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();
    let resumed = cooperative_poll(&app, "workflow").await;

    let body = json!({
        "request_id": request_id,
        "sequence": 1,
        "call_kind": "parallel",
        "sequence_span": 2,
        "awaited": [1, 2, 4],
    });
    let delivered = deliver(&app, &resumed, body.clone()).await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));
    assert_eq!(delivered.1["awaited"], json!([1, 2, 4]));

    // Same request again returns the first answer.
    let retry = deliver(&app, &resumed, body).await;
    assert_eq!(retry.0, StatusCode::OK, "{}", retry.1);
    assert_eq!(retry.1, delivered.1);

    // Different `awaited` or omitted `awaited` returns cancellation_delivery_mismatch.
    let diff = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "parallel", "sequence_span": 2, "awaited": [1, 2]}),
    )
    .await;
    assert_eq!((diff.0, diff.1["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_mismatch")));
    let omitted = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "parallel", "sequence_span": 2}),
    )
    .await;
    assert_eq!((omitted.0, omitted.1["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_mismatch")));

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let events = history.as_array().unwrap();
    let cancelled: Vec<_> = events
        .iter()
        .skip_while(|e| e["event_type"] != "CooperativeCancellationRequested")
        .skip(1)
        .map(|e| (e["event_type"].as_str().unwrap(), e["payload"]["sequence"].as_i64()))
        .collect();
    assert_eq!(
        cancelled,
        vec![
            ("ActivityCancelled", Some(1)),
            ("TimerCancelled", Some(2)),
            ("ActivityCancelled", Some(4)),
            ("CooperativeCancellationDelivered", Some(1)),
        ]
    );
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn awaited_honors_wait_cancellation_completed_abandon_and_late_completion() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "awaited-policies").await;
    let task = cooperative_poll(&app, "workflow").await;
    // Seq 1: wait_cancellation_completed; Seq 2: abandon; Seq 3: try_cancel (completes between request and delivery).
    let scheduled = finish_task(
        &app,
        &task,
        json!([
            plain_activity(Some("wait_cancellation_completed"), None),
            plain_activity(Some("abandon"), Some(600)),
            plain_activity(None, None),
        ]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let act1 = cooperative_poll(&app, "activity").await;
    let act2 = cooperative_poll(&app, "activity").await;
    let act3 = cooperative_poll(&app, "activity").await;

    let requested = request(
        &app,
        "POST",
        "/api/workflows/awaited-policies/cancel",
        json!({"reason": "policies", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();

    // Activity 3 completes AFTER the cancellation request and BEFORE delivery.
    let completed3 = request_protocol(
        &app,
        "POST",
        &format!("/api/worker/activity-tasks/{}/complete", act3["task_id"].as_str().unwrap()),
        json!({
            "activity_attempt_id": act3["activity_attempt_id"],
            "lease_owner": act3["lease_owner"],
            "result": envelope(Payload::String("late-ok".into())),
        }),
        "1.20",
    )
    .await;
    assert_eq!(completed3.0, StatusCode::OK, "{}", completed3.1);

    // First delivery is held for activity 1 (`wait_cancellation_completed`),
    // leaves activity 2 (`abandon`) running, and accepts activity 3's late completion.
    let resumed1 = cooperative_poll(&app, "workflow").await;
    let held = deliver(
        &app,
        &resumed1,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "activity", "awaited": [1, 2, 3]}),
    )
    .await;
    assert_eq!(held.0, StatusCode::OK, "{}", held.1);
    assert_eq!(held.1["delivered"], json!(false));
    assert_eq!(held.1["claim_released"], json!(true));
    assert_eq!(held.1["reason"], json!("cancellation_waiting_for_activity"));

    // Activity 1 confirms its stop -> workflow wakes.
    let ack = activity_cancellation_ack::acknowledge(
        &app,
        &act1["task_id"],
        &act1["activity_attempt_id"],
        &act1["lease_owner"],
        &request_id,
    )
    .await;
    assert_eq!(ack.0, StatusCode::OK, "{}", ack.1);

    let resumed2 = cooperative_poll(&app, "workflow").await;
    let delivered = deliver(
        &app,
        &resumed2,
        json!({"request_id": request_id, "sequence": 1, "call_kind": "activity", "awaited": [1, 2, 3]}),
    )
    .await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));
    assert_eq!(delivered.1["awaited"], json!([1, 2, 3]));

    let finished = finish_task(
        &app,
        &resumed2,
        json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}]),
    )
    .await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);

    // Abandoned activity 2 still finishes after the run closes as cancelled.
    let completed2 = request_protocol(
        &app,
        "POST",
        &format!("/api/worker/activity-tasks/{}/complete", act2["task_id"].as_str().unwrap()),
        json!({
            "activity_attempt_id": act2["activity_attempt_id"],
            "lease_owner": act2["lease_owner"],
            "result": envelope(Payload::String("abandoned-ok".into())),
        }),
        "1.20",
    )
    .await;
    assert_eq!(completed2.0, StatusCode::OK, "{}", completed2.1);

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let events = history.as_array().unwrap();
    let cancelled_seqs: Vec<i64> = events
        .iter()
        .filter(|e| e["event_type"] == "ActivityCancelled")
        .map(|e| e["payload"]["sequence"].as_i64().unwrap())
        .collect();
    assert_eq!(cancelled_seqs, vec![1]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn awaited_refusals_and_omitted_field_keep_existing_contract() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "awaited-refusals").await;
    let task = cooperative_poll(&app, "workflow").await;

    // Open a child cancellation scope at seq 1.
    let opened = request_protocol(
        &app,
        "POST",
        &format!(
            "/api/worker/workflow-tasks/{}/cancellation-scopes/open",
            task["task_id"].as_str().unwrap()
        ),
        json!({
            "lease_owner": task["lease_owner"],
            "workflow_task_attempt": task["workflow_task_attempt"],
            "sequence": 1,
            "parent_scope_id": "root",
        }),
        "1.20",
    )
    .await;
    assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
    let scope_id = opened.1["scope_id"].as_str().unwrap().to_owned();

    // Seq 2: root activity (stays open); Seq 3: scoped activity; Seq 4: root activity (completes BEFORE cancel).
    let mut scoped_activity = plain_activity(None, None);
    scoped_activity["cancellation_scope_id"] = json!(scope_id);
    let scheduled = finish_task(
        &app,
        &task,
        json!([plain_activity(None, None), scoped_activity, plain_activity(None, None)]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    // Complete seq 4 BEFORE requesting cancellation.
    let _act2 = cooperative_poll(&app, "activity").await;
    let _act3 = cooperative_poll(&app, "activity").await;
    let act4 = cooperative_poll(&app, "activity").await;
    let done4 = request_protocol(
        &app,
        "POST",
        &format!("/api/worker/activity-tasks/{}/complete", act4["task_id"].as_str().unwrap()),
        json!({
            "activity_attempt_id": act4["activity_attempt_id"],
            "lease_owner": act4["lease_owner"],
            "result": envelope(Payload::String("before-cancel".into())),
        }),
        "1.20",
    )
    .await;
    assert_eq!(done4.0, StatusCode::OK, "{}", done4.1);
    // Drain the workflow task woken by act4's completion so the run is idle before cancel.
    let idle_task = cooperative_poll(&app, "workflow").await;
    let idle_done = finish_task(
        &app,
        &idle_task,
        json!([{"type": "start_timer", "delay_seconds": 3600}]),
    )
    .await;
    assert_eq!(idle_done.0, StatusCode::OK, "{}", idle_done.1);

    let requested = request(
        &app,
        "POST",
        "/api/workflows/awaited-refusals/cancel",
        json!({"reason": "refusal checks", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();
    let resumed = cooperative_poll(&app, "workflow").await;

    // Unsorted list -> 422 invalid_cancellation_delivery
    let unsorted = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [4, 2]}),
    )
    .await;
    assert_eq!((unsorted.0, unsorted.1["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_cancellation_delivery")));

    // Duplicates -> 422 (schema forbids uniqueItems violation, so mark unchecked)
    let dup = published_schemas::refusing(
        "tests duplicate awaited entries refusal",
        deliver(
            &app,
            &resumed,
            json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [2, 2]}),
        ),
    )
    .await;
    assert_eq!((dup.0, dup.1["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_cancellation_delivery")));

    // Too long (> 1000) -> 422 (schema forbids maxItems > 1000)
    let too_long_list: Vec<i64> = (1..=1001).collect();
    let too_long = published_schemas::refusing(
        "tests awaited length over command batch limit refusal",
        deliver(
            &app,
            &resumed,
            json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": too_long_list}),
        ),
    )
    .await;
    assert_eq!((too_long.0, too_long.1["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_cancellation_delivery")));

    // Does not include named range -> 422
    let missing_named = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [3]}),
    )
    .await;
    assert_eq!((missing_named.0, missing_named.1["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_cancellation_delivery")));

    // Step of another cancellation scope -> 409 cancellation_delivery_requires_scope
    let scoped = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [2, 3]}),
    )
    .await;
    assert_eq!((scoped.0, scoped.1["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_requires_scope")));

    // Step that doesn't exist -> 409 cancellation_delivery_sequence_mismatch
    let missing = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [2, 99]}),
    )
    .await;
    assert_eq!((missing.0, missing.1["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_sequence_mismatch")));

    // Step that ended before the cancellation request -> 409 cancellation_delivery_not_eligible
    let prior = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity", "awaited": [2, 4]}),
    )
    .await;
    assert_eq!((prior.0, prior.1["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_delivery_not_eligible")));

    // Without `awaited`: exact same behavior and payload shape (no `awaited` field).
    let plain = deliver(
        &app,
        &resumed,
        json!({"request_id": request_id, "sequence": 2, "call_kind": "activity"}),
    )
    .await;
    assert_eq!(plain.0, StatusCode::OK, "{}", plain.1);
    assert_eq!(plain.1["delivered"], json!(true));
    assert!(plain.1.get("awaited").is_none(), "omitted awaited should stay absent: {}", plain.1);

    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let delivery_event = history
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event_type"] == "CooperativeCancellationDelivered")
        .unwrap();
    assert!(delivery_event["payload"].get("awaited").is_none(), "{delivery_event}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn deliver_cancellation_returns_receipts_and_delivery_sequence_for_fresh_and_repeated_calls() {
    // Part A: parallel group where member 1 finishes after cancel request but before delivery,
    // while member 2 is cancelled by delivery (Server #2062).
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "receipts-parallel-race").await;
    let task = cooperative_poll(&app, "workflow").await;
    let group_id = "parallel-activities:1:2";
    let with_group = |mut cmd: Value, index: i64| {
        let entry = json!({
            "parallel_group_id": group_id,
            "parallel_group_kind": "activity",
            "parallel_group_base_sequence": 1,
            "parallel_group_size": 2,
            "parallel_group_index": index,
        });
        for (k, v) in entry.as_object().unwrap() {
            cmd[k] = v.clone();
        }
        cmd["parallel_group_path"] = json!([entry]);
        cmd
    };
    let act1 = with_group(plain_activity(None, None), 0);
    let act2 = with_group(plain_activity(None, None), 1);
    let scheduled = finish_task(&app, &task, json!([act1, act2])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let act_poll = request_protocol(
        &app,
        "POST",
        "/api/worker/activity-tasks/poll",
        json!({"worker_id": "cleanup-worker", "task_queue": "test", "timeout_seconds": 0}),
        "1.20",
    )
    .await;
    assert_eq!(act_poll.0, StatusCode::OK, "{}", act_poll.1);
    let act1_task = act_poll.1["task"].clone();

    let requested = request(
        &app,
        "POST",
        "/api/workflows/receipts-parallel-race/cancel",
        json!({"reason": "stop group", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();

    // Member 1 finishes after cancellation was requested, before delivery.
    let completed = request_protocol(
        &app,
        "POST",
        &format!("/api/worker/activity-tasks/{}/complete", act1_task["task_id"].as_str().unwrap()),
        json!({
            "lease_owner": act1_task["lease_owner"],
            "activity_attempt_id": act1_task["activity_attempt_id"],
            "result": envelope(Payload::String("done-before-delivery".into())),
        }),
        "1.20",
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);

    let resumed = cooperative_poll(&app, "workflow").await;
    let delivery_body = json!({
        "request_id": request_id,
        "sequence": 1,
        "call_kind": "parallel",
        "sequence_span": 2,
    });
    let delivered = deliver(&app, &resumed, delivery_body.clone()).await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));

    let (status, exported) = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/{}/runs/{}/history/export",
            started["workflow_id"].as_str().unwrap(),
            started["run_id"].as_str().unwrap(),
        ),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let events = exported["history_events"].as_array().unwrap();
    let delivery_event = events
        .iter()
        .find(|e| e["type"] == "CooperativeCancellationDelivered")
        .unwrap();
    let cancelled_event = events
        .iter()
        .find(|e| e["type"] == "ActivityCancelled" && e["payload"]["sequence"] == 2)
        .unwrap();
    assert_eq!(delivered.1["delivery_history_sequence"], delivery_event["sequence"]);
    let acts = delivered.1["activity_cancellations"].as_array().unwrap();
    assert_eq!(acts.len(), 2, "{}", delivered.1);
    assert_eq!(acts[0]["sequence"], json!(1));
    assert_eq!(acts[0]["fenced"], json!(false));
    assert_eq!(acts[0]["abandoned"], json!(false));
    assert_eq!(acts[0]["waiting_for_stop"], json!(false));
    assert!(acts[0]["history_event_id"].is_null(), "{}", acts[0]);
    assert_eq!(acts[1]["sequence"], json!(2));
    assert_eq!(acts[1]["fenced"], json!(true));
    assert_eq!(acts[1]["abandoned"], json!(false));
    assert_eq!(acts[1]["waiting_for_stop"], json!(false));
    assert_eq!(acts[1]["history_event_id"], cancelled_event["id"]);
    assert_eq!(delivered.1["timer_cancellations"], json!([]));
    assert_eq!(delivered.1["wait_cancellations"], json!([]));
    assert_eq!(delivered.1["child_cancellations"], json!([]));

    // Repeated idempotent delivery returns the exact same receipts and sequence.
    let repeated = deliver(&app, &resumed, delivery_body).await;
    assert_eq!(repeated.0, StatusCode::OK, "{}", repeated.1);
    for field in [
        "delivery_history_sequence",
        "activity_cancellations",
        "timer_cancellations",
        "wait_cancellations",
        "child_cancellations",
    ] {
        assert_eq!(repeated.1[field], delivered.1[field], "repeated mismatch on {field}");
    }
    runtime.close().await;
    database.remove().await;

    // Part B: mixed boundary with abandoned activity, timer, signal wait, and try-cancel child.
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "receipts-mixed-awaited").await;
    let task = cooperative_poll(&app, "workflow").await;
    let scheduled = finish_task(
        &app,
        &task,
        json!([
            plain_activity(Some("abandon"), Some(600)),
            {"type": "start_timer", "delay_seconds": 60},
            {"type": "open_signal_wait", "signal_name": "go"},
            {
                "type": "start_child_workflow",
                "workflow_id": "receipts-mixed-child",
                "workflow_type": "echo",
                "task_queue": "child-queue",
                "arguments": envelope(Payload::Array(vec![])),
                "cancellation_policy": "try_cancel",
            },
        ]),
    )
    .await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);

    let act_poll = request_protocol(
        &app,
        "POST",
        "/api/worker/activity-tasks/poll",
        json!({"worker_id": "cleanup-worker", "task_queue": "test", "timeout_seconds": 0}),
        "1.20",
    )
    .await;
    assert_eq!(act_poll.0, StatusCode::OK, "{}", act_poll.1);
    let abandoned_task = act_poll.1["task"].clone();

    let requested = request(
        &app,
        "POST",
        "/api/workflows/receipts-mixed-awaited/cancel",
        json!({"reason": "stop mixed", "cleanup_timeout_seconds": 60}),
    )
    .await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();

    let mut parent_task = None;
    for _ in 0..4 {
        let polled = cooperative_poll(&app, "workflow").await;
        if polled["workflow_id"] == "receipts-mixed-awaited" {
            parent_task = Some(polled);
            break;
        }
        let _ = finish_task(&app, &polled, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    }
    let resumed = parent_task.expect("parent workflow task");
    let delivery_body = json!({
        "request_id": request_id,
        "sequence": 1,
        "call_kind": "activity",
        "awaited": [1, 2, 3, 4],
    });
    let delivered = deliver(&app, &resumed, delivery_body.clone()).await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], json!(true));

    let (status, exported) = request(
        &app,
        "GET",
        &format!(
            "/api/workflows/{}/runs/{}/history/export",
            started["workflow_id"].as_str().unwrap(),
            started["run_id"].as_str().unwrap(),
        ),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let events = exported["history_events"].as_array().unwrap();
    let delivery_event = events
        .iter()
        .find(|e| e["type"] == "CooperativeCancellationDelivered")
        .unwrap();
    let timer_cancelled = events
        .iter()
        .find(|e| e["type"] == "TimerCancelled")
        .unwrap();
    let child_requested = events
        .iter()
        .find(|e| e["type"] == "ChildCancellationRequested")
        .unwrap();

    assert_eq!(delivered.1["delivery_history_sequence"], delivery_event["sequence"]);
    let acts = delivered.1["activity_cancellations"].as_array().unwrap();
    assert_eq!(acts.len(), 1, "{}", delivered.1);
    assert_eq!(acts[0]["sequence"], json!(1));
    assert_eq!(acts[0]["fenced"], json!(false));
    assert_eq!(acts[0]["abandoned"], json!(true));
    assert!(acts[0]["history_event_id"].is_null());

    let timers = delivered.1["timer_cancellations"].as_array().unwrap();
    assert_eq!(timers.len(), 1, "{}", delivered.1);
    assert_eq!(timers[0]["sequence"], json!(2));
    assert_eq!(timers[0]["fenced"], json!(true));
    assert_eq!(timers[0]["history_event_id"], timer_cancelled["id"]);

    let waits = delivered.1["wait_cancellations"].as_array().unwrap();
    assert_eq!(waits.len(), 1, "{}", delivered.1);
    assert_eq!(waits[0]["kind"], json!("signal"));
    assert_eq!(waits[0]["sequence"], json!(3));
    assert_eq!(waits[0]["cancelled"], json!(true));
    assert_eq!(waits[0]["history_event_id"], delivery_event["id"]);

    let children = delivered.1["child_cancellations"].as_array().unwrap();
    assert_eq!(children.len(), 1, "{}", delivered.1);
    assert_eq!(children[0]["sequence"], json!(4));
    assert_eq!(children[0]["cancelled"], json!(true));
    assert_eq!(children[0]["policy"], json!("try_cancel"));
    assert_eq!(children[0]["ready"], json!(true));
    assert_eq!(children[0]["history_event_id"], child_requested["id"]);
    assert!(children[0]["request_id"].as_str().is_some_and(|s| !s.is_empty()));

    // Complete the abandoned activity AFTER delivery; repeated delivery still returns
    // the exact same receipts recorded before delivery_history_sequence.
    let completed = request_protocol(
        &app,
        "POST",
        &format!("/api/worker/activity-tasks/{}/complete", abandoned_task["task_id"].as_str().unwrap()),
        json!({
            "lease_owner": abandoned_task["lease_owner"],
            "activity_attempt_id": abandoned_task["activity_attempt_id"],
            "result": envelope(Payload::String("after-delivery".into())),
        }),
        "1.20",
    )
    .await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);

    let repeated = deliver(&app, &resumed, delivery_body).await;
    assert_eq!(repeated.0, StatusCode::OK, "{}", repeated.1);
    for field in [
        "delivery_history_sequence",
        "activity_cancellations",
        "timer_cancellations",
        "wait_cancellations",
        "child_cancellations",
    ] {
        assert_eq!(repeated.1[field], delivered.1[field], "post-activity repeated mismatch on {field}");
    }
    runtime.close().await;
    database.remove().await;
}
