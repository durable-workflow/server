//! Server #1598: `DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED` admits Avro JSON
//! `input` on the message-stream append route under its own switch. It
//! defaults off, refuses anonymous, malformed and repeated-member requests
//! before any write, and converts before the stream's byte identity. The
//! conversion keeps each map's member order (Server #1794), so Avro JSON and
//! binary with the same map order are one message, and either encoding in
//! the other order is a different one. Storage, delivery, history and export
//! see only binary, and it rolls back on the
//! same rows. Cluster discovery advertises its own member only while it is
//! on and authentication is enforced. No other switch widens to the route.
use super::*;

const CAPABILITY: &str = "avro_json_message_stream_input_v1";
const OTHER_CAPABILITIES: [&str; 4] = [
    "avro_json_signal_input_v1",
    "avro_json_selected_run_signal_input_v1",
    "avro_json_signal_with_start_input_v1",
    "avro_json_update_input_v1",
];

const WORKFLOW: &str = "avro-stream";
const ROUTE: &str = "/api/workflows/avro-stream/message-streams/orders/messages";
// Published PHP 2.11.8 wrote these frames for the same map in two wire
// orders. Each is the transcode of the Avro JSON members in the same order.
const SORTED: &str = "wwHioz3/VYAiNw4EAmEEAgJiBAQA";
const REVERSED: &str = "wwHioz3/VYAiNw4EAmIEBAJhBAIA";
const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":2}}}"#;

fn map(first: &str, second: &str) -> String {
    format!(r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{first},{second}}}}}}}}}"#)
}

fn avro_json(datum: &str) -> String {
    format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
}

fn binary(blob: &str) -> String {
    json!({"codec":"avro","blob":blob}).to_string()
}

/// One append body. The raw text keeps the caller's member order.
fn append(message_id: &str, input: &str) -> String {
    format!(r#"{{"message_id":"{message_id}","input":{input}}}"#)
}

async fn post(app: &Router, body: String) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(ROUTE)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-control-plane-version", "2")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        !body.to_string().contains("durable_workflow.protocol"),
        "an append answer never echoes the supplied datum: {body}"
    );
    (status, body)
}

/// The stored items: message id, position, codec, blob and payload hash.
async fn items(database: &TestDatabase) -> Vec<(String, String)> {
    let query = |id: &str, row: &str| format!(
        "SELECT {id},{row} FROM workflow_inbound_stream_items ORDER BY position"
    );
    text_rows(
        database,
        &query("message_id", "position || ' ' || payload_codec || ' ' || payload_blob || ' ' || payload_hash"),
        &query("message_id::text", "position::text || ' ' || payload_codec || ' ' || payload_blob || ' ' || payload_hash"),
        &query("CAST(message_id AS CHAR)", "CONCAT(position, ' ', payload_codec, ' ', payload_blob, ' ', payload_hash)"),
    )
    .await
}

/// The inbound stream's malformed-input count, which a refused binary
/// append raises and a refused Avro JSON append, refused before the route,
/// does not.
async fn malformed(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT stream_name,CAST(malformed_count AS TEXT) FROM workflow_inbound_streams",
        "SELECT stream_name::text,malformed_count::text FROM workflow_inbound_streams",
        "SELECT CAST(stream_name AS CHAR),CAST(malformed_count AS CHAR) FROM workflow_inbound_streams",
    )
    .await
}

fn hash(blob: &str) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    digest.update(b"avro\0");
    digest.update(blob.as_bytes());
    digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    let capabilities = without["capabilities"].as_object_mut().unwrap();
    for member in OTHER_CAPABILITIES.into_iter().chain([CAPABILITY]) {
        capabilities.remove(member);
    }
    let text = without.to_string();
    assert!(!text.contains("message_stream_input") && !text.contains("avro-json"), "{text}");
    json!({"capabilities": body["capabilities"], "control_plane": body["control_plane"],
        "worker_protocol": body["worker_protocol"]})
}

fn advertised(off: &Value, members: &[&str]) -> Value {
    let mut on = off.clone();
    for member in members {
        on["capabilities"][*member] = json!({"supported": true, "version": 1});
    }
    on
}

fn assert_unsupported(answer: &(StatusCode, Value), message: &str) {
    assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{message}: {}", answer.1);
    assert!(answer.1.to_string().contains("unsupported_payload_codec"), "{message}: {}", answer.1);
    assert!(answer.1.to_string().contains("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED"), "{message}: {}", answer.1);
}

fn assert_duplicate(answer: &(StatusCode, Value), position: i64, message: &str) {
    assert_eq!(answer.0, StatusCode::OK, "{message}: {}", answer.1);
    assert_eq!((answer.1["duplicate"].clone(), answer.1["position"].clone()), (json!(true), json!(position)),
        "{message}: {}", answer.1);
}

fn assert_conflict(answer: &(StatusCode, Value), position: i64, message: &str) {
    assert_eq!(answer.0, StatusCode::CONFLICT, "{message}: {}", answer.1);
    assert_eq!(answer.1["reason"], "message_identity_conflict", "{message}: {}", answer.1);
    assert_eq!(answer.1["position"], json!(position), "{message}: {}", answer.1);
}

/// A run waiting on the `orders` stream, with a worker that can receive it.
async fn waiting(app: &Router) -> String {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":"streams","task_queue":"test",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":["message_streams"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let started = start(app, WORKFLOW).await;
    let task = poll(app, "streams", "workflow").await;
    let mut body = completion(&task, json!([{"type":"open_condition_wait","condition_key":"message-stream:orders:0",
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64))}]));
    body["message_stream_waits"] = json!([{"stream_name":"orders","after_position":0}]);
    let (status, finished) = request(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    started["run_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn avro_json_message_stream_input_is_default_off_and_rolls_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let forward = map(A, B);
    let reverse = map(B, A);
    let codec = ValueCodec::new().unwrap();
    assert_eq!(codec.transcode_avro_json(forward.as_bytes(), 32 * 1024).unwrap(), SORTED);
    assert_eq!(codec.transcode_avro_json(reverse.as_bytes(), 32 * 1024).unwrap(), REVERSED);

    // Unset: the ordinary parser refuses the envelope, and no other Avro
    // JSON switch widens to this route. No item is written.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    let run = waiting(&app).await;
    assert_unsupported(&post(&app, append("m1", &avro_json(&forward))).await, "unset");
    let others = router(runtime.clone().with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true).with_avro_json_signal_with_start_input(true)
        .with_avro_json_update_input(true));
    assert_eq!(discovery(&others).await, advertised(&off, &OTHER_CAPABILITIES));
    assert_unsupported(&post(&others, append("m1", &avro_json(&forward))).await, "other switches");
    assert!(items(&database).await.is_empty());
    let refused_binary = malformed(&database).await;
    drop((app, others));
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_avro_json_message_stream_input(true);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, advertised(&off, &[CAPABILITY]));
    // The stream switch does not widen to a signal or update route.
    let signal = format!(r#"{{"request_id":"signal-key","input":{}}}"#, avro_json(&format!(
        r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{forward}]}}}}}}"#)));
    for route in [format!("/api/workflows/{WORKFLOW}/signal/finish"), format!("/api/workflows/{WORKFLOW}/update/set")] {
        let answer = request_raw(&app, &route, signal.clone()).await;
        assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{route}: {}", answer.1);
    }

    // Anonymous, malformed and repeated-member appends write nothing, not
    // even the malformed-input count the ordinary path keeps for binary.
    // The none driver cannot use the route, so it is not advertised there.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    let answer = post(&anonymous, append("m1", &avro_json(&forward))).await;
    assert_eq!((answer.0, answer.1["reason"].clone()), (StatusCode::FORBIDDEN, json!("avro_json_requires_identity")),
        "{}", answer.1);
    drop(anonymous);
    let counts = table_counts(&database).await;
    for malformed_input in [
        avro_json(r#"{"value":null}"#).replacen('}', r#"},"extra":1"#, 1),
        avro_json(&map(A, &A.replace("1}", "3}"))),
        avro_json(r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1.5}}}"#),
    ] {
        let answer = post(&app, append("m1", &malformed_input)).await;
        assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{malformed_input}: {}", answer.1);
    }
    let repeated = format!(r#"{{"message_id":"m1","input":{},"input":{}}}"#, avro_json(&forward), avro_json(&reverse));
    let answer = post(&app, repeated).await;
    assert_eq!((answer.0, answer.1["reason"].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("invalid_avro_json_request")), "{}", answer.1);
    assert_eq!(table_counts(&database).await, counts);
    assert_eq!(malformed(&database).await, refused_binary);
    assert!(items(&database).await.is_empty());

    // Admitted: the binary in the same map order is stored, hashed and delivered.
    let first = post(&app, append("m1", &avro_json(&forward))).await;
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.1);
    assert_eq!((first.1["position"].clone(), first.1["run_id"].clone()), (json!(1), json!(run)), "{}", first.1);
    let stored = vec![("m1".to_owned(), format!("1 avro {SORTED} {}", hash(SORTED)))];
    assert_eq!(items(&database).await, stored);
    let admitted = table_counts(&database).await;

    // The stream's byte identity is the stored bytes, in the writer's map
    // order in either encoding: the same order is the same message, and the
    // other order is a conflict. The first position and delivery stay bound.
    assert_duplicate(&post(&app, append("m1", &avro_json(&forward))).await, 1, "exact Avro JSON");
    assert_duplicate(&post(&app, append("m1", &binary(SORTED))).await, 1, "binary in the same order");
    assert_conflict(&post(&app, append("m1", &avro_json(&reverse))).await, 1, "reordered Avro JSON");
    assert_conflict(&post(&app, append("m1", &binary(REVERSED))).await, 1, "reversed-order binary");
    // The reverse direction: a binary writer's order first, then Avro JSON.
    let second = post(&app, append("m2", &binary(REVERSED))).await;
    assert_eq!((second.0, second.1["position"].clone()), (StatusCode::ACCEPTED, json!(2)), "{}", second.1);
    assert_conflict(&post(&app, append("m2", &avro_json(&forward))).await, 2, "sorted Avro JSON after reversed binary");
    assert_duplicate(&post(&app, append("m2", &avro_json(&reverse))).await, 2, "Avro JSON in the binary's order");
    assert_duplicate(&post(&app, append("m2", &binary(REVERSED))).await, 2, "exact reversed binary");
    let stored = [stored, vec![("m2".to_owned(), format!("2 avro {REVERSED} {}", hash(REVERSED)))]].concat();
    assert_eq!(items(&database).await, stored);

    let history = run_history(&app, &json!(WORKFLOW), &json!(run)).await;
    let deliveries = history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived").count();
    assert_eq!(deliveries, 2, "{history}");
    let path = format!("/api/workflows/{WORKFLOW}/runs/{run}/history");
    for path in [path.clone(), format!("{path}/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        assert!(!response.to_string().contains("avro-json"), "{path}");
    }
    let appended = table_counts(&database).await;
    assert_ne!(appended, admitted);
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off. The binary retry is still the
    // same message, and Avro JSON is refused again.
    let runtime = database.open().await.unwrap().with_avro_json_message_stream_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_duplicate(&post(&app, append("m1", &binary(SORTED))).await, 1, "binary after rollback");
    assert_unsupported(&post(&app, append("m1", &avro_json(&forward))).await, "after rollback");
    assert_eq!(items(&database).await, stored);
    drop(app);
    runtime.close().await;
    database.remove().await;
}

async fn request_raw(app: &Router, route: &str, body: String) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(route)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-control-plane-version", "2")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
