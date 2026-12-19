use super::*;

// Server #1746, the contract and the flip: native advertises
// `start_service_operation` and its Nexus cooperative cancellation, publishes
// `nexus_contract` with `capabilities.nexus: true`, offers a caller whose
// history needs that capability only to workers that declare it
// (`WorkflowReplayEligibility`), and runs the command options the earlier
// slices refused.

const BILLING: &str = "billing";
const OPERATIONS: &str = "/api/service-endpoints/pay/services/invoices/operations";

async fn billing_catalog(app: &Router, operations: &[(&str, Value)]) {
    namespaces::create(app, BILLING).await;
    for (path, body) in [
        ("/api/service-endpoints", json!({"endpoint_name": "pay"})),
        ("/api/service-endpoints/pay/services", json!({"service_name": "invoices"})),
    ] {
        let (status, body) = namespaces::scoped(app, BILLING, "POST", path, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    for (name, definition) in operations {
        let mut definition = definition.clone();
        definition["operation_name"] = json!(name);
        if definition.get("operation_mode").is_none() {
            definition["operation_mode"] = json!("sync");
        }
        let (status, body) = namespaces::scoped(app, BILLING, "POST", OPERATIONS, definition).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
}

fn start_invoice(binding: Value) -> Value {
    let mut handler = json!({"workflow_type": "invoice", "queue": "invoices"});
    for (key, value) in binding.as_object().cloned().unwrap_or_default() {
        handler[key] = value;
    }
    json!({"handler_binding_kind": "start_workflow", "handler_target_reference": "invoice", "handler_binding": handler,
        "cancellation_policy": {"allow_cancel": true, "propagate_to_linked_workflow": true}})
}

fn call_command(operation: &str, key: &str, options: Value) -> Value {
    let mut command = json!({"type": "start_service_operation", "namespace": BILLING, "endpoint_name": "pay",
        "service_name": "invoices", "operation_name": operation, "request_payload": envelope(Payload::String("order-7".into())),
        "idempotency_key": key, "mode_override": "sync", "wait_for": "completed",
        "metadata": {"caller_sdk_language": "sdk-php"}});
    for (key, value) in options.as_object().cloned().unwrap_or_default() {
        command[key] = value;
    }
    command
}

async fn register_worker(app: &Router, namespace: &str, worker: &str, queue: &str, kind: &str, capabilities: Value) {
    let body = json!({"worker_id": worker, "task_queue": queue, "runtime": "php", "supported_workflow_types": [kind],
        "supported_activity_types": [], "capabilities": capabilities});
    let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn poll_once(app: &Router, namespace: &str, worker: &str, queue: &str) -> Value {
    let (status, body) = namespaces::scoped(app, namespace, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": worker, "task_queue": queue, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn claim(app: &Router, namespace: &str, worker: &str, queue: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = poll_once(app, namespace, worker, queue).await;
            if !task.is_null() {
                break task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await.unwrap_or_else(|_| panic!("{worker} claims a task"))
}

async fn complete(app: &Router, namespace: &str, task: &Value, commands: Value) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    namespaces::scoped(app, namespace, "POST", &path, completion(task, commands)).await
}

async fn scoped_history(app: &Router, namespace: &str, workflow: &Value, run: &Value) -> Value {
    let (status, body) = namespaces::scoped(app, namespace, "GET",
        &format!("/api/workflows/{}/runs/{}/history", workflow.as_str().unwrap(), run.as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["events"].clone()
}

fn service_events(history: &Value) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("ServiceCall")))
        .cloned()
        .collect()
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

async fn shown(app: &Router, operation: &str, call: &str) -> Value {
    let (status, body) = namespaces::scoped(app, BILLING, "GET", &format!("{OPERATIONS}/{operation}/service-calls/{call}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn rows(database: &TestDatabase, sql: &str) -> Vec<(String, String)> {
    text_rows(database, sql, sql, sql).await
}

/// A caller in `default` with its first task leased by `caller-worker`.
async fn caller(app: &Router, workflow: &str) -> (Value, Value) {
    let (status, caller) = request(app, "POST", "/api/workflows", json!({"workflow_id": workflow, "workflow_type": "echo",
        "task_queue": "test", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{caller}");
    let task = claim(app, "default", "caller-worker", "test").await;
    assert_eq!(task["run_id"], caller["run_id"], "{task}");
    (caller, task)
}

#[tokio::test]
async fn native_advertises_authored_service_calls_and_publishes_the_nexus_contract() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!((info["capabilities"]["nexus"].clone(), info["capabilities"]["nexus_caller_history"].clone(),
        info["capabilities"]["service_catalog"].clone(), info["capabilities"]["service_execution"].clone()),
        (json!(true), json!(true), json!(true), json!(true)), "{info}");
    assert!(info["native_unqualified"].get("capabilities.nexus").is_none(), "{info}");

    // The worker protocol lists the command and the Nexus cooperative
    // cancellation as the PHP Server's `WorkerProtocol::serverCapabilities`
    // did, on cluster info and on every worker-plane answer.
    let advertised = |capabilities: &Value| {
        let commands = capabilities["supported_workflow_task_commands"].as_array().cloned().unwrap_or_default();
        (commands.contains(&json!("start_service_operation")), capabilities["nexus_cooperative_cancellation"].clone(),
            capabilities["nexus_cooperative_cancellation_binding_kinds"].clone(), capabilities["cooperative_cancellation"].clone())
    };
    let expected = (true, json!(true), json!(["workflow_run"]), json!(true));
    assert_eq!(advertised(&info["worker_protocol"]["server_capabilities"]), expected, "{info}");
    let (status, registered) = namespaces::scoped(&app, "default", "POST", "/api/worker/register", json!({"worker_id": "nexus-worker",
        "task_queue": "test", "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": []})).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(advertised(&registered["server_capabilities"]), expected, "{registered}");
    let (status, polled) = namespaces::scoped(&app, "default", "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "nexus-worker", "task_queue": "test", "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    assert_eq!(advertised(&polled["server_capabilities"]), expected, "{polled}");

    // The PHP Server's `NexusContract::manifest`, with the native runner.
    let contract = &info["nexus_contract"];
    assert_eq!((contract["schema"].clone(), contract["version"].clone(), contract["result_schema"].clone(),
        contract["result_version"].clone(), contract["authority_document"].clone(), contract["cluster_info_key"].clone(),
        contract["capability_flag"].clone(), contract["underlying_execution_contract"].clone(),
        contract["platform_conformance_suite_authority"].clone()),
        (json!("durable-workflow.v2.nexus.contract"), json!(2), json!("durable-workflow.v2.nexus-runtime.result"), json!(1),
            json!("docs/contracts/nexus.md"), json!("nexus_contract"), json!("nexus"),
            json!("durable-workflow.v2.service-execution.contract"), json!("durable-workflow.v2.platform-conformance.suite")),
        "{contract}");
    assert_eq!(contract["addressing"]["durable_call_id_field"], "service_call_id", "{contract}");
    assert_eq!(contract["wire_surface"]["caller_history"], "GET /api/workflows/{workflowId}/runs/{runId}/nexus-operations");
    assert_eq!(contract["operation_modes"], json!(["sync", "async", "sync_with_durable_reference"]));
    assert_eq!(contract["lifecycle_statuses"], json!(["pending", "accepted", "started", "completed", "failed", "cancelled"]));
    assert_eq!(contract["outcomes"].as_array().map(Vec::len), Some(11), "{contract}");
    assert_eq!(contract["handler_binding_kinds"], json!(["workflow_run", "workflow_update", "workflow_signal", "workflow_query",
        "activity_execution", "invocable_carrier_request"]));
    assert_eq!(contract["required_scenarios"].as_array().map(Vec::len), Some(14), "{contract}");
    assert_eq!(contract["result_gate"]["schema"], "durable-workflow.v2.nexus-runtime.result.gate");
    let runner = &contract["host_runner_contract"];
    assert_eq!((runner["status"].clone(), runner["runner_path"].clone(), runner["runner_command"].clone(), runner["result_files"].clone()),
        (json!("required_for_passing_nexus_conformance"), json!("scripts/conformance/native-sdk-published-artifacts.sh"),
            json!("scripts/conformance/native-sdk-published-artifacts.sh --scope nexus --result-dir <result-dir>"),
            json!(["nexus-result.json"])), "{runner}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_caller_whose_cancellation_needs_the_nexus_capability_goes_only_to_a_worker_that_declares_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice(json!({})))]).await;
    let capable = json!(["cooperative_cancellation", "nexus_cooperative_cancellation"]);
    register_worker(&app, "default", "caller-worker", "test", "echo", capable.clone()).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", capable.clone()).await;
    let (caller, task) = caller(&app, "gated-caller").await;
    let (status, body) = complete(&app, "default", &task, json!([call_command("invoice", "gated-key", json!({}))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &target, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A worker that serves cooperative cancellation without the Nexus
    // capability joins the caller's queue after the call.
    register_worker(&app, "default", "older-worker", "test", "echo", json!(["cooperative_cancellation"])).await;
    let (status, requested) = request(&app, "POST", "/api/workflows/gated-caller/request-cancellation",
        json!({"reason": "shutting down", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");

    // The caller's open sync call needs the capability to replay the
    // request, so the older worker is never offered the task.
    for _ in 0..3 {
        assert!(poll_once(&app, "default", "older-worker", "test").await.is_null(), "the older worker claims nothing");
    }
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    assert_eq!(resumed["run_id"], caller["run_id"], "{resumed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_caller_without_an_open_nexus_call_keeps_its_cooperative_workers() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_worker(&app, "default", "older-worker", "test", "echo", json!(["cooperative_cancellation"])).await;
    let (caller, task) = {
        let (status, caller) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "plain-caller", "workflow_type": "echo",
            "task_queue": "test", "input": envelope(Payload::Null)})).await;
        assert_eq!(status, StatusCode::CREATED, "{caller}");
        (caller, claim(&app, "default", "older-worker", "test").await)
    };
    let (status, body) = complete(&app, "default", &task, json!([{"type": "open_signal_wait", "signal_name": "go"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, requested) = request(&app, "POST", "/api/workflows/plain-caller/request-cancellation",
        json!({"reason": "shutting down", "cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let resumed = claim(&app, "default", "older-worker", "test").await;
    assert_eq!(resumed["run_id"], caller["run_id"], "{resumed}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_start_call_carries_its_labels_memo_search_attributes_and_duplicate_policy_to_the_target() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice(json!({}))),
        ("fixed", start_invoice(json!({"workflow_instance_id": "invoice-fixed"})))]).await;
    let (status, body) = namespaces::scoped(&app, BILLING, "POST", "/api/search-attributes",
        json!({"name": "region", "type": "keyword"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    register_worker(&app, "default", "caller-worker", "test", "echo", json!([])).await;
    let (caller, task) = caller(&app, "options-caller").await;
    let options = json!({"labels": {"team": "billing"}, "memo": {"customer": "c-9"}, "search_attributes": {"region": "eu"},
        "target_workflow_run_id": "01JTARGETRUN00000000000000", "request_payload_reference": "s3://requests/order-7",
        "business_key": "order-7"});
    let (status, body) = complete(&app, "default", &task, json!([call_command("invoice", "options-1", options),
        call_command("fixed", "fixed-1", json!({}))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let admitted = service_events(&history);
    assert_eq!(admitted.iter().map(|event| event["event_type"].clone()).collect::<Vec<_>>(),
        [json!("ServiceCallStarted"), json!("ServiceCallStarted")], "{history}");
    let started = &admitted[0]["payload"];
    let target = started["linked_workflow_instance_id"].clone();
    let target_run = started["linked_workflow_run_id"].clone();

    // The target's start records the call's labels, memo and search
    // attributes, as `workflowStartOptions` passes them to the start.
    let (status, described) = namespaces::scoped(&app, BILLING, "GET", &format!("/api/workflows/{}", target.as_str().unwrap()),
        Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!((described["memo"]["customer"].clone(), described["search_attributes"]["region"].clone(),
        described["business_key"].clone()), (json!("c-9"), json!("eu"), json!("order-7")), "{described}");
    let target_history = scoped_history(&app, BILLING, &target, &target_run).await;
    let accepted = &events(&target_history, "StartAccepted")[0]["payload"];
    assert_eq!((accepted["visibility_labels"].clone(), accepted["memo"]["customer"].clone(), accepted["search_attributes"]["region"].clone()),
        (json!({"team": "billing"}), json!("c-9"), json!("eu")), "{accepted}");
    assert_eq!(events(&target_history, "WorkflowStarted")[0]["payload"]["visibility_labels"], json!({"team": "billing"}));
    let labelled = format!("SELECT r.id,i.id FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id \
        WHERE r.id='{}' AND r.visibility_labels IS NOT NULL AND i.visibility_labels IS NOT NULL", target_run.as_str().unwrap());
    assert_eq!(rows(&database, &labelled).await.len(), 1, "the run and instance record the labels");
    // `request_payload_reference` is the call's input reference.
    let call = shown(&app, "invoice", started["service_call_id"].as_str().unwrap()).await;
    assert_eq!(call["status"], "started", "{call}");
    assert_eq!(rows(&database, &format!("SELECT id,input_payload_reference FROM workflow_service_calls WHERE id='{}'",
        started["service_call_id"].as_str().unwrap())).await[0].1, "s3://requests/order-7");

    // `duplicate_start_policy` decides a start of an instance the binding
    // names while it runs: `return_existing_active` links the running one,
    // and the default rejects the duplicate as a typed failure.
    let fixed = &admitted[1]["payload"];
    assert_eq!(fixed["linked_workflow_instance_id"], "invoice-fixed", "{fixed}");
    register_worker(&app, "default", "caller-worker-2", "test", "echo", json!([])).await;
    let (second, task) = {
        let (status, caller) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "options-again", "workflow_type": "echo",
            "task_queue": "test", "input": envelope(Payload::Null)})).await;
        assert_eq!(status, StatusCode::CREATED, "{caller}");
        (caller, claim(&app, "default", "caller-worker-2", "test").await)
    };
    let (status, body) = complete(&app, "default", &task, json!([
        call_command("fixed", "fixed-2", json!({"duplicate_start_policy": "return_existing_active"})),
        call_command("fixed", "fixed-3", json!({"duplicate_start_policy": "reject_duplicate"})),
    ])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let history = scoped_history(&app, "default", &second["workflow_id"], &second["run_id"]).await;
    let admitted = service_events(&history);
    assert_eq!(admitted.iter().map(|event| (event["event_type"].clone(), event["payload"]["linked_workflow_run_id"].clone(),
        event["payload"]["exception_type"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallStarted"), fixed["linked_workflow_run_id"].clone(), Value::Null),
            (json!("ServiceCallFailed"), Value::Null, json!("instance_already_started"))], "{history}");
    let linked = shown(&app, "fixed", admitted[0]["payload"]["service_call_id"].as_str().unwrap()).await;
    assert_eq!(linked["metadata"]["control_plane"]["outcome"], "returned_existing_active", "{linked}");
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE workflow_instance_id='invoice-fixed'").await.len(), 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_service_call_id_reattaches_the_callers_own_call_and_types_an_unknown_one() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice(json!({})))]).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", json!([])).await;
    register_worker(&app, BILLING, "invoice-worker", "invoices", "invoice", json!([])).await;
    let (caller, task) = caller(&app, "reattach-caller").await;
    // A call that waits only for acceptance, so the caller resumes at
    // admission and can reattach.
    let (status, body) = complete(&app, "default", &task, json!([call_command("invoice", "reattach-1",
        json!({"wait_for": "accepted"}))])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let call = service_events(&history)[0]["payload"]["service_call_id"].as_str().unwrap().to_owned();
    let resumed = claim(&app, "default", "caller-worker", "test").await;

    // The caller names its call: native records an admission for the same
    // call at the next sequence and starts nothing. A call id that does
    // not exist fails as `service_call_not_found`, with nothing written.
    let mut reattach = call_command("invoice", "unused", json!({"service_call_id": call}));
    reattach.as_object_mut().unwrap().remove("idempotency_key");
    let mut unknown = call_command("invoice", "unused", json!({"service_call_id": "01JNOSUCHSERVICECALL000000"}));
    unknown.as_object_mut().unwrap().remove("idempotency_key");
    let (status, body) = complete(&app, "default", &resumed, json!([reattach, unknown])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let admitted = service_events(&history);
    assert_eq!(admitted.iter().map(|event| (event["event_type"].clone(), event["payload"]["sequence"].clone(),
        event["payload"]["service_call_id"].clone(), event["payload"]["exception_type"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallStarted"), json!(1), json!(call), Value::Null),
            (json!("ServiceCallStarted"), json!(2), json!(call), Value::Null),
            (json!("ServiceCallFailed"), json!(3), json!("01JNOSUCHSERVICECALL000000"), json!("service_call_not_found"))],
        "{history}");
    assert_eq!(rows(&database, "SELECT id,status FROM workflow_service_calls").await, [(call.clone(), "started".to_owned())]);
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE namespace='billing'").await.len(), 1);

    // The reattached sequence waits for the call, so the target's close
    // delivers its outcome there.
    let target = claim(&app, BILLING, "invoice-worker", "invoices").await;
    let (status, body) = complete(&app, BILLING, &target,
        json!([{"type": "complete_workflow", "result": envelope(Payload::String("paid".into()))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let completed = events(&history, "ServiceCallCompleted");
    assert_eq!(completed.iter().map(|event| event["payload"]["sequence"].clone()).collect::<Vec<_>>(), [json!(2)], "{history}");

    // Another caller cannot reattach the call.
    register_worker(&app, "default", "other-worker", "other", "echo", json!([])).await;
    let (status, other) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "reattach-other", "workflow_type": "echo",
        "task_queue": "other", "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let task = claim(&app, "default", "other-worker", "other").await;
    assert_eq!(task["run_id"], other["run_id"], "{task}");
    let mut foreign = call_command("invoice", "unused", json!({"service_call_id": call}));
    foreign.as_object_mut().unwrap().remove("idempotency_key");
    let (status, body) = complete(&app, "default", &task, json!([foreign])).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::FORBIDDEN, json!("service_operation_forbidden")), "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_external_request_payload_the_caller_cannot_read_fails_the_call_with_a_typed_failure() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice(json!({})))]).await;
    register_worker(&app, "default", "caller-worker", "test", "echo", json!([])).await;
    let (caller, task) = caller(&app, "external-caller").await;
    // A reference that is not the runtime's shape is refused like any
    // command payload's, and nothing is written.
    let malformed = json!({"schema": "durable-workflow.v2.external-payload-reference.v1", "reference_id": "01JEXTERNALREFERENCE000000",
        "codec": "avro", "size_bytes": 10, "sha256": "0".repeat(64)});
    let command = call_command("invoice", "external-0", json!({"request_payload": {"codec": "avro", "external_payload": malformed}}));
    let (status, body) = complete(&app, "default", &task, json!([command])).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("external_payload_unsupported")), "{body}");
    assert!(service_events(&scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await).is_empty());
    // A well-formed reference the caller's namespace does not hold (Server
    // #1746): the call fails with a typed failure, and the caller resumes.
    let reference = json!({"schema": "durable-workflow.v2.runtime-external-payload-reference.v1",
        "reference_id": "ep_01JABCDEFGHJKMNPQRSTVWXYZ0", "codec": "avro", "size_bytes": 10, "sha256": "0".repeat(64)});
    let command = call_command("invoice", "external-1", json!({"request_payload": {"codec": "avro", "external_payload": reference}}));
    let (status, body) = complete(&app, "default", &task, json!([command])).await;
    assert_eq!((status, body["recorded"].clone()), (StatusCode::OK, json!(true)), "{body}");
    let resumed = claim(&app, "default", "caller-worker", "test").await;
    assert_eq!(resumed["run_id"], caller["run_id"], "a typed failure resumes the caller: {resumed}");
    let history = scoped_history(&app, "default", &caller["workflow_id"], &caller["run_id"]).await;
    let admitted = service_events(&history);
    assert_eq!(admitted.iter().map(|event| (event["event_type"].clone(), event["payload"]["exception_type"].clone(),
        event["payload"]["outcome"].clone())).collect::<Vec<_>>(),
        [(json!("ServiceCallFailed"), json!("external_request_payload_not_found"), json!("handler_failed"))], "{history}");
    assert!(admitted[0]["payload"]["message"].as_str().is_some_and(|message| !message.is_empty()), "{history}");
    assert_eq!(rows(&database, "SELECT id,namespace FROM workflow_runs WHERE namespace='billing'").await.len(), 0);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_client_start_call_carries_its_start_options_to_the_target() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    billing_catalog(&app, &[("invoice", start_invoice(json!({})))]).await;
    let (status, executed) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/execute"),
        json!({"arguments": [], "mode_override": "async", "labels": {"team": "billing"}, "memo": {"customer": "c-1"}})).await;
    assert_eq!((status, executed["status"].clone()), (StatusCode::OK, json!("started")), "{executed}");
    let target = executed["linked_workflow_instance_id"].clone();
    let (status, described) = namespaces::scoped(&app, BILLING, "GET", &format!("/api/workflows/{}", target.as_str().unwrap()),
        Value::Null).await;
    assert_eq!((status, described["memo"]["customer"].clone()), (StatusCode::OK, json!("c-1")), "{described}");
    let history = scoped_history(&app, BILLING, &target, &executed["linked_workflow_run_id"]).await;
    assert_eq!(events(&history, "StartAccepted")[0]["payload"]["visibility_labels"], json!({"team": "billing"}), "{history}");
    // A memo the start refuses fails the call as the start's exception.
    let (status, refused) = namespaces::scoped(&app, BILLING, "POST", &format!("{OPERATIONS}/invoice/execute"),
        json!({"arguments": [], "mode_override": "async", "memo": {"bad key!": "x"}})).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("workflow_start_exception")), "{refused}");
    runtime.close().await;
    database.remove().await;
}
