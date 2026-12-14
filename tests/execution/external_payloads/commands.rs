//! Runtime external references on signal, update and query input, as
//! published PHP 2.11.1 resolves them: a signal keeps the reference, an update
//! and a query carry the referenced bytes inline, and each claims the object.
use super::*;

async fn upload(router: &Router, blob: &str) -> Value {
    let (status, _, body) = request(router, "POST", "/api/external-payloads/v1", "worker-token", "default",
        Some(&metadata(blob.as_bytes())), Body::from(blob.to_owned())).await;
    assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice::<Value>(&body).unwrap()["reference"].clone()
}

#[tokio::test]
async fn both_protected_signal_with_start_references_share_one_transfer_slot() {
    let fixture: Value = serde_json::from_str(include_str!("../../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (_database, _runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token", json!({
        "worker_id":"validator","task_queue":"typed","runtime":"python","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["update_validation_tasks","protected_signal_validation_v1"],
        "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let input = upload(&app, fixture["input"]["blob"].as_str().unwrap()).await;
    let signal = upload(&app, fixture["signal_input"]["blob"].as_str().unwrap()).await;
    let external = |reference: &Value| json!({"codec":"avro","external_payload":reference});
    let body = json!({"workflow_type":"echo","task_queue":"typed","input":external(&input),
        "signal_input":external(&signal),"request_id":"same-slot"});
    let intake = tokio::spawn({
        let app = app.clone();
        async move { json_request(&app, "POST", "/api/workflows/typed/signal-with-start/go", "operator-token", body).await }
    });
    let task = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let (status, poll) = json_request(&app, "POST", "/api/worker/workflow-tasks/poll", "worker-token", json!({
                "worker_id":"validator","task_queue":"typed","timeout_seconds":1,"task_kinds":["update_validation"]
            })).await;
            assert_eq!(status, StatusCode::OK, "{poll}");
            if poll["task"].is_object() {
                break poll["task"].clone();
            }
        }
    }).await.expect("the two verified inputs leave the transfer slot available");
    assert_eq!(task["signal_arguments"], external(&signal));
    let download = format!("/api/external-payloads/v1/{}", signal["reference_id"].as_str().unwrap());
    let (status, _, bytes) = tokio::time::timeout(Duration::from_secs(3),
        request(&app, "GET", &download, "worker-token", "default", Some(&signal), Body::empty())).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(bytes.as_slice(), fixture["signal_input"]["blob"].as_str().unwrap().as_bytes());
    let approve = format!("/api/worker/update-validation-tasks/{}/approve", task["update_validation_task_id"].as_str().unwrap());
    let (status, body) = json_request(&app, "POST", &approve, "worker-token", json!({
        "lease_owner":"validator","update_validation_attempt":task["update_validation_attempt"]
    })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, admitted) = intake.await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{admitted}");
    assert_eq!(admitted["run_id"], task["run_id"]);
}

fn argument(value: &str) -> String {
    durable_workflow_server::codec::ValueCodec::new()
        .unwrap()
        .encode(&Payload::Array(vec![Payload::String(value.into())]))
        .unwrap()
}

fn string_parameter() -> Value {
    json!([{"name":"value","type":"string","required":true,"variadic":false,"default_available":false,"allows_null":false}])
}

/// Starts `workflow_id` on its own queue and leaves it waiting on a timer.
async fn waiting_run(app: &Router, workflow_id: &str, worker: Value) {
    let queue = worker["task_queue"].clone();
    let worker_id = worker["worker_id"].clone();
    let (status, body) = json_request(app, "POST", "/api/worker/register", "worker-token", worker).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = json_request(app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":queue,"input":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, polled) = json_request(app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id":worker_id,"task_queue":queue,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    let (status, body) = json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[{"type":"start_timer","delay_seconds":3600}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn typed(body: &Value, status: u16, reason: &str, message: &str, workflow_id: &str) {
    assert_eq!(body["schema"], "durable-workflow.v2.runtime-external-payload-error.v1", "{body}");
    assert_eq!((body["status"].as_u64(), body["reason"].as_str(), body["message"].as_str()),
        (Some(u64::from(status)), Some(reason), Some(message)), "{body}");
    assert_eq!(body["retryable"], false, "{body}");
    assert_eq!(body["workflow_id"], workflow_id, "{body}");
}

/// Compare complete stored rows, not just counts: retaining the retry input
/// would update an existing registry row without adding a command or event.
async fn admission_snapshot(database: &TestDatabase) -> Vec<(String, Vec<(String, String)>)> {
    let mut snapshot = Vec::new();
    for (table, key) in [("workflow_commands", "id"), ("dw_command_intents", "command_id"),
        ("workflow_history_events", "id"), ("workflow_tasks", "id"), ("workflow_updates", "id"),
        ("workflow_runs", "id"), ("workflow_instances", "id"), ("runtime_external_payloads", "id")] {
        let columns = text_rows(database,
            &format!("SELECT name,name FROM pragma_table_info('{table}') ORDER BY cid"),
            &format!("SELECT column_name::text,column_name::text FROM information_schema.columns WHERE table_schema='public' AND table_name='{table}' ORDER BY ordinal_position"),
            &format!("SELECT CAST(column_name AS CHAR),CAST(column_name AS CHAR) FROM information_schema.columns WHERE table_schema=DATABASE() AND table_name='{table}' ORDER BY ordinal_position")).await;
        assert!(!columns.is_empty(), "missing snapshot table {table}");
        let mut sqlite = Vec::new();
        let mut mysql = Vec::new();
        for (column, _) in columns {
            assert!(column.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
            sqlite.push(format!("'{column}',\"{column}\""));
            mysql.push(format!("'{column}',`{column}`"));
        }
        let rows = text_rows(database,
            &format!("SELECT \"{key}\",json_object({}) FROM \"{table}\" ORDER BY \"{key}\"", sqlite.join(",")),
            &format!("SELECT {key}::text,to_jsonb(t)::text FROM {table} t ORDER BY {key}"),
            &format!("SELECT CAST(`{key}` AS CHAR),CAST(JSON_OBJECT({}) AS CHAR) FROM `{table}` ORDER BY `{key}`", mysql.join(","))).await;
        snapshot.push((table.to_owned(), rows));
    }
    snapshot
}

#[tokio::test]
async fn retained_update_retries_never_claim_a_distinct_external_input_reference() {
    for legacy in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
        waiting_run(&app, "retry-reference", json!({"worker_id":"retry-worker","task_queue":"retry-reference",
            "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
            "workflow_command_contracts":{"echo":{"updates":["u"],"update_validators":[],"update_contracts":[{"name":"u","parameters":string_parameter()}]}}})).await;
        let blob = argument("same typed value");
        let original_input = upload(&app, &blob).await;
        let path = "/api/workflows/retry-reference/update/u";
        let (status, original) = json_request(&app, "POST", path, "operator-token",
            json!({"request_id":"external-retry-key","wait_for":"accepted",
                "input":{"codec":"avro","external_payload":original_input}})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{original}");
        assert_eq!(unclaimed(&database).await, 0);
        if legacy {
            let command = original["command_id"].as_str().unwrap();
            assert!(command.bytes().all(|byte| byte.is_ascii_alphanumeric()));
            database.execute(sqlx::AssertSqlSafe(format!("DELETE FROM dw_command_intents WHERE command_id='{command}'"))).await;
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_commands SET request_id='external-retry-key' WHERE id='{command}'"))).await;
        }
        // Identical uploads deduplicate by digest. The transport trims the
        // blob carrier before Avro decoding, so a trailing newline gives a
        // distinct object/reference with the same decoded command intent.
        let retry_input = upload(&app, &format!("{blob}\n")).await;
        assert_ne!(retry_input["reference_id"], original_input["reference_id"]);
        assert_eq!(unclaimed(&database).await, 1);
        let before = admission_snapshot(&database).await;
        let (status, repeated) = json_request(&app, "POST", path, "operator-token",
            json!({"request_id":"external-retry-key","wait_for":"accepted",
                "input":{"codec":"avro","external_payload":retry_input}})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{repeated}");
        assert_eq!(repeated["retained"], true);
        assert_eq!(repeated["intent_verified"], !legacy);
        let mut expected = original.clone();
        expected["retained"] = json!(true);
        expected["intent_verified"] = json!(!legacy);
        assert_eq!(repeated, expected, "every original receipt field is preserved");
        assert_eq!(unclaimed(&database).await, 1, "the retry input is still owned by its uploader");
        assert_eq!(admission_snapshot(&database).await, before, "a retained retry changes no stored row");
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn signal_update_and_query_input_resolve_runtime_references_like_php() {
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;

    // A signal keeps the reference; its history shows the external envelope.
    waiting_run(&app, "external-signal", json!({"worker_id":"signal-worker","task_queue":"external-signal",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    let signal = upload(&app, &argument("signal")).await;
    assert_eq!(unclaimed(&database).await, 1);
    let (status, body) = json_request(&app, "POST", "/api/workflows/external-signal/signal/s", "operator-token",
        json!({"input":{"codec":"avro","external_payload":signal}})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(unclaimed(&database).await, 0);
    let (_, history) = json_request(&app, "GET",
        &format!("/api/workflows/external-signal/runs/{}/history", body["run_id"].as_str().unwrap()), "operator-token", Value::Null).await;
    let received = history["events"].as_array().unwrap().iter().find(|event| event["event_type"] == "SignalReceived").expect("signal event");
    assert_eq!(received["payload"]["arguments"], json!({"codec":"avro","external_payload":signal}), "{received}");

    // An update resolves the reference to its bytes and keeps them inline.
    waiting_run(&app, "external-update", json!({"worker_id":"update-worker","task_queue":"external-update",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"updates":["u"],"update_validators":[],"update_contracts":[{"name":"u","parameters":string_parameter()}]}}})).await;
    let blob = argument("update");
    let update = upload(&app, &blob).await;
    let (status, body) = json_request(&app, "POST", "/api/workflows/external-update/update/u", "operator-token",
        json!({"input":{"codec":"avro","external_payload":update},"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["update_status"], "accepted", "{body}");
    assert_eq!(unclaimed(&database).await, 0);
    let (status, polled) = json_request(&app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id":"update-worker","task_queue":"external-update","timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let accepted = polled["task"]["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "UpdateAccepted").expect("update event");
    assert_eq!(accepted["payload"]["arguments"], json!({"codec":"avro","blob":blob}), "{accepted}");

    // A query carries the bytes to its worker.
    waiting_run(&app, "external-query", json!({"worker_id":"query-worker","task_queue":"external-query",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["query_tasks"],
        "workflow_command_contracts":{"echo":{"queries":["look"],"query_contracts":[{"name":"look","parameters":string_parameter()}]}}})).await;
    let blob = argument("query");
    let query = upload(&app, &blob).await;
    let asked = {
        let app = app.clone();
        let query = query.clone();
        tokio::spawn(async move {
            json_request(&app, "POST", "/api/workflows/external-query/query/look", "operator-token",
                json!({"input":{"codec":"avro","external_payload":query}})).await
        })
    };
    let task = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = json_request(&app, "POST", "/api/worker/query-tasks/poll", "worker-token",
                json!({"worker_id":"query-worker","task_queue":"external-query","timeout_seconds":0})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if !body["task"].is_null() {
                break body["task"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("query task");
    assert_eq!(task["query_arguments"], json!({"codec":"avro","blob":blob}), "{task}");
    let (status, body) = json_request(&app, "POST", &format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":"query-worker","query_task_attempt":task["query_task_attempt"],
            "result_envelope":{"codec":"avro","blob":blob}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answer) = asked.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["result_envelope"], json!({"codec":"avro","blob":blob}), "{answer}");
    assert_eq!(unclaimed(&database).await, 0);

    // Refusals are PHP's typed external payload errors, named for the
    // workflow, and claim nothing.
    let spare = upload(&app, &argument("spare")).await;
    assert_eq!(unclaimed(&database).await, 1);
    let mut missing = spare.clone();
    missing["reference_id"] = json!("ep_01M5KMWZFKJPWN8PZTTXMC4VH0");
    for (path, input, status, reason, message) in [
        ("/api/workflows/external-signal/signal/s", json!({"codec":"avro","external_payload":spare,"extra":1}), 422,
            "external_payload_unsupported", "External payload envelopes must contain exactly codec and external_payload."),
        ("/api/workflows/external-update/update/u", json!({"codec":"json","external_payload":spare}), 422,
            "external_payload_integrity_mismatch", "External payload envelope codec does not match the runtime reference."),
        // The lookup comes before the codec comparison.
        ("/api/workflows/external-query/query/look", json!({"codec":"json","external_payload":missing}), 404,
            "external_payload_not_found", "External payload reference was not found in this namespace."),
        ("/api/workflows/external-signal/signal/s", json!({"codec":"avro","external_storage":{"uri":"file:///elsewhere"}}), 422,
            "external_payload_unsupported", "Provider-specific external_storage references are not accepted by the runtime transport."),
        ("/api/workflows/external-update/update/u", json!({"codec":"avro","external_payload":{"reference_id":"ep_1"}}), 422,
            "external_payload_unsupported",
            "Runtime external payload references must contain exactly schema, reference_id, codec, size_bytes, and sha256."),
    ] {
        let (code, body) = json_request(&app, "POST", path, "operator-token", json!({"input":input})).await;
        assert_eq!(code.as_u16(), status, "{path} {body}");
        typed(&body, status, reason, message, path.split('/').nth(3).unwrap());
        assert_eq!(body["control_plane"]["reason"], reason, "{body}");
    }
    assert_eq!(unclaimed(&database).await, 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn protected_query_releases_the_input_transfer_slot_before_waiting_for_a_result() {
    let fixture: Value = serde_json::from_str(include_str!("../../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    waiting_run(&app, "protected-external-query", json!({
        "worker_id":"query-worker","task_queue":"protected-external-query","runtime":"python",
        "supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":["query_tasks","protected_query_tasks_v1"],
    })).await;
    let input = upload(&app, fixture["query_input"]["blob"].as_str().unwrap()).await;
    let asked = {
        let app = app.clone();
        tokio::spawn(async move {
            json_request(&app, "POST", "/api/workflows/protected-external-query/query/look", "operator-token",
                json!({"input":{"codec":"avro","external_payload":input}})).await
        })
    };
    let task = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, body) = json_request(&app, "POST", "/api/worker/query-tasks/poll", "worker-token",
                json!({"worker_id":"query-worker","task_queue":"protected-external-query","timeout_seconds":0})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if !body["task"].is_null() {
                break body["task"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("protected query task");
    assert_eq!(task["query_arguments"], fixture["query_input"]);
    let result = tokio::time::timeout(Duration::from_secs(2), upload(&app, fixture["query_result"]["blob"].as_str().unwrap()))
        .await.expect("the waiting query must release the single transfer slot");
    let (status, body) = json_request(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":"query-worker","query_task_attempt":task["query_task_attempt"],
            "result_envelope":{"codec":"avro","external_payload":result}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, answer) = asked.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["result_envelope"], fixture["query_result"]);
    assert_eq!(answer["result"], json!({"$type":"protected","version":1}), "labelled, never opened (#1701)");
    assert_eq!(unclaimed(&database).await, 2, "query bytes are retained inline until the task expires");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn protected_update_retains_external_argument_and_result_references() {
    let fixture: Value = serde_json::from_str(include_str!("../../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    let workflow = "protected-external-update";
    let worker = "update-worker";
    waiting_run(&app, workflow, json!({"worker_id":worker,"task_queue":workflow,
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":["workflow_updates","update_validation_tasks","protected_update_tasks_v1"],
        "workflow_command_contracts":{"echo":{"updates":["set"],"update_validators":[]}}})).await;
    let input = upload(&app, fixture["update_input"]["blob"].as_str().unwrap()).await;
    let arguments = json!({"codec":"avro","external_payload":input});
    let pending = {
        let app = app.clone();
        let arguments = arguments.clone();
        tokio::spawn(async move {
            json_request(&app, "POST", "/api/workflows/protected-external-update/update/set", "operator-token",
                json!({"request_id":"external-key","input":arguments})).await
        })
    };
    let (status, polled) = json_request(&app, "POST", "/api/worker/update-validation-tasks/poll", "worker-token",
        json!({"worker_id":worker,"task_queue":workflow,"timeout_seconds":5})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let validation = &polled["task"];
    assert_eq!(validation["update_arguments"], fixture["update_input"]);
    let update_id = validation["update_id"].as_str().unwrap();
    let (status, receipt) = json_request(&app, "POST", &format!("/api/worker/update-validation-tasks/{update_id}/approve"),
        "worker-token", json!({"lease_owner":worker,"update_validation_attempt":validation["update_validation_attempt"]})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, receipt) = pending.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    assert_eq!(unclaimed(&database).await, 0);
    let (status, polled) = json_request(&app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id":worker,"task_queue":workflow,"timeout_seconds":5})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    // A protected update keeps a protected result, by reference too
    // (Server #1802); the refusal claims nothing.
    let plain = upload(&app, &argument("plain result")).await;
    let (status, body) = json_request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":worker,"workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[{"type":"complete_update","update_id":update_id,"result":{"codec":"avro","external_payload":plain}}]})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("protected_update_result_required")), "{body}");
    assert_eq!(unclaimed(&database).await, 1);
    let result = upload(&app, fixture["update_result"]["blob"].as_str().unwrap()).await;
    let envelope = json!({"codec":"avro","external_payload":result});
    let (status, body) = json_request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":worker,"workflow_task_attempt":task["workflow_task_attempt"],
            "commands":[{"type":"complete_update","update_id":update_id,"result":envelope}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, outcome) = json_request(&app, "GET", &format!("/api/workflows/{workflow}/updates/{update_id}"),
        "operator-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["result_envelope"], envelope);
    assert!(outcome["result"].is_null());
    assert_eq!(unclaimed(&database).await, 1, "only the refused plain result is unclaimed");
    let path = format!("/api/workflows/{workflow}/runs/{}/history", receipt["run_id"].as_str().unwrap());
    let (status, history) = json_request(&app, "GET", &path, "operator-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    for kind in ["UpdateAccepted", "UpdateApplied"] {
        let event = history["events"].as_array().unwrap().iter().find(|event| event["event_type"] == kind).unwrap();
        assert_eq!(event["payload"]["arguments"], arguments);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn protected_side_effect_retains_one_verified_reference_across_completion_retry_and_replay() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../Fixtures/protected-workflow-payloads-v1.json"
    )).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let worker = "effect-worker";
    let workflow = "protected-external-effect";
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token",
        json!({"worker_id":worker,"task_queue":workflow,"runtime":"python",
            "supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, run) = json_request(&app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":workflow,"input":fixture["input"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");

    let poll = || json_request(&app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id":worker,"task_queue":workflow,"timeout_seconds":0}));
    let (status, delivery) = poll().await;
    assert_eq!(status, StatusCode::OK, "{delivery}");
    let task = &delivery["task"];
    let complete_path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let complete = |reference: &Value| json_request(&app, "POST", &complete_path, "worker-token",
        completion(task, json!([
            {"type":"record_side_effect","result":{"codec":"avro","external_payload":reference}},
            {"type":"open_signal_wait","signal_name":"advance"}
        ])));
    let original = fixture["side_effect_result"]["blob"].as_str().unwrap();
    let reference = upload(&app, original).await;
    for recorded in [true, false] {
        let (status, body) = complete(&reference).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recorded"], recorded);
        if !recorded {
            assert_eq!(body["reason"], "already_completed");
        }
    }
    assert_eq!(unclaimed(&database).await, 0, "the protected result is retained");
    let (status, signaled) = json_request(&app, "POST", &format!("/api/workflows/{workflow}/signal/advance"),
        "operator-token", json!({"input":fixture["signal_input"]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signaled}");
    let (status, replay) = poll().await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    let history = replay["task"]["history_events"].as_array().expect("replay history");
    let retained: Vec<_> = history.iter()
        .filter(|event| event["event_type"] == "SideEffectRecorded").collect();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0]["payload"]["result"], json!({"codec":"avro","external_payload":reference}));
    let path = format!("/api/external-payloads/v1/{}", reference["reference_id"].as_str().unwrap());
    let (status, _, bytes) = request(&app, "GET", &path, "worker-token", "default", Some(&reference), Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, original.as_bytes());

    let finish = json!({"type":"complete_workflow","result":fixture["result"]});
    let replay = &replay["task"];
    let (status, body) = json_request(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", replay["task_id"].as_str().unwrap()),
        "worker-token", completion(replay, json!([finish]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, second) = json_request(&app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":"protected-other-effect","workflow_type":"echo","task_queue":workflow,
            "input":fixture["input"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let (status, delivery) = poll().await;
    assert_eq!(status, StatusCode::OK, "{delivery}");
    let task = &delivery["task"];
    assert_eq!(task["run_id"], second["run_id"]);
    let (status, body) = json_request(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", completion(task, json!([
            {"type":"record_side_effect","result":{"codec":"avro","external_payload":reference}},
            finish,
        ]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prune = |run_id: Value| super::retention::ns_request(&app, "POST", "/api/system/retention/pass",
        "default", json!({"run_ids":[run_id]}));
    let (status, pass) = prune(run["run_id"].clone()).await;
    assert_eq!(status, StatusCode::OK, "{pass}");
    assert_eq!(pass["results"][0]["outcome"], "pruned", "{pass}");
    assert_eq!(pass["results"][0]["external_payloads_deleted"], 0, "{pass}");
    assert!(super::retention::object(&root, &reference).exists());
    let (status, pass) = prune(second["run_id"].clone()).await;
    assert_eq!(status, StatusCode::OK, "{pass}");
    assert_eq!(pass["results"][0]["outcome"], "pruned", "{pass}");
    assert_eq!(pass["results"][0]["external_payloads_deleted"], 1, "{pass}");
    assert!(!super::retention::object(&root, &reference).exists());
    assert_eq!(super::retention::registered(&database, &reference).await, 0);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn protected_child_and_continue_as_new_keep_external_payloads_for_replay() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../Fixtures/protected-workflow-payloads-v1.json"
    )).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let worker = "protected-successor-worker";
    let queue = "protected-successors";
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token",
        json!({"worker_id":worker,"task_queue":queue,"runtime":"python",
            "supported_workflow_types":["echo","child"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, parent) = json_request(&app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":"protected-parent","workflow_type":"echo","task_queue":queue,"input":fixture["input"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{parent}");

    async fn take(app: &Router, worker: &str, queue: &str) -> Value {
        let (status, reply) = json_request(app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
            json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0})).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert!(reply["task"].is_object(), "missing workflow task");
        reply["task"].clone()
    }

    async fn finish(app: &Router, task: &Value, command: Value) -> (StatusCode, Value) {
        json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            "worker-token", completion(task, json!([command]))).await
    }

    let external = |reference: &Value| json!({"codec":"avro","external_payload":reference});
    let child_command = |arguments: Value| json!({"type":"start_child_workflow","workflow_type":"child",
        "workflow_id":"protected-child","arguments":arguments,"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}});
    let prune = |run_id: &Value| super::retention::ns_request(&app, "POST", "/api/system/retention/pass",
        "default", json!({"run_ids":[run_id]}));
    let task = take(&app, worker, queue).await;
    assert_eq!(task["run_id"], parent["run_id"]);

    let plain = upload(&app, &argument("plain arguments")).await;
    let (status, body) = finish(&app, &task, child_command(external(&plain))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let input = upload(&app, fixture["child_input"]["blob"].as_str().unwrap()).await;
    let mut stale = task.clone();
    stale["workflow_task_attempt"] = json!(task["workflow_task_attempt"].as_i64().unwrap() + 1);
    let (status, body) = finish(&app, &stale, child_command(external(&input))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(unclaimed(&database).await, 2);

    let (status, body) = finish(&app, &task, child_command(external(&input))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first_child = take(&app, worker, queue).await;
    assert_eq!(first_child["workflow_id"], "protected-child");
    assert_eq!(first_child["arguments"], external(&input));
    let (status, body) = finish(&app, &first_child, json!({"type":"fail_workflow","message":"retry",
        "exception_type":"Retryable","exception_class":"Retryable","non_retryable":false})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let retry = take(&app, worker, queue).await;
    assert_ne!(retry["run_id"], first_child["run_id"]);
    assert_eq!(retry["workflow_id"], first_child["workflow_id"]);
    assert_eq!(retry["arguments"], external(&input));
    let (status, body) = prune(&first_child["run_id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["external_payloads_deleted"], 0, "{body}");
    assert!(super::retention::object(&root, &input).exists());

    let result_blob = fixture["child_result"]["blob"].as_str().unwrap();
    let result = upload(&app, result_blob).await;
    let (status, body) = finish(&app, &retry, json!({"type":"complete_workflow","result":external(&result)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = prune(&retry["run_id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["external_payloads_deleted"], 1, "{body}");
    assert!(!super::retention::object(&root, &input).exists());
    let resumed = take(&app, worker, queue).await;
    assert_eq!(resumed["run_id"], parent["run_id"]);
    let completed = resumed["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "ChildRunCompleted").unwrap();
    assert_eq!(completed["payload"]["result"], external(&result));
    assert_eq!(completed["payload"]["output"], external(&result));
    let path = format!("/api/external-payloads/v1/{}", result["reference_id"].as_str().unwrap());
    let (status, _, bytes) = request(&app, "GET", &path, "worker-token", "default", Some(&result), Body::empty()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, result_blob.as_bytes());

    let (status, body) = finish(&app, &resumed, json!({"type":"continue_as_new","arguments":external(&plain)})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let replacement = upload(&app, fixture["continued_input"]["blob"].as_str().unwrap()).await;
    let (status, body) = finish(&app, &resumed, json!({"type":"continue_as_new",
        "arguments":external(&replacement)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let successor = take(&app, worker, queue).await;
    assert_eq!(successor["workflow_id"], "protected-parent");
    assert_ne!(successor["run_id"], parent["run_id"]);
    assert_eq!(successor["arguments"], external(&replacement));
    let (status, body) = prune(&parent["run_id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["external_payloads_deleted"], 1, "{body}");
    assert!(!super::retention::object(&root, &result).exists());

    let (status, body) = finish(&app, &successor, json!({"type":"continue_as_new"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let inherited = take(&app, worker, queue).await;
    assert_eq!(inherited["workflow_id"], successor["workflow_id"]);
    assert_ne!(inherited["run_id"], successor["run_id"]);
    assert_eq!(inherited["arguments"], external(&replacement));
    let (status, body) = prune(&successor["run_id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["external_payloads_deleted"], 0, "{body}");
    assert!(super::retention::object(&root, &replacement).exists());
    let (status, body) = finish(&app, &inherited, json!({"type":"complete_workflow","result":fixture["result"]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = prune(&inherited["run_id"]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"][0]["external_payloads_deleted"], 1, "{body}");
    assert!(!super::retention::object(&root, &replacement).exists());
    assert_eq!(unclaimed(&database).await, 1, "only the refused plain arguments remain unclaimed");
    runtime.close().await;
    database.remove().await;
}

/// One described command of `kind`, which must show only metadata.
async fn described(app: &Router, workflow_id: &str, kind: &str) -> Value {
    let (status, body) = json_request(app, "GET", &format!("/api/workflows/{workflow_id}"), "operator-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let command = body["commands"].as_array().unwrap().iter().find(|command| command["type"] == kind).unwrap().clone();
    for field in ["payload", "external_payload", "external_storage", "reference_id", "sha256", "size_bytes", "arguments"] {
        assert!(command.get(field).is_none(), "{field}: {command}");
    }
    assert!(!command.to_string().contains("ep_"), "no reference identity: {command}");
    command
}

// `WorkflowController::oversizedPayloadPreview` over each command's stored
// envelope: only a stored external reference larger than the payload limit
// (2 MiB by default) omits the preview, and then the target name too. Native
// keeps a signal's stored reference in its signal record and a start's in the
// command row.
#[tokio::test]
async fn described_commands_omit_only_an_oversized_stored_reference() {
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    waiting_run(&app, "described-reference", json!({"worker_id":"describe-worker","task_queue":"described-reference",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    let reference = upload(&app, &argument("signal")).await;
    let (status, body) = json_request(&app, "POST", "/api/workflows/described-reference/signal/s", "operator-token",
        json!({"input":{"codec":"avro","external_payload":reference}})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let command = described(&app, "described-reference", "signal").await;
    assert_eq!((command["payload_preview_omitted"].clone(), command["target_name"].clone()), (json!(false), json!("s")), "{command}");
    let signal = command["id"].as_str().unwrap().to_owned();
    // The real stored reference is in the signal record, not the command row.
    let identity = reference["reference_id"].as_str().unwrap();
    assert_eq!(count(&database, sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM workflow_signal_records WHERE workflow_command_id='{signal}' AND arguments LIKE 'dw-native-external-payload-v1:%{identity}%'"))).await, 1);
    assert_eq!(count(&database, sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM workflow_commands WHERE id='{signal}' AND payload LIKE 'dw-native%'"))).await, 0);

    // The same stored reference, as native writes it, at sizes around the
    // limit, and counterfactuals that are not native stored references.
    let limit = 2 * 1024 * 1024_i64;
    let stored = |size: i64| {
        let mut reference = reference.clone();
        reference["size_bytes"] = json!(size);
        format!("dw-native-external-payload-v1:{reference}")
    };
    let cases = [
        (stored(limit), false),
        (stored(limit + 1), true),
        // Not native's exact prefix, so never read.
        (stored(limit + 1).replace("dw-native-external-payload-v1:", "DW-NATIVE-EXTERNAL-PAYLOAD-V1:"), false),
        (stored(limit + 1).replace("dw-native-external-payload-v1:", "dw-native-external-payload-v2:"), false),
        // Native's prefix with no valid reference after it.
        (format!("dw-native-external-payload-v1:{{\"size_bytes\":{}}}", limit + 1), false),
        // A large inline payload.
        (format!("dw-{}", "A".repeat(limit as usize + 1)), false),
    ];
    for (arguments, omitted) in &cases {
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_signal_records SET arguments='{arguments}' WHERE workflow_command_id='{signal}'"))).await;
        let command = described(&app, "described-reference", "signal").await;
        assert_eq!(command["payload_preview_omitted"], json!(omitted), "{}: {command}", &arguments[..arguments.len().min(48)]);
        assert_eq!(command.get("target_name").is_none(), *omitted, "{command}");
    }
    // An oversized reference in the signal's command row is not its input.
    database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE workflow_signal_records SET arguments='{}' WHERE workflow_command_id='{signal}'", stored(limit)))).await;
    database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE workflow_commands SET payload='{}' WHERE id='{signal}'", stored(limit + 1)))).await;
    let command = described(&app, "described-reference", "signal").await;
    assert_eq!((command["payload_preview_omitted"].clone(), command["target_name"].clone()), (json!(false), json!("s")), "{command}");

    // A start keeps its stored input reference in the command row.
    let start = described(&app, "described-reference", "start").await["id"].as_str().unwrap().to_owned();
    for (payload, omitted) in &cases {
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_commands SET payload='{payload}' WHERE id='{start}'"))).await;
        let command = described(&app, "described-reference", "start").await;
        assert_eq!(command["payload_preview_omitted"], json!(omitted), "start {}: {command}", &payload[..payload.len().min(48)]);
    }
    runtime.close().await;
    database.remove().await;
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history["events"].as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

async fn payload_rows(database: &TestDatabase) -> i64 {
    count(database, "SELECT COUNT(*) FROM runtime_external_payloads").await
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":commands})).await
}

async fn poll_task(app: &Router, worker: &str, queue: &str) -> Value {
    let (status, polled) = json_request(app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    polled["task"].clone()
}

/// Server #979: a signal whose arguments are above the namespace's threshold
/// is admitted by reference. Applying it reads the arguments back, and the
/// signal value, above the threshold too, is recorded by reference
/// (`externalizeForNamespace`). Before the fix the completion was refused as
/// `invalid_signal_arguments` and the run stayed waiting. A start and an
/// update of the same size are the controls.
#[tokio::test]
async fn a_signal_stored_by_reference_applies_and_records_its_value_by_reference() {
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    let large = |fill: &str| fill.repeat(70_000);
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token", json!({"worker_id":"apply-worker",
        "task_queue":"external-apply","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Control: a start of the same size, by reference.
    let start = upload(&app, &argument(&large("s"))).await;
    let (status, started) = json_request(&app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":"external-apply","workflow_type":"echo","task_queue":"external-apply",
            "input":{"codec":"avro","external_payload":start}})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let first = poll_task(&app, "apply-worker", "external-apply").await;
    assert_eq!(first["arguments"], json!({"codec":"avro","external_payload":start}), "{first}");
    let (status, body) = complete(&app, &first, json!([{"type":"open_signal_wait","signal_name":"approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let signal = upload(&app, &argument(&large("v"))).await;
    let (status, body) = json_request(&app, "POST", "/api/workflows/external-apply/signal/approve", "operator-token",
        json!({"input":{"codec":"avro","external_payload":signal}})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!((unclaimed(&database).await, payload_rows(&database).await), (0, 2));

    // The signal applies; the run closes instead of staying waiting.
    let resumed = poll_task(&app, "apply-worker", "external-apply").await;
    assert_eq!(resumed["run_id"], started["run_id"], "{resumed}");
    let (status, body) = complete(&app, &resumed, json!([{"type":"complete_workflow","result":{"codec":"avro","blob":argument("done")}}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("completed")), "{body}");

    // The value is the single argument, stored and claimed by reference.
    let value = durable_workflow_server::codec::ValueCodec::new().unwrap().encode(&Payload::String(large("v"))).unwrap();
    let (_, history) = json_request(&app, "GET", &format!("/api/workflows/external-apply/runs/{}/history", started["run_id"].as_str().unwrap()),
        "operator-token", Value::Null).await;
    let applied = events(&history, "SignalApplied");
    assert_eq!(applied.len(), 1, "{history}");
    let reference = &applied[0]["payload"]["value"]["external_payload"];
    assert_eq!(applied[0]["payload"]["value"]["codec"], "avro", "{}", applied[0]);
    assert_eq!((reference["sha256"].as_str(), reference["size_bytes"].as_i64()),
        (Some(digest(value.as_bytes()).as_str()), Some(value.len() as i64)), "{}", applied[0]);
    assert_ne!(reference["reference_id"], signal["reference_id"], "a value object of its own");
    assert_eq!((unclaimed(&database).await, payload_rows(&database).await), (0, 3));

    // Control: an update of the same size, by reference, applies too.
    waiting_run(&app, "external-apply-update", json!({"worker_id":"apply-update-worker","task_queue":"external-apply-update",
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"updates":["u"],"update_validators":[],"update_contracts":[{"name":"u","parameters":string_parameter()}]}}})).await;
    let update = upload(&app, &argument(&large("u"))).await;
    let (status, accepted) = json_request(&app, "POST", "/api/workflows/external-apply-update/update/u", "operator-token",
        json!({"input":{"codec":"avro","external_payload":update},"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let task = poll_task(&app, "apply-update-worker", "external-apply-update").await;
    let (status, body) = complete(&app, &task, json!([{"type":"complete_update","update_id":accepted["update_id"],
        "result":{"codec":"avro","blob":argument("updated")}}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
}

/// An inline signal is recorded against the namespace threshold too, as
/// `externalizeForNamespace` records any value: above it by reference,
/// at or below it inline, with no object written.
#[tokio::test]
async fn an_inline_signal_value_follows_the_namespace_threshold() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token", json!({"worker_id":"inline-worker",
        "task_queue":"inline-signal","runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let codec = durable_workflow_server::codec::ValueCodec::new().unwrap();
    for (workflow, threshold, inline) in [("inline-above", 16, false), ("inline-below", 4096, true)] {
        let (status, body) = json_request(&app, "PUT", "/api/namespaces/default/external-storage", "admin-token",
            json!({"driver":"local","enabled":true,"threshold_bytes":threshold,"config":{"uri":format!("file://{}",root.display())}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, started) = json_request(&app, "POST", "/api/workflows", "operator-token",
            json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":"inline-signal","input":[]})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let first = poll_task(&app, "inline-worker", "inline-signal").await;
        assert_eq!(complete(&app, &first, json!([{"type":"open_signal_wait","signal_name":"approve"}])).await.0, StatusCode::OK);
        let before = payload_rows(&database).await;
        let (status, body) = json_request(&app, "POST", &format!("/api/workflows/{workflow}/signal/approve"), "operator-token",
            json!({"input":{"codec":"avro","blob":argument("yes")}})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let resumed = poll_task(&app, "inline-worker", "inline-signal").await;
        let (status, body) = complete(&app, &resumed, json!([{"type":"complete_workflow","result":{"codec":"avro","blob":argument("done")}}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, history) = json_request(&app, "GET", &format!("/api/workflows/{workflow}/runs/{}/history", started["run_id"].as_str().unwrap()),
            "operator-token", Value::Null).await;
        let value = codec.encode(&Payload::String("yes".into())).unwrap();
        let recorded = &events(&history, "SignalApplied")[0]["payload"]["value"];
        if inline {
            assert_eq!(recorded, &json!({"codec":"avro","blob":value}), "{workflow}");
            assert_eq!(payload_rows(&database).await, before, "{workflow}: no object");
        } else {
            assert_eq!(recorded["external_payload"]["sha256"], json!(digest(value.as_bytes())), "{workflow}: {recorded}");
            assert_eq!((payload_rows(&database).await, unclaimed(&database).await), (before + 1, 0), "{workflow}");
        }
    }
    runtime.close().await;
}

/// Server #1802: a worker without payload protection offloads a large update
/// result. The completion is admitted with the verified reference, as a
/// workflow result is, rather than refused as `invalid_payload_envelope` on
/// every retry. The caller, the stored outcome, replay and the history export
/// each return the reference. Its size still takes the update result budget.
#[tokio::test]
async fn an_unprotected_update_result_reference_is_stored_and_answered_by_reference() {
    let temp = tempfile::tempdir().unwrap();
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &temp.path().join("objects")).await;
    let workflow = "plain-update-result";
    let worker = "plain-update-worker";
    waiting_run(&app, workflow, json!({"worker_id":worker,"task_queue":workflow,
        "runtime":"php","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"updates":["u"],"update_validators":[],"signals":["s"],
            "update_contracts":[{"name":"u","parameters":string_parameter()}]}}})).await;
    let caller = {
        let app = app.clone();
        tokio::spawn(async move {
            json_request(&app, "POST", &format!("/api/workflows/{workflow}/update/u"), "operator-token",
                json!({"input":{"codec":"avro","blob":argument("in")},"wait_for":"completed","wait_timeout_seconds":10})).await
        })
    };
    let task = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let task = poll_task(&app, worker, workflow).await;
            if task.is_object() {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("update workflow task");
    let update_id = events(&json!({"events":task["history_events"]}), "UpdateAccepted")[0]["payload"]["update_id"].clone();

    // Over the update result budget, by reference as inline: refused, and
    // nothing claimed.
    let oversized = upload(&app, &argument(&"o".repeat(300 * 1024))).await;
    let (status, body) = complete(&app, &task, json!([{"type":"complete_update","update_id":update_id,
        "result":{"codec":"avro","external_payload":oversized}}])).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::PAYLOAD_TOO_LARGE, json!("update_result_exceeds_budget")), "{body}");
    assert_eq!(unclaimed(&database).await, 1);

    let blob = argument(&"r".repeat(30 * 1024));
    let reference = upload(&app, &blob).await;
    let envelope = json!({"codec":"avro","external_payload":reference});
    let (status, body) = complete(&app, &task, json!([{"type":"complete_update","update_id":update_id,"result":envelope}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(unclaimed(&database).await, 1, "the result reference is claimed; the oversized one is not");

    let (status, answer) = caller.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!((answer["update_status"].clone(), answer["result_envelope"].clone()), (json!("completed"), envelope.clone()), "{answer}");
    assert!(answer["result"].is_null(), "{answer}");
    let (status, outcome) = json_request(&app, "GET", &format!("/api/workflows/{workflow}/updates/{}", update_id.as_str().unwrap()),
        "operator-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["result_envelope"], envelope, "{outcome}");

    // Replay: the next workflow task's history carries the reference.
    let (status, body) = json_request(&app, "POST", &format!("/api/workflows/{workflow}/signal/s"), "operator-token",
        json!({"input":[]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let replay = poll_task(&app, worker, workflow).await;
    assert_eq!(replay["run_id"], task["run_id"], "{replay}");
    let replayed = json!({"events":replay["history_events"]});
    let completed = events(&replayed, "UpdateCompleted");
    assert_eq!(completed.len(), 1, "{replay}");
    assert_eq!(completed[0]["payload"]["result"], envelope);

    let history = format!("/api/workflows/{workflow}/runs/{}/history", task["run_id"].as_str().unwrap());
    for path in [history.clone(), format!("{history}/export")] {
        let (status, exported) = json_request(&app, "GET", &path, "operator-token", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {exported}");
        let held = exported["events"].as_array().or(exported["history_events"].as_array()).expect("events")
            .iter().filter(|event| event["event_type"] == "UpdateCompleted" || event["type"] == "UpdateCompleted").collect::<Vec<_>>();
        assert_eq!(held.len(), 1, "{path}: {exported}");
        assert_eq!(held[0]["payload"]["result"], envelope, "{path}");
    }
    let path = format!("/api/external-payloads/v1/{}", reference["reference_id"].as_str().unwrap());
    let (status, _, bytes) = request(&app, "GET", &path, "worker-token", "default", Some(&reference), Body::empty()).await;
    assert_eq!((status, bytes.as_slice()), (StatusCode::OK, blob.as_bytes()));
    runtime.close().await;
    database.remove().await;
}

/// Server #1802: a side effect recorded by an unprotected reference keeps
/// the reference, alone, across a completion retry, replay, export and
/// retention, as a protected one does. `payload_codec` may name Avro.
#[tokio::test]
async fn an_unprotected_side_effect_result_reference_is_recorded_replayed_and_retained() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let worker = "plain-effect-worker";
    let workflow = "plain-external-effect";
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token",
        json!({"worker_id":worker,"task_queue":workflow,"runtime":"rust",
            "supported_workflow_types":["echo"],"supported_activity_types":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, run) = json_request(&app, "POST", "/api/workflows", "operator-token",
        json!({"workflow_id":workflow,"workflow_type":"echo","task_queue":workflow,"input":[]})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    let task = poll_task(&app, worker, workflow).await;
    let blob = argument(&"e".repeat(30 * 1024));
    let reference = upload(&app, &blob).await;
    let envelope = json!({"codec":"avro","external_payload":reference});
    for recorded in [true, false] {
        let (status, body) = complete(&app, &task, json!([
            {"type":"record_side_effect","payload_codec":"avro","result":envelope},
            {"type":"open_signal_wait","signal_name":"advance"},
        ])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["recorded"], recorded, "{body}");
    }
    assert_eq!(unclaimed(&database).await, 0);
    let (status, signaled) = json_request(&app, "POST", &format!("/api/workflows/{workflow}/signal/advance"),
        "operator-token", json!({"input":[]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signaled}");
    let replay = poll_task(&app, worker, workflow).await;
    let replayed = json!({"events":replay["history_events"]});
    let recorded = events(&replayed, "SideEffectRecorded");
    assert_eq!(recorded.len(), 1, "{replay}");
    assert_eq!(recorded[0]["payload"]["result"], envelope);
    let (status, body) = complete(&app, &replay, json!([{"type":"complete_workflow","result":{"codec":"avro","blob":argument("done")}}])).await;
    assert_eq!((status, body["run_status"].clone()), (StatusCode::OK, json!("completed")), "{body}");

    let history = format!("/api/workflows/{workflow}/runs/{}/history", run["run_id"].as_str().unwrap());
    for path in [history.clone(), format!("{history}/export")] {
        let (status, exported) = json_request(&app, "GET", &path, "operator-token", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {exported}");
        let held = exported["events"].as_array().or(exported["history_events"].as_array()).expect("events")
            .iter().filter(|event| event["event_type"] == "SideEffectRecorded" || event["type"] == "SideEffectRecorded").collect::<Vec<_>>();
        assert_eq!(held.len(), 1, "{path}: {exported}");
        assert_eq!(held[0]["payload"]["result"], envelope, "{path}");
    }
    let path = format!("/api/external-payloads/v1/{}", reference["reference_id"].as_str().unwrap());
    let (status, _, bytes) = request(&app, "GET", &path, "worker-token", "default", Some(&reference), Body::empty()).await;
    assert_eq!((status, bytes.as_slice()), (StatusCode::OK, blob.as_bytes()));

    let (status, pass) = super::retention::ns_request(&app, "POST", "/api/system/retention/pass",
        "default", json!({"run_ids":[run["run_id"]]})).await;
    assert_eq!(status, StatusCode::OK, "{pass}");
    assert_eq!((pass["results"][0]["outcome"].clone(), pass["results"][0]["external_payloads_deleted"].clone()),
        (json!("pruned"), json!(1)), "{pass}");
    assert!(!super::retention::object(&root, &reference).exists());
    runtime.close().await;
    database.remove().await;
}
