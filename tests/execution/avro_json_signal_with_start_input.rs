//! Server #1598: `DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED` admits an Avro
//! JSON `signal_input` on the signal-with-start route under its own switch.
//! The start `input` stays binary. It defaults off, refuses anonymous and
//! unkeyed callers before anything starts, keeps the intake's retry rules,
//! stores binary in the caller's map order and rolls back on the same rows. Cluster discovery
//! advertises its own member only while it is on and authentication is
//! enforced. No signal switch widens to another route.
use super::*;

const CAPABILITY: &str = "avro_json_signal_with_start_input_v1";
const OTHER_CAPABILITIES: [&str; 2] =
    ["avro_json_signal_input_v1", "avro_json_selected_run_signal_input_v1"];

const WORKFLOW: &str = "avro-intake";
const ROUTE: &str = "/api/workflows/avro-intake/signal-with-start/notify";
const KEY: &str = "avro-intake-key";
const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;
const NULL: &str = r#"{"value":null}"#;

fn arguments(first: &str, second: &str) -> String {
    format!(
        r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{first},{second}}}}}}}}}]}}}}}}"#
    )
}

fn avro_json(datum: &str) -> String {
    format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
}

fn binary(blob: &str) -> String {
    json!({"codec":"avro","blob":blob}).to_string()
}

fn start_input() -> String {
    envelope(Payload::Array(vec![Payload::Long(9007199254740993)])).to_string()
}

/// One intake body. The raw text keeps the caller's member order.
fn intake(key: Option<&str>, workflow_type: &str, input: &str, signal_input: &str) -> String {
    let key = key.map(|key| format!(r#""request_id":"{key}","#)).unwrap_or_default();
    format!(
        r#"{{{key}"workflow_type":"{workflow_type}","task_queue":"test","input":{input},"signal_input":{signal_input}}}"#
    )
}

fn keyed(signal_input: &str) -> String {
    intake(Some(KEY), "echo", &start_input(), signal_input)
}

async fn post(app: &Router, route: &str, body: String) -> (StatusCode, Value) {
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
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        !body.to_string().contains("durable_workflow.protocol"),
        "an intake answer never echoes the supplied datum: {body}"
    );
    (status, body)
}

async fn stored_signals(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT payload_codec,arguments FROM workflow_signal_records",
        "SELECT payload_codec::text,arguments::text FROM workflow_signal_records",
        "SELECT CAST(payload_codec AS CHAR),CAST(arguments AS CHAR) FROM workflow_signal_records",
    )
    .await
}

/// The discovery sections a client reads, after checking the whole answer
/// never mentions any signal setting other than through its own member.
async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    let capabilities = without["capabilities"].as_object_mut().unwrap();
    for member in OTHER_CAPABILITIES.into_iter().chain([CAPABILITY]) {
        capabilities.remove(member);
    }
    let text = without.to_string();
    assert!(!text.contains("signal_input") && !text.contains("avro-json"), "{text}");
    assert!(!text.contains("signal_with_start_input"), "{text}");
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

fn assert_refused(answer: &(StatusCode, Value), status: StatusCode, reason: &str, message: &str) {
    assert_eq!(answer.0, status, "{message}: {}", answer.1);
    assert_eq!(answer.1["reason"], reason, "{message}: {}", answer.1);
}

/// The ordinary parser's refusal of the `avro-json` codec on this route: a
/// validation failure whose message names `unsupported_payload_codec`.
fn assert_unsupported(answer: &(StatusCode, Value), message: &str) {
    assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{message}: {}", answer.1);
    assert_eq!(answer.1["reason"], "validation_failed", "{message}: {}", answer.1);
    assert!(answer.1["message"].as_str().is_some_and(|text| text.starts_with("unsupported_payload_codec")),
        "{message}: {}", answer.1);
}

fn assert_disabled(answer: &(StatusCode, Value), message: &str) {
    assert_unsupported(answer, message);
    assert!(answer.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED")),
        "{message}: {}", answer.1);
}

fn assert_retained(answer: &(StatusCode, Value), first: &Value, message: &str) {
    assert_eq!(answer.0, StatusCode::CREATED, "{message}: {}", answer.1);
    assert_eq!(answer.1["retained"], true, "{message}: {}", answer.1);
    for field in ["command_id", "run_id", "command_sequence", "start_command_id", "start_outcome"] {
        assert_eq!(answer.1[field], first[field], "{message}: {field}");
    }
}

async fn instance(app: &Router) -> StatusCode {
    request(app, "GET", &format!("/api/workflows/{WORKFLOW}"), Value::Null).await.0
}

#[tokio::test]
async fn avro_json_signal_with_start_input_is_default_off_and_rolls_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let forward = arguments(A, B);
    let reverse = arguments(B, A);
    let canonical = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(forward.as_bytes(), 32 * 1024)
        .unwrap();

    // Unset: the ordinary parser refuses the envelope and nothing starts.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    let empty = table_counts(&database).await;
    assert_disabled(&post(&app, ROUTE, keyed(&avro_json(&forward))).await, "switch unset");
    // Neither signal route's switch widens to signal-with-start.
    let others = router(runtime.clone().with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true));
    assert_eq!(discovery(&others).await, advertised(&off, &OTHER_CAPABILITIES));
    assert_disabled(&post(&others, ROUTE, keyed(&avro_json(&forward))).await, "other switches on");
    assert_eq!(table_counts(&database).await, empty);
    assert_eq!(instance(&app).await, StatusCode::NOT_FOUND);
    drop((app, others));
    runtime.close().await;

    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_signal_with_start_input(true);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, advertised(&off, &[CAPABILITY]));
    // The signal-with-start switch does not widen to the keyed signal route.
    let keyed_route = format!("/api/workflows/{WORKFLOW}/signal/notify");
    let body = format!(r#"{{"request_id":"{KEY}","input":{}}}"#, avro_json(&forward));
    assert_eq!(post(&app, &keyed_route, body).await.0, StatusCode::UNPROCESSABLE_ENTITY);

    // Anonymous, unkeyed and start-input Avro JSON intakes start nothing.
    // The none driver cannot use the route, so it is not advertised there.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    assert_refused(&post(&anonymous, ROUTE, keyed(&avro_json(&forward))).await,
        StatusCode::FORBIDDEN, "avro_json_requires_identity", "anonymous");
    drop(anonymous);
    let unkeyed = post(&app, ROUTE, intake(None, "echo", &start_input(), &avro_json(&forward))).await;
    assert_eq!(unkeyed.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", unkeyed.1);
    assert!(unkeyed.1.to_string().contains("request_id"), "{}", unkeyed.1);
    // Version 1 admits only signal_input. An Avro JSON start input is still
    // refused by the ordinary start parser, with or without a converted signal.
    for signal_input in [binary(&canonical), avro_json(&forward)] {
        let body = intake(Some(KEY), "echo", &avro_json(NULL), &signal_input);
        assert_unsupported(&post(&app, ROUTE, body).await, "Avro JSON start input");
    }
    let malformed = keyed(r#"{"codec":"avro-json","value":{"value":null},"extra":1}"#);
    assert_eq!(post(&app, ROUTE, malformed).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(table_counts(&database).await, empty);
    assert_eq!(instance(&app).await, StatusCode::NOT_FOUND);

    let accepted = post(&app, ROUTE, keyed(&avro_json(&forward))).await;
    assert_eq!(accepted.0, StatusCode::CREATED, "{}", accepted.1);
    assert_eq!(accepted.1["start_outcome"], "started_new", "{}", accepted.1);
    assert_eq!(accepted.1["retained"], false);
    let first = accepted.1.clone();
    let stored = vec![("avro".to_owned(), canonical.clone())];
    assert_eq!(stored_signals(&database).await, stored);
    let admitted = table_counts(&database).await;

    // The intake key binds the signal name, typed signal arguments and
    // workflow type. Equal typed arguments in either encoding return the
    // original pair of receipts; the start half is not part of the key.
    assert_retained(&post(&app, ROUTE, keyed(&avro_json(&reverse))).await, &first, "reordered map");
    assert_retained(&post(&app, ROUTE, keyed(&binary(&canonical))).await, &first, "canonical binary");
    let other_start = envelope(Payload::Array(vec![Payload::Long(7)])).to_string();
    assert_retained(&post(&app, ROUTE, intake(Some(KEY), "echo", &other_start, &avro_json(&reverse))).await,
        &first, "another start input");
    let changed = arguments(A, &B.replace("9007199254740993", "9007199254740992"));
    let conflict = post(&app, ROUTE, keyed(&avro_json(&changed))).await;
    assert_refused(&conflict, StatusCode::CONFLICT, "request_id_conflict", "changed signal value");
    assert_eq!(conflict.1["conflict"], json!(["arguments"]), "{}", conflict.1);
    let retyped = post(&app, ROUTE, intake(Some(KEY), "other", &start_input(), &avro_json(&forward))).await;
    assert_refused(&retyped, StatusCode::CONFLICT, "request_id_conflict", "changed workflow type");
    // A plain signal's key is never an intake's, and the reverse.
    let plain = json!({"request_id":KEY,"input":{"codec":"avro","blob":canonical}}).to_string();
    assert_refused(&post(&app, &keyed_route, plain).await,
        StatusCode::CONFLICT, "request_id_conflict", "plain signal under the intake key");
    assert_eq!(table_counts(&database).await, admitted);
    assert_eq!(stored_signals(&database).await, stored);

    let history = format!("/api/workflows/{WORKFLOW}/runs/{}/history", first["run_id"].as_str().unwrap());
    for path in [history.clone(), format!("{history}/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        assert!(!response.to_string().contains("avro-json"), "{path}");
    }
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off. The binary retry still finds the
    // receipts the Avro JSON intake created, and Avro JSON is refused again.
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_signal_with_start_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_retained(&post(&app, ROUTE, keyed(&binary(&canonical))).await, &first, "binary after rollback");
    assert_disabled(&post(&app, ROUTE, keyed(&avro_json(&forward))).await, "after rollback");
    assert_eq!(table_counts(&database).await, admitted);
    drop(app);
    runtime.close().await;
    database.remove().await;
}

/// The signal commands' intent digests, by workflow id.
async fn signal_intents(database: &TestDatabase) -> Vec<(String, String)> {
    let query = |id: &str, digest: &str| format!(
        "SELECT {id},{digest} FROM dw_command_intents i JOIN workflow_commands c ON c.id=i.command_id \
         WHERE c.command_type='signal' ORDER BY 1"
    );
    text_rows(
        database,
        &query("c.workflow_instance_id", "i.intent_digest"),
        &query("c.workflow_instance_id::text", "i.intent_digest::text"),
        &query("CAST(c.workflow_instance_id AS CHAR)", "CAST(i.intent_digest AS CHAR)"),
    )
    .await
}

/// Each run's stored start input, by workflow id.
async fn start_inputs(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT workflow_instance_id,arguments FROM workflow_runs ORDER BY 1",
        "SELECT workflow_instance_id::text,arguments::text FROM workflow_runs ORDER BY 1",
        "SELECT CAST(workflow_instance_id AS CHAR),CAST(arguments AS CHAR) FROM workflow_runs ORDER BY 1",
    )
    .await
}

/// Server #1598: the signal-with-start `request_id` key binds the signal
/// name, the typed signal arguments and the workflow type, and not the start
/// half. That is the binary rule (Server #1133), the embedded
/// `WorkflowStub::signalWithStart` rule for plain intakes, and what the PHP,
/// Python and Rust SDKs document. This pins it in both encodings: the intent
/// digest is the same whatever the encoding and start input, and a retry
/// with another start input returns the original receipts without applying
/// that input.
#[tokio::test]
async fn the_intake_key_excludes_the_start_half_in_both_encodings() {
    let database = TestDatabase::new().await;
    let forward = arguments(A, B);
    let reverse = arguments(B, A);
    let canonical = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(forward.as_bytes(), 32 * 1024)
        .unwrap();
    let other_start = envelope(Payload::Array(vec![Payload::Long(7)])).to_string();
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_signal_with_start_input(true);
    let app = router(runtime.clone());
    let route = |workflow: &str| format!("/api/workflows/{workflow}/signal-with-start/notify");

    // Two instances, one per encoding, each with its own start input.
    let json_first = post(&app, &route("intake-json"),
        intake(Some("json-key"), "echo", &start_input(), &avro_json(&forward))).await;
    assert_eq!(json_first.0, StatusCode::CREATED, "{}", json_first.1);
    let binary_first = post(&app, &route("intake-binary"),
        intake(Some("binary-key"), "echo", &other_start, &binary(&canonical))).await;
    assert_eq!(binary_first.0, StatusCode::CREATED, "{}", binary_first.1);

    // The intent digest is encoding- and start-independent: the two intakes
    // carry different start inputs in different encodings, and equal digests.
    let intents = signal_intents(&database).await;
    assert_eq!(intents.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["intake-binary", "intake-json"]);
    assert_eq!(intents[0].1, intents[1].1, "{intents:?}");
    let inputs = start_inputs(&database).await;
    let admitted = table_counts(&database).await;

    // Each key retried in the other encoding, with the other start input,
    // another task queue, timeouts and policies: the original receipts, and
    // the start input of the first request stays the run's input.
    let swapped = |key: &str, input: &str, signal: &str| {
        let mut body: Value = serde_json::from_str(&intake(Some(key), "echo", input, "null")).unwrap();
        body["task_queue"] = json!("elsewhere");
        body["duplicate_policy"] = json!("fail");
        body["closed_run_policy"] = json!("start_new_run");
        body["execution_timeout_seconds"] = json!(60);
        // Keep the caller's raw signal member order.
        body.to_string().replacen(r#""signal_input":null"#, &format!(r#""signal_input":{signal}"#), 1)
    };
    assert_retained(&post(&app, &route("intake-json"), swapped("json-key", &other_start, &binary(&canonical))).await,
        &json_first.1, "binary retry with another start");
    assert_retained(&post(&app, &route("intake-binary"), swapped("binary-key", &start_input(), &avro_json(&reverse))).await,
        &binary_first.1, "Avro JSON retry with another start");
    assert_eq!(start_inputs(&database).await, inputs);
    assert_eq!(table_counts(&database).await, admitted);

    // The signal half still decides a conflict, whatever the start half.
    let changed = arguments(A, &B.replace("9007199254740993", "9007199254740992"));
    let conflict = post(&app, &route("intake-json"), swapped("json-key", &other_start, &avro_json(&changed))).await;
    assert_refused(&conflict, StatusCode::CONFLICT, "request_id_conflict", "changed signal, other start");
    assert_eq!(conflict.1["conflict"], json!(["arguments"]), "{}", conflict.1);
    assert_eq!(table_counts(&database).await, admitted);
    drop(app);
    runtime.close().await;

    // Rollback: the binary route keeps the same rule on the same rows.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    assert_retained(&post(&app, &route("intake-binary"), swapped("binary-key", &start_input(), &binary(&canonical))).await,
        &binary_first.1, "binary retry after rollback");
    assert_eq!(start_inputs(&database).await, inputs);
    assert_eq!(table_counts(&database).await, admitted);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
