//! Server #1598: `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` serves a
//! registration with `avro_json_strict_v1` without ever sending it binary
//! Avro. A task whose arguments cannot be projected is returned to its queue,
//! marked, shown in describe, task-queue diagnostics and a metric, and is
//! delivered to a binary-capable worker on the same queue. The switch
//! defaults off, and turning it off again refuses strict polls on the same
//! rows while binary workers carry on.
use super::*;
use durable_workflow_server::runtime::StructuralLimits;

const STRICT: &str = "avro_json_strict_v1";
const ARGUMENTS: &str = "avro_json_activity_arguments_v1";
const DELIVERY: &str = "activity_delivery_release_v1";
const WORKFLOW: &str = "strict-activities";
/// Small enough for the binary to fit, too small for the Avro JSON of the
/// large arguments below: each byte above 0x7f is two bytes of UTF-8 JSON.
const INLINE_LIMIT: usize = 4096;

fn on(runtime: Runtime) -> Runtime {
    runtime
        .with_avro_json_activity_poll(true)
        .with_avro_json_activity_worker_input(true)
        .with_avro_json_strict_activity_workers(true)
        .with_structural_limits(StructuralLimits { payload_bytes: Some(INLINE_LIMIT), ..Default::default() })
}

fn strict_registration(capabilities: Value, workflows: Value) -> Value {
    json!({"worker_id":"strict","task_queue":"test","runtime":"python",
        "supported_workflow_types":workflows,"supported_activity_types":["act"],"capabilities":capabilities})
}

async fn worker(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", path, body, "1.20").await
}

async fn strict_poll(app: &Router, token: &Value, id: &str) -> (StatusCode, Value) {
    let answer = worker(app, "/api/worker/activity-tasks/poll", json!({"worker_id":"strict","task_queue":"test",
        "timeout_seconds":0,"poll_request_id":id,"registration_token":token})).await;
    if let Some(task) = answer.1["task"].as_object() {
        assert_eq!(task["arguments"]["codec"], "avro-json", "a strict worker is never sent binary: {}", answer.1);
        assert!(task["arguments"].get("blob").is_none(), "{}", answer.1);
    }
    answer
}

async fn ready_tasks(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT status,CAST(attempt_count AS TEXT) FROM workflow_tasks WHERE task_type='activity' ORDER BY id",
        "SELECT status,attempt_count::text FROM workflow_tasks WHERE task_type='activity' ORDER BY id",
        "SELECT CAST(status AS CHAR),CAST(attempt_count AS CHAR) FROM workflow_tasks WHERE task_type='activity' ORDER BY id",
    )
    .await
}

async fn metrics(app: &Router) -> String {
    let response = app.clone().oneshot(Request::builder().uri("/metrics")
        .header("authorization", "Bearer test-token").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec()).unwrap()
}

fn declines(text: &str, reason: &str) -> Option<u64> {
    let prefix = format!("dw_avro_json_strict_declines_total{{reason=\"{reason}\"}} ");
    text.lines().find_map(|line| line.strip_prefix(&prefix)).map(|count| count.parse().unwrap())
}

#[tokio::test]
async fn strict_activity_workers_never_receive_binary_and_roll_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let flags = json!([DELIVERY, ARGUMENTS, STRICT]);

    // Default off: a strict registration is refused and writes nothing.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let empty = table_counts(&database).await;
    let refused = worker(&app, "/api/worker/register", strict_registration(flags.clone(), json!([]))).await;
    assert_eq!(refused.0, StatusCode::CONFLICT, "{}", refused.1);
    assert_eq!((refused.1["reason"].as_str(), refused.1["detail"].as_str()),
        (Some("avro_json_strict_unavailable"), Some("strict_switch_off")));
    assert_eq!(table_counts(&database).await, empty);
    assert!(declines(&metrics(&app).await, "transient").is_none(), "no strict series while off");
    drop(app);
    runtime.close().await;

    let runtime = on(database.open().await.unwrap());
    let app = router(runtime.clone());
    for (body, detail) in [
        (strict_registration(flags.clone(), json!(["echo"])), "workflow_phase_reserved"),
        (strict_registration(json!([STRICT, DELIVERY]), json!([])), "missing_capability"),
        (strict_registration(json!([DELIVERY, ARGUMENTS, STRICT, "task_delivery_offers"]), json!([])),
            "task_delivery_offers_unsupported"),
    ] {
        let refused = worker(&app, "/api/worker/register", body).await;
        assert_eq!((refused.0, refused.1["detail"].as_str()), (StatusCode::CONFLICT, Some(detail)), "{}", refused.1);
    }
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    let refused = worker(&anonymous, "/api/worker/register", strict_registration(flags.clone(), json!([]))).await;
    assert_eq!(refused.1["detail"], "identity_required", "{}", refused.1);
    drop(anonymous);
    assert_eq!(table_counts(&database).await, empty);

    let (status, registered) = worker(&app, "/api/worker/register", strict_registration(flags.clone(), json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["avro_json_strict"], json!({"version": 1, "phase": "activity"}));
    let token = registered["registration_token"].clone();
    register(&app, "binary", json!(["echo"]), json!(["act"])).await;

    // Without its own token, a strict poll is refused before any claim.
    let (status, refused) = worker(&app, "/api/worker/activity-tasks/poll",
        json!({"worker_id":"strict","task_queue":"test","timeout_seconds":0})).await;
    assert_eq!((status, refused["reason"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("avro_json_strict_registration_token_required")), "{refused}");
    // The offer route can deliver binary, so it is refused too.
    let (status, refused) = worker(&app, "/api/worker/activity-tasks/offers",
        json!({"worker_id":"strict","task_queue":"test","registration_token":token})).await;
    assert_ne!(status, StatusCode::OK, "{refused}");
    assert!(refused.get("offer").is_none() && refused.get("task").is_none_or(Value::is_null), "{refused}");

    let started = start(&app, WORKFLOW).await;
    let workflow = poll(&app, "binary", "workflow").await;
    let small = envelope(Payload::Array(vec![Payload::Long(9007199254740993)]));
    let large = envelope(Payload::Array(vec![Payload::Bytes(vec![0xff; 2500])]));
    assert!(large["blob"].as_str().unwrap().len() < INLINE_LIMIT);
    let schedule = |arguments: &Value| json!({"type":"schedule_activity","activity_type":"act",
        "arguments":arguments,"schedule_to_start_timeout":600});
    let scheduled = finish_task(&app, &workflow, json!([schedule(&large), schedule(&small)])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    assert_eq!(ready_tasks(&database).await, vec![("ready".to_owned(), "0".to_owned()); 2]);

    // The strict worker receives the small task as Avro JSON. The large one
    // is returned to the queue with no attempt spent, marked, and skipped.
    let mut delivered = None;
    for poll_id in ["p1", "p2", "p3"] {
        let (status, answer) = strict_poll(&app, &token, poll_id).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        if answer["task"].is_object() {
            assert!(delivered.is_none(), "only one task is deliverable to the strict worker");
            delivered = Some(answer["task"].clone());
        } else {
            assert_eq!(answer["poll_status"], "empty", "{answer}");
        }
    }
    let task = delivered.expect("the projectable task is delivered");
    let round_trip = ValueCodec::new().unwrap()
        .transcode_avro_json(&serde_json::to_vec(&task["arguments"]["value"]).unwrap(), 32 * 1024).unwrap();
    assert_eq!(Some(round_trip.as_str()), small["blob"].as_str());
    let text = metrics(&app).await;
    assert_eq!(declines(&text, "arguments_over_budget"), Some(1), "{text}");

    let (status, activities) = request(&app, "GET",
        &format!("/api/workflows/{WORKFLOW}/runs/{}/activities", started["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{activities}");
    let marked: Vec<&Value> = activities["activities"].as_array().unwrap().iter()
        .filter_map(|activity| activity.get("avro_json_strict")).collect();
    assert_eq!(marked, [&json!({"eligible": false, "reason": "arguments_over_budget"})], "{activities}");
    let (status, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{queue}");
    assert_eq!(queue["avro_json_strict"], json!({"ineligible_ready_activity_tasks": 1,
        "reasons": {"arguments_over_budget": 1}}));

    // The strict worker admits and completes with an Avro JSON result.
    let fence = json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
        "registration_token":token});
    let task_path = |operation: &str| format!("/api/worker/activity-tasks/{}/{operation}", task["task_id"].as_str().unwrap());
    let (status, admitted) = worker(&app, &task_path("admit"), fence.clone()).await;
    assert_eq!(status, StatusCode::OK, "{admitted}");
    let mut completion = fence.clone();
    completion["result"] = json!({"codec":"avro-json","value":{"value":{"durable_workflow.protocol.StringValue":{"string":"done"}}}});
    let (status, completed) = worker(&app, &task_path("complete"), completion).await;
    assert_eq!((status, &completed["recorded"]), (StatusCode::OK, &json!(true)), "{completed}");

    // The marked task waits, ready and unspent, for a binary worker on the
    // same queue, which receives it as ordinary binary.
    assert_eq!(strict_poll(&app, &token, "p4").await.1["poll_status"], "empty");
    let rows = ready_tasks(&database).await;
    assert!(rows.contains(&("ready".to_owned(), "0".to_owned())), "{rows:?}");
    let binary = poll(&app, "binary", "activity").await;
    assert_eq!(binary["arguments"], large, "the binary worker receives the marked task");
    drop(app);
    runtime.close().await;

    // Rollback: restart with strict mode off on the same rows. The strict
    // registration is refused before any claim; marks are inert.
    let runtime = database.open().await.unwrap().with_avro_json_activity_poll(true)
        .with_avro_json_activity_worker_input(true);
    let app = router(runtime.clone());
    let before = table_counts(&database).await;
    let (status, refused) = worker(&app, "/api/worker/activity-tasks/poll", json!({"worker_id":"strict",
        "task_queue":"test","timeout_seconds":0,"poll_request_id":"p5","registration_token":token})).await;
    assert_eq!((status, refused["detail"].as_str()), (StatusCode::CONFLICT, Some("strict_switch_off")), "{refused}");
    assert!(refused.get("task").is_none_or(Value::is_null), "{refused}");
    assert_eq!(table_counts(&database).await, before);
    let (status, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{queue}");
    assert!(queue.get("avro_json_strict").is_none(), "{queue}");
    assert!(declines(&metrics(&app).await, "transient").is_none());
    drop(app);
    runtime.close().await;
    database.remove().await;
}
