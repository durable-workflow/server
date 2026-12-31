//! Server #1598: `DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED` admits Avro
//! JSON `input` on the selected-run signal route under its own switch. It
//! defaults off, refuses anonymous callers, binds the selected run into the
//! typed intent, stores binary in the caller's map order and rolls back on the same rows.
//! Cluster discovery advertises its own member only while it is on and
//! authentication is enforced. Neither signal switch widens the other.
use super::*;

const CAPABILITY: &str = "avro_json_selected_run_signal_input_v1";
const KEYED_CAPABILITY: &str = "avro_json_signal_input_v1";

const WORKFLOW: &str = "avro-run-signal";
const KEY: &str = "avro-run-signal-key";
const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;

fn arguments(first: &str, second: &str) -> String {
    format!(
        r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{first},{second}}}}}}}}}]}}}}}}"#
    )
}

fn json_body(key: Option<&str>, datum: &str) -> String {
    let input = format!(r#"{{"codec":"avro-json","value":{datum}}}"#);
    match key {
        Some(key) => format!(r#"{{"request_id":"{key}","input":{input}}}"#),
        None => format!(r#"{{"input":{input}}}"#),
    }
}

fn binary_body(blob: &str) -> String {
    json!({"request_id":KEY,"input":{"codec":"avro","blob":blob}}).to_string()
}

fn selected(run: &str) -> String {
    format!("/api/workflows/{WORKFLOW}/runs/{run}/signal/notify")
}

fn current() -> String {
    format!("/api/workflows/{WORKFLOW}/signal/notify")
}

/// The raw body keeps the caller's member order, which `json!` would not.
async fn signal(app: &Router, route: &str, body: String) -> (StatusCode, Value) {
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
        "a signal answer never echoes the supplied datum: {body}"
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
/// never mentions either signal setting other than through its own member.
async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    let capabilities = without["capabilities"].as_object_mut().unwrap();
    capabilities.remove(CAPABILITY);
    capabilities.remove(KEYED_CAPABILITY);
    let text = without.to_string();
    assert!(!text.contains("signal_input") && !text.contains("avro-json"), "{text}");
    json!({"capabilities": body["capabilities"], "control_plane": body["control_plane"],
        "worker_protocol": body["worker_protocol"]})
}

fn advertised(off: &Value, member: &str) -> Value {
    let mut on = off.clone();
    on["capabilities"][member] = json!({"supported": true, "version": 1});
    on
}

fn assert_retained(answer: &(StatusCode, Value), first: &Value, message: &str) {
    assert_eq!(answer.0, StatusCode::ACCEPTED, "{message}: {}", answer.1);
    assert_eq!(answer.1["retained"], true, "{message}: {}", answer.1);
    for field in ["command_id", "run_id", "command_sequence"] {
        assert_eq!(answer.1[field], first[field], "{message}: {field}");
    }
}

#[tokio::test]
async fn avro_json_selected_run_signal_input_is_default_off_and_rolls_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let forward = arguments(A, B);
    let reverse = arguments(B, A);
    let canonical = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(forward.as_bytes(), 32 * 1024)
        .unwrap();

    // Unset: the ordinary parser refuses the envelope and nothing is written.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    let started = start(&app, WORKFLOW).await;
    let run = started["run_id"].as_str().unwrap().to_owned();
    let route = selected(&run);
    let refused = signal(&app, &route, json_body(Some(KEY), &forward)).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert!(refused.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED")), "{}", refused.1);
    // The keyed current-run switch does not widen to the selected-run route.
    let keyed_only = router(runtime.clone().with_avro_json_signal_input(true));
    assert_eq!(discovery(&keyed_only).await, advertised(&off, KEYED_CAPABILITY));
    let refused = signal(&keyed_only, &route, json_body(Some(KEY), &forward)).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert!(stored_signals(&database).await.is_empty());
    drop((app, keyed_only));
    runtime.close().await;

    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_selected_run_signal_input(true);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, advertised(&off, CAPABILITY));

    // The selected-run switch does not widen to the keyed current-run route.
    let refused = signal(&app, &current(), json_body(Some(KEY), &forward)).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert!(refused.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED")), "{}", refused.1);

    // Anonymous callers and unkeyed requests are refused before any write.
    // The none driver cannot use the route, so it is not advertised there.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    let answer = signal(&anonymous, &route, json_body(Some(KEY), &forward)).await;
    assert_eq!(answer.0, StatusCode::FORBIDDEN, "{}", answer.1);
    assert_eq!(answer.1["reason"], "avro_json_requires_identity");
    drop(anonymous);
    let unkeyed = signal(&app, &route, json_body(None, &forward)).await;
    assert_eq!(unkeyed.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", unkeyed.1);
    // A run that is not the current run is refused by the existing run gate.
    let historical = signal(&app, &selected("not-current"), json_body(Some(KEY), &forward)).await;
    assert_eq!(historical.0, StatusCode::CONFLICT, "{}", historical.1);
    assert_eq!(historical.1["reason"], "historical_run_command_rejected");
    assert!(stored_signals(&database).await.is_empty());

    let accepted = signal(&app, &route, json_body(Some(KEY), &forward)).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
    assert_eq!(accepted.1["retained"], false);
    assert_eq!(accepted.1["run_id"], started["run_id"]);
    let first = accepted.1.clone();
    let stored = vec![("avro".to_owned(), canonical.clone())];
    assert_eq!(stored_signals(&database).await, stored);

    assert_retained(&signal(&app, &route, json_body(Some(KEY), &reverse)).await, &first, "reordered map");
    assert_retained(&signal(&app, &route, binary_body(&canonical)).await, &first, "canonical binary");
    // The selected run is part of the typed intent, as for binary input.
    let elsewhere = signal(&app, &current(), binary_body(&canonical)).await;
    assert_eq!(elsewhere.0, StatusCode::CONFLICT, "{}", elsewhere.1);
    assert_eq!(elsewhere.1["reason"], "request_id_conflict");
    let changed = arguments(A, &B.replace("9007199254740993", "9007199254740992"));
    let conflict = signal(&app, &route, json_body(Some(KEY), &changed)).await;
    assert_eq!(conflict.0, StatusCode::CONFLICT, "{}", conflict.1);
    assert_eq!(conflict.1["reason"], "request_id_conflict");
    assert_eq!(stored_signals(&database).await, stored);

    let history = format!("/api/workflows/{WORKFLOW}/runs/{run}/history");
    for path in [history.clone(), format!("{history}/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        assert!(!response.to_string().contains("avro-json"), "{path}");
    }
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off. The binary retry still finds the
    // receipt the Avro JSON request created, and Avro JSON is refused again.
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_avro_json_selected_run_signal_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_retained(&signal(&app, &route, binary_body(&canonical)).await, &first, "binary after rollback");
    let refused = signal(&app, &route, json_body(Some(KEY), &forward)).await;
    assert_eq!(refused.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", refused.1);
    assert!(refused.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED")), "{}", refused.1);
    assert_eq!(stored_signals(&database).await, stored);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
