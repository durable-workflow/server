//! Server #1598: `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED` admits an Avro
//! JSON envelope in the one payload member of each activity-worker write
//! route: the completion `result`, the failure's `failure.details` and the
//! heartbeat `details`. It defaults off, refuses the `none` driver before any
//! conversion, stores the same binary as a binary worker writing its maps in
//! the same order (Server #1794), refuses
//! malformed, oversized and duplicate-member input without a write, and
//! rolls back on the same rows. Cluster discovery advertises its member only
//! while it is on and authentication is enforced.
use super::*;
use durable_workflow_server::codec::OrderedValue;

const CAPABILITY: &str = "avro_json_activity_worker_input_v1";
const WORKFLOW: &str = "avro-activity-worker";
const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;
const ACTIVITIES: usize = 7;

fn map(first: &str, second: &str) -> String {
    format!(r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{first},{second}}}}}}}}}"#)
}

fn avro_json(datum: &str) -> String {
    format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
}

fn binary(blob: &str) -> String {
    json!({"codec":"avro","blob":blob}).to_string()
}

fn attempt(task: &Value) -> String {
    format!(
        r#""lease_owner":{},"activity_attempt_id":{}"#,
        task["lease_owner"], task["activity_attempt_id"]
    )
}

fn complete_body(task: &Value, result: &str) -> String {
    format!(r#"{{{},"result":{result}}}"#, attempt(task))
}

fn fail_body(task: &Value, details: &str) -> String {
    format!(
        r#"{{{},"failure":{{"type":"RuntimeException","message":"no binary here","non_retryable":true,"details":{details}}}}}"#,
        attempt(task)
    )
}

fn heartbeat_body(task: &Value, details: &str) -> String {
    format!(r#"{{{},"message":"working","details":{details}}}"#, attempt(task))
}

fn path(task: &Value, operation: &str) -> String {
    format!("/api/worker/activity-tasks/{}/{operation}", task["task_id"].as_str().unwrap())
}

/// A worker request whose raw text keeps the caller's members, including
/// repeated ones.
async fn post(app: &Router, path: &str, body: String) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-protocol-version", "1.20")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let mut echoed = body.clone();
    if let Some(fields) = echoed.as_object_mut() {
        fields.remove("server_capabilities");
    }
    assert!(
        !echoed.to_string().contains("durable_workflow.protocol"),
        "an activity-worker answer never echoes the supplied datum: {body}"
    );
    (status, body)
}

async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    without["capabilities"].as_object_mut().unwrap().remove(CAPABILITY);
    let text = without.to_string();
    assert!(!text.contains("activity_worker_input") && !text.contains("avro-json"), "{text}");
    json!({"capabilities": body["capabilities"], "control_plane": body["control_plane"],
        "worker_protocol": body["worker_protocol"]})
}

fn assert_status(answer: &(StatusCode, Value), status: StatusCode, message: &str) {
    assert_eq!(answer.0, status, "{message}: {}", answer.1);
}

fn assert_reason(answer: &(StatusCode, Value), status: StatusCode, reason: &str, message: &str) {
    assert_status(answer, status, message);
    assert_eq!(answer.1["reason"], reason, "{message}: {}", answer.1);
}

/// The ordinary parser's refusal of the `avro-json` codec on each route.
async fn assert_all_refused_when_off(app: &Router, task: &Value, datum: &str, message: &str) {
    let complete = post(app, &path(task, "complete"), complete_body(task, &avro_json(datum))).await;
    assert_reason(&complete, StatusCode::UNPROCESSABLE_ENTITY, "unsupported_payload_codec", message);
    assert!(complete.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED")), "{message}: {}", complete.1);
    let fail = post(app, &path(task, "fail"), fail_body(task, &avro_json(datum))).await;
    assert_status(&fail, StatusCode::UNPROCESSABLE_ENTITY, message);
    assert!(fail.1.to_string().contains("unsupported_payload_codec"), "{message}: {}", fail.1);
    assert!(fail.1.to_string().contains("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED"), "{message}: {}", fail.1);
    let heartbeat = post(app, &path(task, "heartbeat"), heartbeat_body(task, &avro_json(datum))).await;
    assert_reason(&heartbeat, StatusCode::UNPROCESSABLE_ENTITY, "unsupported_payload_codec", message);
    assert!(heartbeat.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED")), "{message}: {}", heartbeat.1);
}

async fn completed_results(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT id,result FROM activity_executions WHERE status='completed' ORDER BY id",
        "SELECT id::text,result::text FROM activity_executions WHERE status='completed' ORDER BY id",
        "SELECT CAST(id AS CHAR),CAST(result AS CHAR) FROM activity_executions WHERE status='completed' ORDER BY id",
    )
    .await
}

async fn failed_exceptions(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT id,exception FROM activity_executions WHERE status='failed' ORDER BY id",
        "SELECT id::text,exception::text FROM activity_executions WHERE status='failed' ORDER BY id",
        "SELECT CAST(id AS CHAR),CAST(exception AS CHAR) FROM activity_executions WHERE status='failed' ORDER BY id",
    )
    .await
}

async fn heartbeat_details(app: &Router, run_id: &Value) -> Vec<Value> {
    let events = run_history(app, &json!(WORKFLOW), run_id).await;
    events
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event_type"] == "ActivityHeartbeatRecorded")
        .map(|event| event["payload"]["progress"]["details"].clone())
        .collect()
}

#[tokio::test]
async fn avro_json_activity_worker_input_is_default_off_and_rolls_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let forward = map(A, B);
    let reverse = map(B, A);
    let codec = ValueCodec::new().unwrap();
    let canonical = codec.transcode_avro_json(forward.as_bytes(), 32 * 1024).unwrap();
    // Server #1794: a map keeps its member order, so the reversed members are
    // the bytes of a binary writer that wrote the map in that order.
    let reversed = codec.transcode_avro_json(reverse.as_bytes(), 32 * 1024).unwrap();
    assert_ne!(reversed, canonical);
    assert_eq!(codec.decode(&reversed).unwrap(), codec.decode(&canonical).unwrap());
    assert_eq!(reversed, codec.encode_ordered_value(&OrderedValue::Map(vec![
        ("b".into(), OrderedValue::Long(9007199254740993)), ("a".into(), OrderedValue::Long(1))])).unwrap());

    // Unset: no member, and every route refuses the envelope with no write.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    register(&app, "worker", json!(["echo"]), json!(["act"])).await;
    let started = start(&app, WORKFLOW).await;
    let workflow = poll(&app, "worker", "workflow").await;
    let schedule: Vec<Value> = (0..ACTIVITIES)
        .map(|index| json!({"type":"schedule_activity","activity_type":"act",
            "arguments":envelope(Payload::Array(vec![Payload::Long(index as i64)])),
            "retry_policy":{"max_attempts":1}}))
        .collect();
    let scheduled = finish_task(&app, &workflow, json!(schedule)).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let mut tasks = Vec::new();
    for _ in 0..ACTIVITIES {
        let task = poll(&app, "worker", "activity").await;
        assert!(task.is_object(), "every scheduled activity is leased");
        tasks.push(task);
    }
    let [json_task, binary_task, json_fail, binary_fail, bounds, rollback, anonymous_task] =
        <[Value; ACTIVITIES]>::try_from(tasks).unwrap();
    let empty = table_counts(&database).await;
    assert_all_refused_when_off(&app, &json_task, &forward, "switch unset").await;
    // Other Avro JSON switches do not widen to the activity-worker routes.
    let others = router(runtime.clone().with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true)
        .with_avro_json_signal_with_start_input(true)
        .with_avro_json_activity_poll(true));
    assert_all_refused_when_off(&others, &json_task, &forward, "other switches on").await;
    assert_eq!(table_counts(&database).await, empty);
    drop((app, others));
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_avro_json_activity_worker_input(true);
    let app = router(runtime.clone());
    let mut on = off.clone();
    on["capabilities"][CAPABILITY] = json!({"supported": true, "version": 1});
    assert_eq!(discovery(&app).await, on);

    // The none driver cannot use the routes, so it gets no member and every
    // route refuses before any conversion.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    for (operation, body) in [
        ("complete", complete_body(&anonymous_task, &avro_json(&forward))),
        ("fail", fail_body(&anonymous_task, &avro_json(&forward))),
        ("heartbeat", heartbeat_body(&anonymous_task, &avro_json(&forward))),
    ] {
        assert_reason(&post(&anonymous, &path(&anonymous_task, operation), body).await,
            StatusCode::FORBIDDEN, "avro_json_requires_identity", operation);
    }
    drop(anonymous);

    // Malformed, oversized and repeated-member input: refused, no write.
    let too_deep = format!("{}{{\"value\":null}}{}",
        r#"{"value":{"durable_workflow.protocol.ArrayValue":{"items":["#.repeat(66), "]}}}".repeat(66));
    let too_many = format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{}]}}}}}}"#,
        vec![r#"{"value":null}"#; 16_384].join(","));
    let expanded = format!(r#"{{"value":{{"durable_workflow.protocol.StringValue":{{"string":"{}"}}}}}}"#,
        "x".repeat(2 * 1024 * 1024 / 4 * 3 + 64));
    let who = attempt(&bounds);
    let refusals = [
        ("complete", avro_json(r#"{"value":null,"value":null}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", avro_json(r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1e0}}}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", avro_json(r#"{"value":{"durable_workflow.protocol.Unknown":{}}}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", avro_json(&too_deep), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", avro_json(&too_many), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", avro_json(&expanded), StatusCode::PAYLOAD_TOO_LARGE),
        ("complete", r#"{"codec":"avro-json","value":{"value":null},"extra":1}"#.to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
        ("complete", r#"{"codec":"avro-json","codec":"avro-json","value":{"value":null}}"#.to_owned(), StatusCode::UNPROCESSABLE_ENTITY),
        ("fail", avro_json(r#"{"value":null,"value":null}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ("fail", avro_json(&expanded), StatusCode::PAYLOAD_TOO_LARGE),
        ("heartbeat", avro_json(r#"{"value":null,"value":null}"#), StatusCode::UNPROCESSABLE_ENTITY),
        ("heartbeat", avro_json(&too_many), StatusCode::UNPROCESSABLE_ENTITY),
    ];
    for (operation, envelope, status) in refusals {
        let body = match operation {
            "complete" => complete_body(&bounds, &envelope),
            "fail" => fail_body(&bounds, &envelope),
            _ => heartbeat_body(&bounds, &envelope),
        };
        let answer = post(&app, &path(&bounds, operation), body).await;
        assert_status(&answer, status, operation);
        assert_eq!(table_counts(&database).await, empty, "{operation} {status}");
    }
    let null = avro_json(r#"{"value":null}"#);
    let repeated = [
        ("complete", format!(r#"{{{who},"result":{null},"result":{null}}}"#)),
        ("complete", format!(r#"{{{who},"result":{},"result":{null}}}"#, binary(&canonical))),
        ("fail", format!(r#"{{{who},"failure":{{"message":"x","details":{null},"details":[]}}}}"#)),
        ("fail", format!(r#"{{{who},"failure":{{"message":"x","details":{null}}},"failure":{{"message":"y"}}}}"#)),
        ("heartbeat", format!(r#"{{{who},"details":{null},"details":{{"step":1}}}}"#)),
    ];
    for (operation, body) in repeated {
        let answer = post(&app, &path(&bounds, operation), body).await;
        assert_reason(&answer, StatusCode::UNPROCESSABLE_ENTITY, "invalid_avro_json_request", operation);
        assert_eq!(table_counts(&database).await, empty, "repeated {operation}");
    }

    // Heartbeat details: Avro JSON and the binary envelope with the same map
    // order record the same details.
    let heartbeat = post(&app, &path(&json_task, "heartbeat"), heartbeat_body(&json_task, &avro_json(&reverse))).await;
    assert_status(&heartbeat, StatusCode::OK, "Avro JSON heartbeat");
    assert_eq!(heartbeat.1["heartbeat_recorded"], true, "{}", heartbeat.1);
    let heartbeat = post(&app, &path(&binary_task, "heartbeat"), heartbeat_body(&binary_task, &binary(&reversed))).await;
    assert_eq!(heartbeat.1["heartbeat_recorded"], true, "{}", heartbeat.1);
    let details = heartbeat_details(&app, &started["run_id"]).await;
    assert_eq!(details, vec![json!({"codec":"avro","blob":reversed}); 2]);

    // Completion result: the same binary as the binary worker's.
    let completed = post(&app, &path(&json_task, "complete"), complete_body(&json_task, &avro_json(&reverse))).await;
    assert_status(&completed, StatusCode::OK, "Avro JSON completion");
    assert_eq!(completed.1["recorded"], true, "{}", completed.1);
    let completed = post(&app, &path(&binary_task, "complete"), complete_body(&binary_task, &binary(&reversed))).await;
    assert_eq!(completed.1["recorded"], true, "{}", completed.1);
    let results = completed_results(&database).await;
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|(_, result)| *result == reversed), "{results:?}");

    // Failure details: the stored failure carries the exact binary details,
    // as the binary worker's does. The failure record is itself an
    // Avro map, which the encoder writes in UTF-8 key order (Server #1767),
    // so the two stored records are byte for byte the same.
    let failed = post(&app, &path(&json_fail, "fail"), fail_body(&json_fail, &avro_json(&reverse))).await;
    assert_status(&failed, StatusCode::OK, "Avro JSON failure");
    assert_eq!(failed.1["recorded"], true, "{}", failed.1);
    let failed = post(&app, &path(&binary_fail, "fail"), fail_body(&binary_fail, &binary(&reversed))).await;
    assert_eq!(failed.1["recorded"], true, "{}", failed.1);
    let exceptions = failed_exceptions(&database).await;
    assert_eq!(exceptions.len(), 2);
    assert_eq!(exceptions[0].1, exceptions[1].1, "the same stored failure bytes");
    let decoded: Vec<Payload> = exceptions.iter().map(|(_, blob)| codec.decode(blob).unwrap()).collect();
    let Payload::Map(failure) = &decoded[0] else { panic!("a failure record: {:?}", decoded[0]) };
    assert_eq!(failure.get("details"), Some(&Payload::String(reversed.clone())));
    assert_eq!(failure.get("details_payload_codec"), Some(&Payload::String("avro".into())));

    let history = format!("/api/workflows/{WORKFLOW}/runs/{}/history", started["run_id"].as_str().unwrap());
    for route in [history.clone(), format!("{history}/export")] {
        let (status, response) = request(&app, "GET", &route, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{route}: {response}");
        assert!(!response.to_string().contains("avro-json"), "{route}");
    }
    let admitted = table_counts(&database).await;
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off on the same rows. Avro JSON is
    // refused again with no write; binary work continues; stored rows stay.
    let runtime = database.open().await.unwrap().with_avro_json_activity_worker_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_all_refused_when_off(&app, &rollback, &forward, "after rollback").await;
    assert_eq!(table_counts(&database).await, admitted);
    assert_eq!(completed_results(&database).await, results);
    assert_eq!(failed_exceptions(&database).await, exceptions);
    let retry = post(&app, &path(&json_task, "complete"), complete_body(&json_task, &binary(&canonical))).await;
    assert_eq!(retry.1["recorded"], false, "a binary retry of the admitted completion records nothing: {}", retry.1);
    assert_eq!(table_counts(&database).await, admitted);
    let completed = post(&app, &path(&rollback, "complete"), complete_body(&rollback, &binary(&canonical))).await;
    assert_status(&completed, StatusCode::OK, "binary completion after rollback");
    assert_eq!(completed.1["recorded"], true, "{}", completed.1);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
