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
/// Server #1794: the same projection, named for its map-order promise.
const ARGUMENTS_V2: &str = "avro_json_activity_arguments_v2";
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
    json!({"worker_id":"strict","task_queue":"test","runtime":"other","runtime_detail":"bash, curl and jq",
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

/// A held strict poll: how long it took, asserting it answered empty.
async fn timed_strict_poll(app: &Router, token: &Value, id: &str, seconds: u64) -> std::time::Duration {
    let started = std::time::Instant::now();
    let (status, answer) = worker(app, "/api/worker/activity-tasks/poll", json!({"worker_id":"strict",
        "task_queue":"test","timeout_seconds":seconds,"poll_request_id":id,"registration_token":token})).await;
    let waited = started.elapsed();
    assert_eq!((status, &answer["poll_status"]), (StatusCode::OK, &json!("empty")), "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    assert!(waited < std::time::Duration::from_secs(seconds + 5), "held past its wait: {waited:?}");
    waited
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
    assert!(refused.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED")), "{}", refused.1);
    assert_eq!(table_counts(&database).await, empty);
    assert!(declines(&metrics(&app).await, "transient").is_none(), "no strict series while off");
    drop(app);
    runtime.close().await;

    let runtime = on(database.open().await.unwrap());
    let app = router(runtime.clone());
    for (body, detail) in [
        (strict_registration(flags.clone(), json!(["echo"])), "workflow_phase_reserved"),
        (strict_registration(json!([STRICT, DELIVERY]), json!([])), "missing_capability"),
    ] {
        let refused = worker(&app, "/api/worker/register", body).await;
        assert_eq!((refused.0, refused.1["detail"].as_str()), (StatusCode::CONFLICT, Some(detail)), "{}", refused.1);
    }
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    let refused = worker(&anonymous, "/api/worker/register", strict_registration(flags.clone(), json!([]))).await;
    assert_eq!(refused.1["detail"], "identity_required", "{}", refused.1);
    drop(anonymous);
    assert_eq!(table_counts(&database).await, empty);

    // The version 2 projection flag serves a strict worker as version 1 does.
    // The registration below replaces this one.
    let (status, registered) = worker(&app, "/api/worker/register",
        strict_registration(json!([DELIVERY, ARGUMENTS_V2, STRICT]), json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["avro_json_strict"], json!({"capability": STRICT, "version": 1, "phase": "activity"}));
    let (status, registered) = worker(&app, "/api/worker/register", strict_registration(flags.clone(), json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    // The confirmation names the accepted capability. The `capabilities`
    // list is not a confirmation: every server echoes the stored flags,
    // including one that has never heard of strict mode.
    assert_eq!(registered["avro_json_strict"], json!({"capability": STRICT, "version": 1, "phase": "activity"}));
    let token = registered["registration_token"].clone();
    register(&app, "binary", json!(["echo"]), json!(["act"])).await;
    let (status, ordinary) = worker(&app, "/api/worker/register", json!({"worker_id":"ordinary","task_queue":"other",
        "runtime":"python","supported_activity_types":["act"],"capabilities":[DELIVERY, ARGUMENTS]})).await;
    assert_eq!(status, StatusCode::CREATED, "{ordinary}");
    assert!(ordinary.get("avro_json_strict").is_none(), "only a strict registration is confirmed: {ordinary}");

    // Without its own token, a strict poll is refused before any claim.
    let (status, refused) = worker(&app, "/api/worker/activity-tasks/poll",
        json!({"worker_id":"strict","task_queue":"test","timeout_seconds":0})).await;
    assert_eq!((status, refused["reason"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("avro_json_strict_registration_token_required")), "{refused}");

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

    // A strict poll on a queue holding only marked tasks is held like any
    // long poll, then answers empty: a strict worker cannot hot-loop.
    let waited = timed_strict_poll(&app, &token, "p4", 2).await;
    assert!(waited >= std::time::Duration::from_millis(1500), "returned after {waited:?}");

    // A poll that declines a fresh task keeps waiting too, rather than
    // answering at the decline.
    start(&app, "strict-activities-2").await;
    let mut scheduled_second = false;
    while !scheduled_second {
        let task = poll(&app, "binary", "workflow").await;
        assert!(task.is_object(), "the second run's workflow task is ready");
        scheduled_second = task["workflow_id"] == "strict-activities-2";
        // The first run's resumed task (after its activity completed) keeps
        // the run open, and its marked task with it, behind a long timer.
        let commands = if scheduled_second {
            json!([schedule(&large)])
        } else {
            json!([{"type":"start_timer","delay_seconds":3600}])
        };
        let finished = finish_task(&app, &task, commands).await;
        assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    }
    let waited = timed_strict_poll(&app, &token, "p5", 2).await;
    assert!(waited >= std::time::Duration::from_millis(1500), "returned after {waited:?}");
    let text = metrics(&app).await;
    assert_eq!(declines(&text, "arguments_over_budget"), Some(2), "{text}");
    assert_eq!(declines(&text, "response_over_budget"), Some(0), "{text}");
    let (_, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
    assert_eq!(queue["avro_json_strict"]["ineligible_ready_activity_tasks"], 2, "{queue}");

    // The marked tasks wait, ready and unspent, for a binary worker on the
    // same queue, which receives them as ordinary binary.
    let rows = ready_tasks(&database).await;
    assert!(rows.contains(&("ready".to_owned(), "0".to_owned())), "{rows:?}");
    for _ in 0..2 {
        let binary = poll(&app, "binary", "activity").await;
        assert_eq!(binary["arguments"], large, "the binary worker receives the marked task");
    }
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
    assert!(refused["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED")), "{refused}");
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

// Nothing has to be converted then, so the worker gets the task as it is, also
// when 3.76.0 has marked it as one that no strict worker can read. A task whose
// arguments really can't be read stays marked.
#[tokio::test]
async fn a_strict_worker_gets_an_activity_without_input() {
    let database = TestDatabase::new().await;
    let runtime = on(database.open().await.unwrap());
    let app = router(runtime.clone());
    let (status, registered) = worker(&app, "/api/worker/register",
        strict_registration(json!([DELIVERY, ARGUMENTS_V2, STRICT]), json!([]))).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let token = &registered["registration_token"];
    for (name, marked) in [("bare", false), ("bare-marked", true)] {
        let (status, started) = request(&app, "POST", "/api/activities",
            json!({"activity_id":name,"activity_type":"act","task_queue":"test"})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        if marked {
            mark_as_before(&database).await;
        }
        let (status, answer) = worker(&app, "/api/worker/activity-tasks/poll", json!({"worker_id":"strict","task_queue":"test",
            "timeout_seconds":0,"poll_request_id":name,"registration_token":token})).await;
        let task = &answer["task"];
        assert_eq!((status, &task["admission_required"], task.get("arguments")), (StatusCode::OK, &json!(true), None), "{name}: {answer}");
        let fence = json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],"registration_token":token,
            "result":{"codec":"avro-json","value":{"value":null}}});
        for step in ["admit", "complete"] {
            let (status, body) = worker(&app, &format!("/api/worker/activity-tasks/{}/{step}", task["task_id"].as_str().unwrap()), fence.clone()).await;
            assert_eq!(status, StatusCode::OK, "{name}, {step}: {body}");
        }
        let (_, shown) = request(&app, "GET", &format!("/api/activities/{name}"), Value::Null).await;
        assert_eq!(shown["status"], "completed", "{name}: {shown}");
    }

    let (status, started) = request(&app, "POST", "/api/activities",
        json!({"activity_id":"external","activity_type":"act","task_queue":"test","input":["x"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let reference = json!({"schema":"durable-workflow.v2.runtime-external-payload-reference.v1","reference_id":format!("ep_{}", "0".repeat(26)),"codec":"avro","size_bytes":9000,"sha256":"a".repeat(64)});
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_executions SET arguments='dw-native-external-payload-v1:{reference}' WHERE status='pending'"))).await;
    mark_as_before(&database).await;
    for poll in ["external-1", "external-2"] {
        timed_strict_poll(&app, token, poll, 0).await;
        let (_, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
        assert_eq!(queue["avro_json_strict"]["reasons"], json!({"arguments_not_inline":1}), "{poll}: {queue}");
    }
    assert_eq!(declines(&metrics(&app).await, "arguments_not_inline"), Some(1), "it is looked at once more, not at every poll");
    runtime.close().await;
    database.remove().await;
}

/// Marks the ready activity task as 3.76.0 did.
async fn mark_as_before(database: &TestDatabase) {
    let (id, payload) = text_rows(database, "SELECT id,CAST(payload AS TEXT) FROM workflow_tasks WHERE status='ready'",
        "SELECT id,payload::text FROM workflow_tasks WHERE status='ready'",
        "SELECT CAST(id AS CHAR),CAST(payload AS CHAR) FROM workflow_tasks WHERE status='ready'").await.remove(0);
    let mut payload: Value = serde_json::from_str(&payload).unwrap();
    payload["_native_avro_json_strict"] = json!({"reason":"arguments_not_inline","inline_bytes":INLINE_LIMIT,"payload_bytes":INLINE_LIMIT});
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET payload='{payload}' WHERE id='{id}'"))).await;
}
