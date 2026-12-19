//! Server #1746: a service call whose request payload is stored by reference
//! (`{codec, external_payload}`). The caller's reference is read only in the
//! caller's namespace. A started run or a scheduled activity in the target
//! namespace holds a copy registered in the target namespace's storage; a
//! signal, update, query or carrier takes the bytes inline. What cannot be
//! read or carried fails the call with a typed failure, and a retried
//! completion or a cold replay keeps one call, one target and one copy.
use super::*;
use crate::authored_service_calls::service_events;

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/invoices/operations";
const CALLERS: &str = "callers";

fn start_invoice() -> Value {
    json!({"handler_binding_kind": "start_workflow", "handler_target_reference": "invoice",
        "handler_binding": {"workflow_type": "invoice", "queue": "invoices"}})
}

fn charge() -> Value {
    json!({"handler_binding_kind": "activity_execution", "handler_target_reference": "charge",
        "handler_binding": {"activity_type": "charge", "task_queue": "charges", "start_to_close_timeout_seconds": 60}})
}

fn approve() -> Value {
    json!({"handler_binding_kind": "signal_workflow", "handler_binding": {"signal_name": "approve", "workflow_instance_id": "ledger"}})
}

/// An endpoint `pay` and service `invoices` in `namespace` with these
/// operations, creating the namespace unless it is `default`.
async fn catalog(app: &Router, namespace: &str, operations: &[(&str, Value)]) {
    if namespace != "default" {
        namespaces::create(app, namespace).await;
    }
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "invoices"})),
    ] {
        let (status, body) = namespaces::scoped(app, namespace, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (name, definition) in operations {
        let mut definition = definition.clone();
        definition["operation_name"] = json!(name);
        definition["operation_mode"] = json!("sync");
        let (status, body) = namespaces::scoped(app, namespace, "POST", OPERATIONS, definition).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
}

/// Enables `namespace`'s local storage at `root`, storing by reference
/// anything above 16 bytes.
async fn enable(app: &Router, namespace: &str, root: &std::path::Path) {
    let (status, body) = namespaces::scoped(app, namespace, "PUT", &format!("/api/namespaces/{namespace}/external-storage"),
        json!({"driver": "local", "enabled": true, "threshold_bytes": 16, "config": {"uri": format!("file://{}", root.display())}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn blob(value: Payload) -> String {
    durable_workflow_server::codec::ValueCodec::new().unwrap().encode(&value).unwrap()
}

async fn upload(app: &Router, namespace: &str, blob: &str) -> Value {
    let (status, _, body) = request(app, "POST", "/api/external-payloads/v1", "test-token", namespace,
        Some(&metadata(blob.as_bytes())), Body::from(blob.to_owned())).await;
    assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice::<Value>(&body).unwrap()["reference"].clone()
}

async fn fetch(app: &Router, namespace: &str, reference: &Value) -> (StatusCode, Vec<u8>) {
    let path = format!("/api/external-payloads/v1/{}", reference["reference_id"].as_str().unwrap());
    let (status, _, body) = request(app, "GET", &path, "test-token", namespace, Some(reference), Body::empty()).await;
    (status, body)
}

fn external(reference: &Value) -> Value {
    json!({"codec": "avro", "external_payload": reference})
}

fn call(target: &str, operation: &str, key: &str, request: Value) -> Value {
    json!({"type": "start_service_operation", "namespace": target, "endpoint_name": "pay", "service_name": "invoices",
        "operation_name": operation, "request_payload": request, "idempotency_key": key, "mode_override": "sync",
        "wait_for": "completed", "metadata": {"caller_sdk_language": "sdk-php"}})
}

async fn worker(app: &Router, namespace: &str, id: &str, queue: &str, workflows: Value, activities: Value) {
    let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/register", json!({"worker_id": id,
        "task_queue": queue, "runtime": "php", "supported_workflow_types": workflows, "supported_activity_types": activities})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router, namespace: &str, worker: &str, queue: &str, kind: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let (status, body) = namespaces::scoped(app, namespace, "POST", &format!("/api/worker/{kind}-tasks/poll"),
                json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if !body["task"].is_null() {
                break body["task"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.unwrap_or_else(|_| panic!("{worker} claims a {kind} task"))
}

async fn complete(app: &Router, namespace: &str, task: &Value, commands: Value) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    namespaces::scoped(app, namespace, "POST", &path, completion(task, commands)).await
}

/// A caller run in `namespace` and its first claimed task.
async fn caller(app: &Router, namespace: &str, workflow: &str) -> (Value, Value) {
    worker(app, namespace, "caller-worker", CALLERS, json!(["echo"]), json!([])).await;
    let (status, started) = namespaces::scoped(app, namespace, "POST", "/api/workflows", json!({"workflow_id": workflow,
        "workflow_type": "echo", "task_queue": CALLERS, "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = claim(app, namespace, "caller-worker", CALLERS, "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    (started, task)
}

async fn history(app: &Router, namespace: &str, run: &Value) -> Value {
    let path = format!("/api/workflows/{}/runs/{}/history", run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
    let (status, body) = namespaces::scoped(app, namespace, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].clone()
}

async fn payloads(database: &TestDatabase, namespace: &str) -> i64 {
    count(database, sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM runtime_external_payloads WHERE namespace='{namespace}'"))).await
}

async fn retained(database: &TestDatabase, reference: &Value) -> bool {
    count(database, sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM runtime_external_payloads WHERE id='{}' AND retained_at IS NOT NULL",
        reference["reference_id"].as_str().unwrap()))).await == 1
}

fn config() -> ExternalPayloadConfig {
    let mut config = ExternalPayloadConfig::default();
    config.max_bytes = 8 * 1024 * 1024;
    config
}

async fn open(database: &TestDatabase, config: ExternalPayloadConfig) -> (Runtime, Router) {
    let runtime = database.open().await.unwrap().with_external_payload_config(config);
    let app = router(runtime.clone());
    (runtime, app)
}

#[tokio::test]
async fn a_started_target_holds_a_copy_of_the_callers_request_in_its_own_namespace() {
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let (runtime, app) = open(&database, config()).await;
    catalog(&app, BILLING, &[("invoice", start_invoice())]).await;
    enable(&app, "default", &temp.path().join("default")).await;
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let request = blob(Payload::String(format!("order-{}", "7".repeat(64))));
    let reference = upload(&app, "default", &request).await;
    let (caller_run, task) = caller(&app, "default", "external-start-caller").await;
    let command = call(BILLING, "invoice", "external-start", external(&reference));
    let (status, body) = complete(&app, "default", &task, json!([command])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");

    // The caller's history records the caller's own reference.
    let events = service_events(&history(&app, "default", &caller_run).await);
    assert_eq!(events.len(), 1, "{events:?}");
    let admitted = &events[0]["payload"];
    assert_eq!((events[0]["event_type"].clone(), admitted["status"].clone(), admitted["request_payload"].clone()),
        (json!("ServiceCallStarted"), json!("started"), external(&reference)), "{admitted}");
    let call_id = admitted["service_call_id"].as_str().unwrap().to_owned();

    // The target's worker reads a copy registered in `billing`, with the same
    // codec, size and digest, and never the caller's reference.
    worker(&app, BILLING, "invoice-worker", "invoices", json!(["invoice"]), json!([])).await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices", "workflow").await;
    assert_eq!(target["run_id"], admitted["linked_workflow_run_id"], "{target}");
    let copy = target["arguments"]["external_payload"].clone();
    assert_eq!(target["arguments"]["codec"], "avro", "{target}");
    assert_ne!(copy["reference_id"], reference["reference_id"], "{target}");
    assert_eq!((copy["size_bytes"].clone(), copy["sha256"].clone(), copy["codec"].clone()),
        (reference["size_bytes"].clone(), reference["sha256"].clone(), reference["codec"].clone()));
    assert_eq!(fetch(&app, BILLING, &copy).await, (StatusCode::OK, request.as_bytes().to_vec()));
    // Neither namespace reads the other's reference.
    assert_eq!(fetch(&app, "default", &copy).await.0, StatusCode::NOT_FOUND);
    assert_eq!(fetch(&app, BILLING, &reference).await.0, StatusCode::NOT_FOUND);
    assert!(retained(&database, &reference).await && retained(&database, &copy).await);
    let (status, shown) = namespaces::scoped(&app, BILLING, "GET", &format!("{OPERATIONS}/invoice/service-calls/{call_id}"), Value::Null).await;
    assert_eq!((status, shown["metadata"]["request_payload_copy"].clone()), (StatusCode::OK,
        json!({"namespace": BILLING, "reference_id": copy["reference_id"], "size_bytes": copy["size_bytes"]})), "{shown}");

    // A retried completion replays its receipt: no second call, target or copy.
    let (status, again) = complete(&app, "default", &task, json!([command])).await;
    assert_eq!((status, again["recorded"].clone()), (StatusCode::OK, json!(false)), "{again}");
    assert_eq!((payloads(&database, BILLING).await, payloads(&database, "default").await), (1, 1));

    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "complete_workflow",
        "result": envelope(Payload::String("paid".into()))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let resumed = claim(&app, "default", "caller-worker", CALLERS, "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "{resumed}");
    let events = service_events(&history(&app, "default", &caller_run).await);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{events:?}");
    assert_eq!(events[1]["payload"]["response_payload"], envelope(Payload::String("paid".into())));

    // Cold replay reads the same history; one call ran one target, and the
    // target namespace holds one copy.
    let fresh = database.open().await.unwrap();
    assert_eq!(service_events(&history(&router(fresh.clone()), "default", &caller_run).await), events);
    for (sql, expected) in [("SELECT COUNT(*) FROM workflow_service_calls", 1), ("SELECT COUNT(*) FROM workflow_runs WHERE namespace='billing'", 1)] {
        assert_eq!(count(&database, sql).await, expected, "{sql}");
    }
    assert_eq!((payloads(&database, BILLING).await, payloads(&database, "default").await), (1, 1));
    fresh.close().await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_activity_in_the_default_namespace_holds_a_copy_of_another_namespaces_request() {
    // The caller runs in `orders` and the operation is in `default`: the
    // copy is registered in `default`, never back in the caller's namespace.
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let (runtime, app) = open(&database, config()).await;
    catalog(&app, "default", &[("charge", charge())]).await;
    namespaces::create(&app, "orders").await;
    enable(&app, "orders", &temp.path().join("orders")).await;
    enable(&app, "default", &temp.path().join("default")).await;
    let request = blob(Payload::Array(vec![Payload::String(format!("card-{}", "4".repeat(64)))]));
    let reference = upload(&app, "orders", &request).await;
    let (caller_run, task) = caller(&app, "orders", "external-activity-caller").await;
    let (status, body) = complete(&app, "orders", &task, json!([call("default", "charge", "external-activity", external(&reference))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");

    worker(&app, "default", "charge-worker", "charges", json!([]), json!(["charge"])).await;
    let activity = claim(&app, "default", "charge-worker", "charges", "activity").await;
    let copy = activity["arguments"]["external_payload"].clone();
    assert!(copy["reference_id"].is_string() && copy["reference_id"] != reference["reference_id"], "{activity}");
    assert_eq!(fetch(&app, "default", &copy).await, (StatusCode::OK, request.as_bytes().to_vec()));
    assert_eq!(fetch(&app, "orders", &copy).await.0, StatusCode::NOT_FOUND);
    assert_eq!((payloads(&database, "default").await, payloads(&database, "orders").await), (1, 1));
    assert!(retained(&database, &copy).await && retained(&database, &reference).await);

    let path = format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap());
    let (status, answer) = namespaces::scoped(&app, "default", "POST", &path, json!({"lease_owner": activity["lease_owner"],
        "activity_attempt_id": activity["activity_attempt_id"], "result": envelope(Payload::String("charged".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let resumed = claim(&app, "orders", "caller-worker", CALLERS, "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "{resumed}");
    let events = service_events(&history(&app, "orders", &caller_run).await);
    assert_eq!(events.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallCompleted")], "{events:?}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_signal_takes_the_callers_request_inline() {
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let (runtime, app) = open(&database, config()).await;
    catalog(&app, BILLING, &[("approve", approve())]).await;
    enable(&app, "default", &temp.path().join("default")).await;
    enable(&app, BILLING, &temp.path().join("billing")).await;
    worker(&app, BILLING, "ledger-worker", "ledgers", json!(["ledger"]), json!([])).await;
    let (status, ledger) = namespaces::scoped(&app, BILLING, "POST", "/api/workflows", json!({"workflow_id": "ledger",
        "workflow_type": "ledger", "task_queue": "ledgers", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{ledger}");
    let first = claim(&app, BILLING, "ledger-worker", "ledgers", "workflow").await;
    let (status, body) = complete(&app, BILLING, &first, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let request = blob(Payload::Array(vec![Payload::String(format!("approved-{}", "9".repeat(64)))]));
    let reference = upload(&app, "default", &request).await;
    let (caller_run, task) = caller(&app, "default", "external-signal-caller").await;
    let (status, body) = complete(&app, "default", &task, json!([call(BILLING, "approve", "external-signal", external(&reference))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let events = service_events(&history(&app, "default", &caller_run).await);
    assert_eq!((events.len(), events[0]["event_type"].clone(), events[0]["payload"]["status"].clone()),
        (1, json!("ServiceCallCompleted"), json!("completed")), "{events:?}");
    // The target's signal holds the bytes, and nothing was copied.
    assert_eq!(count(&database, sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM workflow_signal_records WHERE arguments='{request}'"))).await, 1);
    assert_eq!(payloads(&database, BILLING).await, 0);
    assert!(retained(&database, &reference).await, "the caller's history holds its reference");
    runtime.close().await;
    database.remove().await;
}

/// The caller's next turn after a call that failed at admission, and that
/// failure's reason and message.
async fn failed(app: &Router, caller_run: &Value, task: &Value, command: Value) -> (Value, String, String) {
    let (status, body) = complete(app, "default", task, json!([command.clone()])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let events = service_events(&history(app, "default", caller_run).await);
    let last = events.last().unwrap();
    assert_eq!(last["event_type"], "ServiceCallFailed", "{command}: {last}");
    let resumed = claim(app, "default", "caller-worker", CALLERS, "workflow").await;
    assert_eq!(resumed["run_id"], caller_run["run_id"], "a typed failure resumes the caller: {resumed}");
    assert_eq!((last["event_type"].clone(), last["payload"]["outcome"].clone(), last["payload"]["request_payload"].clone()),
        (json!("ServiceCallFailed"), json!("handler_failed"), command["request_payload"].clone()), "{last}");
    let message = last["payload"]["message"].as_str().unwrap().to_owned();
    assert!(!message.is_empty() && !message.contains("file://"), "{message}");
    (resumed, last["payload"]["exception_type"].as_str().unwrap().to_owned(), message)
}

#[tokio::test]
async fn what_cannot_be_read_or_carried_fails_the_call_with_a_typed_failure() {
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let mut config = config();
    // One object fits the target namespace's quota: its own upload below.
    config.namespace_overrides = json!({"billing": {"max_objects": 1}});
    let (runtime, app) = open(&database, config).await;
    catalog(&app, BILLING, &[("invoice", start_invoice()), ("approve", approve())]).await;
    let caller_root = temp.path().join("default");
    enable(&app, "default", &caller_root).await;
    let (caller_run, task) = caller(&app, "default", "external-failures").await;
    let small = blob(Payload::String(format!("order-{}", "1".repeat(64))));

    // No such reference in the caller's namespace.
    let missing = json!({"schema": "durable-workflow.v2.runtime-external-payload-reference.v1",
        "reference_id": "ep_01JABCDEFGHJKMNPQRSTVWXYZ0", "codec": "avro", "size_bytes": small.len(), "sha256": digest(small.as_bytes())});
    let (task, reason, _) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "missing", external(&missing))).await;
    assert_eq!(reason, "external_request_payload_not_found");

    // Another namespace's reference reads as missing, and stays untouched.
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let foreign = upload(&app, BILLING, &small).await;
    let (task, reason, message) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "foreign", external(&foreign))).await;
    assert_eq!(reason, "external_request_payload_not_found");
    assert!(!message.contains(foreign["reference_id"].as_str().unwrap()), "{message}");
    assert!(!retained(&database, &foreign).await, "the other namespace's object is not claimed");
    // The target stores nothing by reference for the next cases.
    let (status, body) = namespaces::scoped(&app, BILLING, "PUT", &format!("/api/namespaces/{BILLING}/external-storage"),
        json!({"driver": "local", "enabled": false})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A reference whose digest does not match its registration, and one
    // whose stored bytes were changed.
    let reference = upload(&app, "default", &small).await;
    let mut forged = reference.clone();
    forged["sha256"] = json!(digest(b"something else"));
    let (task, reason, _) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "forged", external(&forged))).await;
    assert_eq!(reason, "external_request_payload_integrity_mismatch");
    let tampered = blob(Payload::String(format!("order-{}", "2".repeat(64))));
    let tampered_reference = upload(&app, "default", &tampered).await;
    let sha = tampered_reference["sha256"].as_str().unwrap();
    let object = caller_root.join("avro").join(&sha[..2]).join(sha);
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, "x".repeat(tampered.len())).unwrap();
    let (task, reason, _) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "tampered", external(&tampered_reference))).await;
    assert_eq!(reason, "external_request_payload_integrity_mismatch");

    // Above the inline limit (DW_MAX_PAYLOAD_BYTES, 2 MiB): a signal reads
    // its request inline, and a start has no target storage to hold a copy.
    let large = blob(Payload::String("x".repeat(3 * 1024 * 1024)));
    let large_reference = upload(&app, "default", &large).await;
    let (task, reason, _) = failed(&app, &caller_run, &task, call(BILLING, "approve", "too-large", external(&large_reference))).await;
    assert_eq!(reason, "external_request_payload_too_large");
    let (task, reason, message) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "no-storage", external(&large_reference))).await;
    assert_eq!(reason, "external_request_payload_target_storage_unavailable");
    assert!(message.contains("[billing]"), "{message}");

    // The target's quota, already spent by its own object, refuses a copy of
    // bytes it does not hold. (Bytes it holds reuse its registration.)
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let other = upload(&app, "default", &blob(Payload::String(format!("order-{}", "3".repeat(64))))).await;
    let (_, reason, _) = failed(&app, &caller_run, &task, call(BILLING, "invoice", "quota", external(&other))).await;
    assert_eq!(reason, "external_request_payload_target_quota_exceeded");

    // Nothing started in the target, and it registered nothing but its own
    // upload.
    assert_eq!(count(&database, "SELECT COUNT(*) FROM workflow_runs WHERE namespace='billing'").await, 0);
    assert_eq!(payloads(&database, BILLING).await, 1);
    assert_eq!(count(&database, "SELECT COUNT(*) FROM workflow_service_calls WHERE status='failed'").await, 7);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_client_call_reads_its_request_only_in_the_operations_namespace() {
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let (runtime, app) = open(&database, config()).await;
    catalog(&app, BILLING, &[("invoice", start_invoice())]).await;
    enable(&app, "default", &temp.path().join("default")).await;
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let request = blob(Payload::Array(vec![Payload::String(format!("order-{}", "3".repeat(64)))]));
    let own = upload(&app, BILLING, &request).await;
    let elsewhere = upload(&app, "default", &request).await;
    let execute = format!("{OPERATIONS}/invoice/execute");

    // Another namespace's reference is not found, before anything is written.
    let (status, refused) = namespaces::scoped(&app, BILLING, "POST", &execute,
        json!({"arguments": external(&elsewhere), "mode_override": "async"})).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::NOT_FOUND, json!("external_payload_not_found")), "{refused}");
    assert_eq!(count(&database, "SELECT COUNT(*) FROM workflow_service_calls").await, 0);

    // The started run holds the operation namespace's own reference.
    let (status, executed) = namespaces::scoped(&app, BILLING, "POST", &execute,
        json!({"arguments": external(&own), "mode_override": "async"})).await;
    assert_eq!((status, executed["status"].clone()), (StatusCode::OK, json!("started")), "{executed}");
    worker(&app, BILLING, "invoice-worker", "invoices", json!(["invoice"]), json!([])).await;
    let target = claim(&app, BILLING, "invoice-worker", "invoices", "workflow").await;
    assert_eq!(target["run_id"], executed["linked_workflow_run_id"], "{target}");
    assert_eq!(target["arguments"], external(&own), "{target}");
    assert!(retained(&database, &own).await && !retained(&database, &elsewhere).await);
    assert_eq!(payloads(&database, BILLING).await, 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_carrier_receives_the_request_inline_and_never_a_reference() {
    use crate::carrier_service_calls::{Reply, carrier, carriers, requests};
    let (url, log) = carrier(vec![Reply::Succeed]).await;
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let runtime = database.open_with_carriers(carriers(&url, json!({}))).await.unwrap().with_external_payload_config(config());
    let app = router(runtime.clone());
    catalog(&app, BILLING, &[("charge", json!({"handler_binding_kind": "invocable_http", "handler_target_reference": "billing.charge",
        "handler_binding": {"carrier": "billing-http", "handler": "billing.charge", "task_queue": "payments"}}))]).await;
    enable(&app, "default", &temp.path().join("default")).await;
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let request = blob(Payload::Array(vec![Payload::String(format!("card-{}", "5".repeat(64)))]));
    let inline = json!({"codec": "avro", "blob": request});

    // An authored call from another namespace.
    let reference = upload(&app, "default", &request).await;
    let (caller_run, task) = caller(&app, "default", "external-carrier-caller").await;
    let (status, body) = complete(&app, "default", &task, json!([call(BILLING, "charge", "external-carrier", external(&reference))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let seen = requests(&log, 1).await;
    assert_eq!(seen[0].body["payloads"]["arguments"], inline, "{}", seen[0].body);
    claim(&app, "default", "caller-worker", CALLERS, "workflow").await;
    let events = service_events(&history(&app, "default", &caller_run).await);
    assert_eq!(events.last().unwrap()["event_type"], "ServiceCallCompleted", "{events:?}");

    // A client call naming the operation namespace's own reference.
    let own = upload(&app, BILLING, &request).await;
    let (status, executed) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/charge/execute"),
        json!({"arguments": external(&own)})).await;
    assert_eq!((status, executed["status"].clone()), (StatusCode::OK, json!("completed")), "{executed}");
    let seen = requests(&log, 2).await;
    for request in &seen {
        assert_eq!(request.body["payloads"]["arguments"], inline, "{}", request.body);
        let sent = request.body.to_string();
        assert!(!sent.contains("external_payload") && !sent.contains("file://") && !sent.contains("ep_"), "{sent}");
    }
    // Nothing was copied for the carrier.
    assert_eq!(payloads(&database, BILLING).await, 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_caller_the_targets_policy_refuses_spends_none_of_its_storage() {
    let temp = tempfile::tempdir().unwrap();
    let database = TestDatabase::new().await;
    let (runtime, app) = open(&database, config()).await;
    let mut denied = start_invoice();
    denied["boundary_policy"] = json!({"deny_callers": ["default"]});
    catalog(&app, BILLING, &[("denied", denied)]).await;
    enable(&app, "default", &temp.path().join("default")).await;
    enable(&app, BILLING, &temp.path().join("billing")).await;
    let reference = upload(&app, "default", &blob(Payload::String(format!("order-{}", "8".repeat(64))))).await;
    let (caller_run, task) = caller(&app, "default", "external-refused").await;
    let (status, body) = complete(&app, "default", &task, json!([call(BILLING, "denied", "refused", external(&reference))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let events = service_events(&history(&app, "default", &caller_run).await);
    let last = events.last().unwrap();
    assert_eq!((last["event_type"].clone(), last["payload"]["outcome"].clone()),
        (json!("ServiceCallFailed"), json!("rejected_forbidden")), "{last}");
    // The boundary's refusal: nothing was copied into the target namespace,
    // and nothing started there.
    assert_eq!(payloads(&database, BILLING).await, 0);
    assert_eq!(count(&database, "SELECT COUNT(*) FROM workflow_runs WHERE namespace='billing'").await, 0);
    runtime.close().await;
    database.remove().await;
}
