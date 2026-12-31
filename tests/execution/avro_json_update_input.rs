//! Server #1598: `DW_AVRO_JSON_UPDATE_INPUT_ENABLED` admits Avro JSON `input`
//! on both update routes, current-run and selected-run, under one switch. It
//! defaults off, refuses anonymous, unkeyed, malformed and repeated-member
//! requests before any write, keeps the typed-intent retry rule in both
//! encodings, stores binary in the caller's map order (Server #1794) and rolls
//! back on the same rows.
//! Cluster discovery advertises its own member only while it is on and
//! authentication is enforced. No signal switch widens to the update routes,
//! and the update switch does not widen to a signal route.
use super::*;

const CAPABILITY: &str = "avro_json_update_input_v1";
const SIGNAL_CAPABILITIES: [&str; 3] = [
    "avro_json_signal_input_v1",
    "avro_json_selected_run_signal_input_v1",
    "avro_json_signal_with_start_input_v1",
];

const WORKFLOW: &str = "avro-update";
const WORKER: &str = "avro-update-worker";
const KEY: &str = "avro-update-key";
const RUN_KEY: &str = "avro-run-update-key";
const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;

fn arguments(first: &str, second: &str) -> String {
    format!(
        r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{first},{second}}}}}}}}}]}}}}}}"#
    )
}

fn avro_json(datum: &str) -> String {
    format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
}

/// One update body. The raw text keeps the caller's member order.
fn body(key: Option<&str>, input: &str) -> String {
    match key {
        Some(key) => format!(r#"{{"request_id":"{key}","wait_for":"accepted","input":{input}}}"#),
        None => format!(r#"{{"wait_for":"accepted","input":{input}}}"#),
    }
}

fn binary(key: &str, blob: &str) -> String {
    json!({"request_id":key,"wait_for":"accepted","input":{"codec":"avro","blob":blob}}).to_string()
}

fn current() -> String {
    format!("/api/workflows/{WORKFLOW}/update/set")
}

fn selected(run: &str) -> String {
    format!("/api/workflows/{WORKFLOW}/runs/{run}/update/set")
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
        "an update answer never echoes the supplied datum: {body}"
    );
    (status, body)
}

async fn stored_updates(database: &TestDatabase) -> Vec<(String, String)> {
    text_rows(
        database,
        "SELECT payload_codec,arguments FROM workflow_updates ORDER BY id",
        "SELECT payload_codec::text,arguments::text FROM workflow_updates ORDER BY id",
        "SELECT CAST(payload_codec AS CHAR),CAST(arguments AS CHAR) FROM workflow_updates ORDER BY id",
    )
    .await
}

/// Each update command's id and intent digest.
async fn update_intents(database: &TestDatabase) -> Vec<(String, String)> {
    let query = |id: &str, digest: &str| format!(
        "SELECT {id},{digest} FROM dw_command_intents i JOIN workflow_commands c ON c.id=i.command_id \
         WHERE c.command_type='update' ORDER BY 1"
    );
    text_rows(
        database,
        &query("c.id", "i.intent_digest"),
        &query("c.id::text", "i.intent_digest::text"),
        &query("CAST(c.id AS CHAR)", "CAST(i.intent_digest AS CHAR)"),
    )
    .await
}

/// The discovery sections a client reads, after checking the whole answer
/// never mentions an Avro JSON input setting other than through its member.
async fn discovery(app: &Router) -> Value {
    let (status, body) = request(app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut without = body.clone();
    let capabilities = without["capabilities"].as_object_mut().unwrap();
    for member in SIGNAL_CAPABILITIES.into_iter().chain([CAPABILITY]) {
        capabilities.remove(member);
    }
    let text = without.to_string();
    assert!(!text.contains("update_input") && !text.contains("avro-json"), "{text}");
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

/// The ordinary parser's refusal of the `avro-json` codec on these routes: a
/// validation failure whose message names `unsupported_payload_codec`.
fn assert_unsupported(answer: &(StatusCode, Value), message: &str) {
    assert_refused(answer, StatusCode::UNPROCESSABLE_ENTITY, "validation_failed", message);
    assert!(answer.1["message"].as_str().is_some_and(|text| text.starts_with("unsupported_payload_codec")),
        "{message}: {}", answer.1);
    assert!(answer.1["message"].as_str().is_some_and(|text| text.contains("DW_AVRO_JSON_UPDATE_INPUT_ENABLED")),
        "{message}: {}", answer.1);
}

fn assert_retained(answer: &(StatusCode, Value), first: &Value, message: &str) {
    assert_eq!(answer.0, StatusCode::ACCEPTED, "{message}: {}", answer.1);
    assert_eq!(answer.1["retained"], true, "{message}: {}", answer.1);
    for field in ["command_id", "update_id", "run_id", "command_sequence"] {
        assert_eq!(answer.1[field], first[field], "{message}: {field}");
    }
}

/// A run with a bound update contract whose `set` takes one array, so a map
/// argument is admitted.
async fn running(app: &Router) -> String {
    let (status, registered) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":WORKER,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates"],"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[{"name":"value",
                "type":"array","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]
        }}})).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let started = start(app, WORKFLOW).await;
    open_update_wait(app, WORKER).await;
    started["run_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn avro_json_update_input_is_default_off_and_rolls_back_on_the_same_rows() {
    let database = TestDatabase::new().await;
    let forward = arguments(A, B);
    let reverse = arguments(B, A);
    let canonical = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(forward.as_bytes(), 32 * 1024)
        .unwrap();
    // Server #1794: the reversed members keep their order in the stored bytes.
    let reversed = ValueCodec::new()
        .unwrap()
        .transcode_avro_json(reverse.as_bytes(), 32 * 1024)
        .unwrap();
    assert_ne!(reversed, canonical);

    // Unset: the ordinary parser refuses the envelope on both routes and
    // nothing is written. No signal switch widens to the update routes.
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let off = discovery(&app).await;
    assert!(off["capabilities"].get(CAPABILITY).is_none(), "{off}");
    let run = running(&app).await;
    let empty = table_counts(&database).await;
    assert_unsupported(&post(&app, &current(), body(Some(KEY), &avro_json(&forward))).await, "unset, current");
    assert_unsupported(&post(&app, &selected(&run), body(Some(KEY), &avro_json(&forward))).await, "unset, selected");
    let signals = router(runtime.clone().with_avro_json_signal_input(true)
        .with_avro_json_selected_run_signal_input(true).with_avro_json_signal_with_start_input(true));
    assert_eq!(discovery(&signals).await, advertised(&off, &SIGNAL_CAPABILITIES));
    assert_unsupported(&post(&signals, &current(), body(Some(KEY), &avro_json(&forward))).await, "signal switches");
    assert_unsupported(&post(&signals, &selected(&run), body(Some(KEY), &avro_json(&forward))).await, "signal switches");
    assert_eq!(table_counts(&database).await, empty);
    drop((app, signals));
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_avro_json_update_input(true);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, advertised(&off, &[CAPABILITY]));
    // The update switch does not widen to a signal route.
    let signal = format!(r#"{{"request_id":"signal-key","input":{}}}"#, avro_json(&forward));
    assert_eq!(post(&app, &format!("/api/workflows/{WORKFLOW}/signal/finish"), signal.clone()).await.0,
        StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(post(&app, &format!("/api/workflows/{WORKFLOW}/runs/{run}/signal/finish"), signal).await.0,
        StatusCode::UNPROCESSABLE_ENTITY);

    // Anonymous, unkeyed, malformed and repeated-member requests write
    // nothing. The none driver cannot use the routes, so it is not advertised.
    let anonymous = router(runtime.clone().with_auth_options(true, false));
    assert_eq!(discovery(&anonymous).await, off);
    for route in [current(), selected(&run)] {
        assert_refused(&post(&anonymous, &route, body(Some(KEY), &avro_json(&forward))).await,
            StatusCode::FORBIDDEN, "avro_json_requires_identity", "anonymous");
        let unkeyed = post(&app, &route, body(None, &avro_json(&forward))).await;
        assert_eq!(unkeyed.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", unkeyed.1);
        assert!(unkeyed.1.to_string().contains("Avro JSON updates require a request ID."), "{}", unkeyed.1);
        for malformed in [
            avro_json(r#"{"value":null}"#).replacen('}', r#"},"extra":1"#, 1),
            avro_json(r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1,"long":2}}}"#),
            avro_json(r#"{"value":{"durable_workflow.protocol.LongValue":{"long":1.5}}}"#),
        ] {
            let answer = post(&app, &route, body(Some(KEY), &malformed)).await;
            assert_eq!(answer.0, StatusCode::UNPROCESSABLE_ENTITY, "{malformed}: {}", answer.1);
        }
        let repeated = format!(r#"{{"request_id":"{KEY}","input":{},"input":{}}}"#,
            avro_json(&forward), avro_json(&reverse));
        assert_refused(&post(&app, &route, repeated).await, StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_avro_json_request", "repeated input");
    }
    drop(anonymous);
    let historical = post(&app, &selected("not-current"), body(Some(RUN_KEY), &avro_json(&forward))).await;
    assert_refused(&historical, StatusCode::CONFLICT, "historical_run_command_rejected", "historical run");
    assert_eq!(table_counts(&database).await, empty);

    // Admitted on each route: the binary in the caller's map order is stored.
    let first = post(&app, &current(), body(Some(KEY), &avro_json(&forward))).await;
    assert_eq!(first.0, StatusCode::ACCEPTED, "{}", first.1);
    assert_eq!(first.1["retained"], false, "{}", first.1);
    let first = first.1;
    let on_run = post(&app, &selected(&run), body(Some(RUN_KEY), &avro_json(&reverse))).await;
    assert_eq!(on_run.0, StatusCode::ACCEPTED, "{}", on_run.1);
    assert_eq!(on_run.1["run_id"], json!(run));
    let on_run = on_run.1;
    // A third update sent as binary, under its own key, records the same
    // typed intent as the Avro JSON one on the same route.
    let binary_first = post(&app, &current(), binary("binary-key", &canonical)).await;
    assert_eq!(binary_first.0, StatusCode::ACCEPTED, "{}", binary_first.1);
    let stored = vec![("avro".to_owned(), canonical.clone()), ("avro".to_owned(), reversed.clone()),
        ("avro".to_owned(), canonical.clone())];
    assert_eq!(stored_updates(&database).await, stored);
    let intents = update_intents(&database).await;
    let digest = |answer: &Value| intents.iter().find(|(id, _)| answer["command_id"] == json!(id))
        .map(|(_, digest)| digest.clone()).unwrap_or_else(|| panic!("{answer}: {intents:?}"));
    assert_eq!(intents.len(), 3, "{intents:?}");
    assert_eq!(digest(&first), digest(&binary_first.1), "{intents:?}");
    assert_ne!(digest(&first), digest(&on_run), "the selected run is part of the intent: {intents:?}");
    let admitted = table_counts(&database).await;

    // Typed intent decides retries, in either encoding and member order. A
    // retry keeps the first request's stored bytes.
    assert_retained(&post(&app, &current(), body(Some(KEY), &avro_json(&reverse))).await, &first, "reordered map");
    assert_retained(&post(&app, &current(), binary(KEY, &canonical)).await, &first, "canonical binary");
    assert_retained(&post(&app, &current(), body(Some("binary-key"), &avro_json(&forward))).await,
        &binary_first.1, "Avro JSON retry of a binary update");
    assert_retained(&post(&app, &selected(&run), body(Some(RUN_KEY), &avro_json(&forward))).await,
        &on_run, "selected run, reordered");
    assert_retained(&post(&app, &selected(&run), binary(RUN_KEY, &canonical)).await, &on_run, "selected run, binary");
    let changed = arguments(A, &B.replace("9007199254740993", "9007199254740992"));
    for (route, key) in [(current(), KEY), (selected(&run), RUN_KEY)] {
        let conflict = post(&app, &route, body(Some(key), &avro_json(&changed))).await;
        assert_refused(&conflict, StatusCode::CONFLICT, "request_id_conflict", "changed value");
    }
    // The selected run is part of the intent, as for binary input.
    assert_refused(&post(&app, &selected(&run), body(Some(KEY), &avro_json(&forward))).await,
        StatusCode::CONFLICT, "request_id_conflict", "current key on the selected route");
    assert_eq!(table_counts(&database).await, admitted);
    assert_eq!(stored_updates(&database).await, stored);

    let history = format!("/api/workflows/{WORKFLOW}/runs/{run}/history");
    for path in [history.clone(), format!("{history}/export")] {
        let (status, response) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {response}");
        assert!(!response.to_string().contains("avro-json"), "{path}");
    }
    drop(app);
    runtime.close().await;

    // Rollback: restart with the switch off. Binary retries still find the
    // receipts the Avro JSON requests created, and Avro JSON is refused.
    let runtime = database.open().await.unwrap().with_avro_json_update_input(false);
    let app = router(runtime.clone());
    assert_eq!(discovery(&app).await, off);
    assert_retained(&post(&app, &current(), binary(KEY, &canonical)).await, &first, "binary after rollback");
    assert_retained(&post(&app, &selected(&run), binary(RUN_KEY, &canonical)).await, &on_run, "selected after rollback");
    assert_unsupported(&post(&app, &current(), body(Some(KEY), &avro_json(&forward))).await, "after rollback");
    assert_unsupported(&post(&app, &selected(&run), body(Some(RUN_KEY), &avro_json(&forward))).await, "after rollback");
    assert_eq!(table_counts(&database).await, admitted);
    assert_eq!(stored_updates(&database).await, stored);
    drop(app);
    runtime.close().await;
    database.remove().await;
}
