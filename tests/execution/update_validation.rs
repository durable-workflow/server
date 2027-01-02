use super::*;
use std::time::Duration;

// Server 2.11.1's synchronous update validation, as observed against the
// published image: a declared validator decides an update before it is
// accepted, through validation tasks a capable worker claims.

fn int_contract(name: &str) -> Value {
    json!({"name":name,"parameters":[{"name":"value","type":"int","required":true,"variadic":false,
        "default_available":false,"allows_null":false}]})
}

fn validating_registration(worker: &str, queue: &str, validators: Option<Value>, capable: bool) -> Value {
    let updates = ["approve_me", "plain", "reject_me"];
    let mut contract = json!({"signals":["finish"],"signal_contracts":[int_contract("finish")],"queries":[],
        "updates":updates,"update_contracts":updates.iter().map(|name| int_contract(name)).collect::<Vec<_>>()});
    if let Some(validators) = validators {
        contract["update_validators"] = validators;
    }
    let mut capabilities = vec!["workflow_updates"];
    if capable {
        capabilities.push("update_validation_tasks");
    }
    json!({"worker_id":worker,"task_queue":queue,
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":capabilities,"workflow_command_contracts":{"echo":contract}})
}

pub(super) async fn validating_worker(app: &Router, worker: &str, queue: &str, validators: Option<Value>, capable: bool) {
    let (status, body) = request(app, "POST", "/api/worker/register",
        validating_registration(worker, queue, validators, capable)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// A run on `queue` waiting for a signal, so updates find it idle.
pub(super) async fn waiting_run(app: &Router, workflow: &str, queue: &str, worker: &str) -> Value {
    let (status, started) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let (status, polled) = request(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = &polled["task"];
    assert_eq!(task["task_kind"], "workflow", "{polled}");
    assert_eq!(finish_task(app, task, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await.0, StatusCode::OK);
    started
}

pub(super) fn update_body(value: i64, request_id: Option<&str>) -> Value {
    let mut body = json!({"input":envelope(Payload::Array(vec![Payload::Long(value)]))});
    if let Some(request_id) = request_id {
        body["request_id"] = json!(request_id);
    }
    body
}

/// An update request that waits for its validator, answered later.
pub(super) fn send_update(app: &Router, workflow: &str, name: &str, body: Value) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let app = app.clone();
    let path = format!("/api/workflows/{workflow}/update/{name}");
    tokio::spawn(async move { request(&app, "POST", &path, body).await })
}

pub(super) async fn poll_validation(app: &Router, worker: &str, queue: &str) -> Value {
    let (status, body) = request(app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":5})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["poll_status"], "leased", "{body}");
    body["task"].clone()
}

pub(super) async fn complete(app: &Router, task: &str, verdict: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/worker/update-validation-tasks/{task}/{verdict}"), body).await
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

// Server #1922: validation history shows a consumed signal's late
// `workflow_sequence` once it holds the signal's application, as query and
// workflow task history do. Published PHP's `workflowReplayPayload` did too.
#[tokio::test]
async fn a_validator_reads_the_sequence_that_consumed_a_signal() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "late-validator", "lq", Some(json!(["approve_me"])), true).await;
    let started = waiting_run(&app, "late-validated", "lq", "late-validator").await;
    let (status, body) = request(&app, "POST", "/api/workflows/late-validated/signal/finish",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(7)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, polled) = request(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"late-validator","task_queue":"lq","timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let reopen = json!([{"type":"open_signal_wait","signal_name":"finish"}]);
    assert_eq!(finish_task(&app, &polled["task"], reopen).await.0, StatusCode::OK);
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let applied = events(&history, "SignalApplied")[0]["payload"]["sequence"].clone();
    assert!(applied.is_i64(), "{history}");

    let pending = send_update(&app, "late-validated", "approve_me", update_body(1, Some("late-1")));
    let task = poll_validation(&app, "late-validator", "lq").await;
    let received = events(&task["history_events"], "SignalReceived");
    assert_eq!(received.len(), 1, "{task}");
    assert_eq!(received[0]["payload"]["workflow_sequence"], applied, "{task}");
    // The run's own history shows the event as recorded.
    assert!(events(&history, "SignalReceived")[0]["payload"].get("workflow_sequence").is_none(), "{history}");
    let id = task["update_validation_task_id"].as_str().unwrap();
    let (status, body) = complete(&app, id, "approve", json!({"lease_owner":"late-validator","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pending.abort();
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn staged_validators_replay_their_claim_cut_and_release_for_a_compatible_worker() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
    let app = router(runtime.clone());
    let queue = "validated-patches";
    let workflow = "marked-validation";
    let register = async |worker, patch_ids| {
        let mut body = validating_registration(worker, queue, Some(json!(["approve_me"])), true);
        body["capability_manifest"] = json!({
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
            "staged_workflow_patches":{"supported":true,"minimum_protocol_version":"1.24"},
        });
        body["supported_patch_ids"] = patch_ids;
        let (status, registration) = request_protocol(&app, "POST", "/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "validator registration");
        registration
    };
    let writer = register("writer", json!(["rate"])).await;
    database.execute("INSERT INTO dw_staged_workflow_patches(namespace,task_queue,patches) VALUES('default','validated-patches','{\"rate\":{\"active\":true}}')").await;
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let poll_path = "/api/worker/workflow-tasks/poll";
    let (status, poll) = request_protocol(&app, "POST", poll_path,
        json!({"worker_id":"writer","task_queue":queue,"timeout_seconds":0}), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    let task = &poll["task"];
    let (status, closed) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(task, json!([
            {"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1},
            {"type":"open_signal_wait","signal_name":"finish"},
        ])), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    database.execute("DELETE FROM dw_staged_workflow_patches WHERE namespace='default' AND task_queue='validated-patches'").await;
    validating_worker(&app, "legacy-validator", queue, Some(json!(["approve_me"])), true).await;
    register("missing-rate", json!([])).await;
    let standby = register("standby", json!(["rate"])).await;

    let pending = send_update(&app, workflow, "approve_me", update_body(7, Some("staged-validator")));
    let mixed = json!({"worker_id":"writer","task_queue":queue,"timeout_seconds":5,
        "task_kinds":["update_validation"],"poll_request_id":"validator-claim"});
    let (status, poll) = request_protocol(&app, "POST", poll_path, mixed.clone(), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{poll}");
    let first = &poll["task"];
    assert_eq!(first["task_kind"], "update_validation", "{poll}");
    assert_eq!(first["update_validation_attempt"], 1);
    assert_eq!(first["workflow_task_turns"].as_array().unwrap().len(), 1);
    assert_eq!(first["workflow_task_turn_inputs"], json!([]));
    assert_eq!(events(&first["history_events"], "VersionMarkerRecorded").len(), 1);
    assert_eq!(first["workflow_task_turns"][0]["history_end_sequence"], first["last_history_sequence"]);

    let (status, signal) = request(&app, "POST", "/api/workflows/marked-validation/signal/finish",
        update_body(11, Some("arrived-during-validation"))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    let (status, retried) = request_protocol(&app, "POST", poll_path, mixed, "1.24").await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_eq!(retried["task"], *first);
    assert!(events(&first["history_events"], "SignalReceived").is_empty());
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(events(&history, "SignalReceived").len(), 1);
    let id = first["update_validation_task_id"].as_str().unwrap();
    let release = json!({"lease_owner":"writer","update_validation_attempt":1,
        "registration_token":writer["registration_token"],"failure":{
            "type":"worker_incompatibility","message":"Worker lacks support for this patch.",
            "reason":"unsupported_workflow_patch","change_id":"rate","recorded_version":1,
        }});
    let (status, released) = complete(&app, id, "reject", release.clone()).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["outcome"], "released");
    assert_eq!(untimed(complete(&app, id, "reject", release).await), untimed((status, released)));
    assert!(!pending.is_finished());
    assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, history);

    for worker in ["legacy-validator", "missing-rate", "writer"] {
        let (status, poll) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
            json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":0})).await;
        assert_eq!(status, StatusCode::OK, "{poll}");
        assert!(poll["task"].is_null(), "{poll}");
    }
    let next = poll_validation(&app, "standby", queue).await;
    assert_eq!(next["update_validation_task_id"], id);
    assert_eq!(next["update_validation_attempt"], 2);
    assert_eq!(events(&next["history_events"], "SignalReceived").len(), 1);
    assert!(next["last_history_sequence"].as_i64() > first["last_history_sequence"].as_i64());
    let (status, approved) = complete(&app, id, "approve", json!({"lease_owner":"standby",
        "update_validation_attempt":2,"registration_token":standby["registration_token"]})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["outcome"], "approved");
    let (status, admitted) = pending.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    assert_eq!(admitted["update_status"], "accepted");
    assert_eq!(admitted["update_id"], id);
    let final_history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let accepted = events(&final_history, "UpdateAccepted");
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["payload"]["update_id"], id);
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn validators_approve_and_reject_updates_before_acceptance() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "validator", "vq", Some(json!(["approve_me", "reject_me"])), true).await;
    let started = waiting_run(&app, "validated", "vq", "validator").await;
    let history = || run_history(&app, &started["workflow_id"], &started["run_id"]);
    let before = history().await;
    let started_event = events(&before, "WorkflowStarted")[0];
    assert_eq!(started_event["payload"]["declared_update_validators"], json!(["approve_me", "reject_me"]));

    // Refusals before validation record nothing.
    let (status, body) = request(&app, "POST", "/api/workflows/validated/update/approve_me", update_body(1, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "update_validation_request_id_required");
    assert_eq!(body["outcome"], "update_validation_failed");
    assert_eq!(body["retryable"], true);
    assert_eq!(body["wait_for"], "accepted");
    assert!(body.get("update_id").is_none() && body.get("approved").is_none(), "{body}");
    let mut wrong = json!({"input":envelope(Payload::Array(vec![Payload::String("x".into())])),"request_id":"bad"});
    let (status, body) = request(&app, "POST", "/api/workflows/validated/update/approve_me", wrong.take()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "invalid_update_arguments");
    assert_eq!(body["message"], "Workflow update [approve_me] argument validation failed.");
    assert_eq!(body["validation_errors"], json!({"value":["The value argument must be of type int."]}));
    assert_eq!(history().await, before);

    // A rejection through the multiplexed poll.
    let pending = send_update(&app, "validated", "reject_me", update_body(2, Some("r2")));
    let (status, polled) = request(&app, "POST", "/api/worker/workflow-tasks/poll", json!({"worker_id":"validator",
        "task_queue":"vq","timeout_seconds":5,"task_kinds":["workflow","update_validation"]})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    let task = polled["task"].clone();
    assert_eq!(task["task_kind"], "update_validation", "{polled}");
    assert_eq!(task["update_name"], "reject_me");
    assert_eq!(task["update_validation_attempt"], 1);
    assert_eq!(task["update_id"], task["update_validation_task_id"]);
    assert_eq!(task["lease_owner"], "validator");
    assert!(task["next_history_page_token"].is_null() && task.get("next_history_page_token").is_some());
    assert_eq!(task["update_arguments"], update_body(2, None)["input"]);
    assert!(task["history_events"].as_array().is_some_and(|events| !events.is_empty()), "{task}");
    assert!(task.get("history_export").is_none(), "the events are there once: {task}");
    let id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    let (status, body) = published_schemas::refusing("rejection without a failure",
        complete(&app, &id, "reject", json!({"lease_owner":"validator","update_validation_attempt":1}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"], json!({"failure":["The failure field is required."],"failure.message":["The failure.message field is required."]}));
    let (status, body) = complete(&app, &id, "reject", json!({"lease_owner":"validator","update_validation_attempt":1,
        "failure":{"message":"too small","type":"TooSmall","validation_errors":{"v":["too small"]}}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcome"], "rejected");
    assert_eq!(body["reason"], "update_validator_rejected");
    let (status, rejected) = pending.await.unwrap();
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    for (field, expected) in [
        ("approved", json!(false)),
        ("accepted", json!(false)),
        ("outcome", json!("rejected_invalid_arguments")),
        ("reason", json!("update_validator_rejected")),
        ("update_status", json!("rejected")),
        ("command_status", json!("rejected")),
        ("message", json!("too small")),
        ("failure_type", json!("TooSmall")),
        ("validation_errors", json!({"v":["too small"]})),
        ("update_validation_attempt", json!(1)),
        ("update_id", json!(id)),
        ("wait_timed_out", json!(false)),
    ] {
        assert_eq!(rejected[field], expected, "{field}: {rejected}");
    }
    // A later read and the run's description name the same type.
    let (status, read) = request(&app, "GET", &format!("/api/workflows/validated/updates/{id}"), Value::Null).await;
    assert_eq!((status, &read["failure_type"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("TooSmall")), "{read}");
    let (_, run) = request(&app, "GET", "/api/workflows/validated", Value::Null).await;
    let entry = run["updates"].as_array().unwrap().iter().find(|entry| entry["id"] == json!(id)).unwrap();
    assert_eq!(entry["failure_type"], "TooSmall", "{entry}");
    let (status, again) = complete(&app, &id, "reject", json!({"lease_owner":"validator","update_validation_attempt":1,
        "failure":{"message":"again"}})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["reason"], "duplicate_update_validation_completion");

    // An approval through the dedicated poll.
    let pending = send_update(&app, "validated", "approve_me", update_body(3, Some("r1")));
    let task = poll_validation(&app, "validator", "vq").await;
    let id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    assert_eq!(task.get("next_history_page_token"), Some(&Value::Null), "{task}");
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"someone","update_validation_attempt":1})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("update_validation_lease_owner_mismatch")));
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"validator","update_validation_attempt":2})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("stale_update_validation_completion")));
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"validator","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"update_validation_task_id":id,"update_id":id,"update_validation_attempt":1,"outcome":"approved",
        "status":200,"protocol_version":body["protocol_version"],"server_capabilities":body["server_capabilities"],"server_time":body["server_time"]}));
    let (status, approved) = pending.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{approved}");
    assert_eq!(approved["update_id"], json!(id));
    assert_eq!(approved["update_status"], "accepted");
    let (status, unknown) = complete(&app, "01ZZZZZZZZZZZZZZZZZZZZZZZZ", "approve",
        json!({"lease_owner":"validator","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}");
    assert!(unknown.get("update_validation_attempt").is_none(), "{unknown}");

    // Retries return the recorded receipts; an undeclared validator is not asked.
    let (status, retained) = request(&app, "POST", "/api/workflows/validated/update/approve_me", update_body(3, Some("r1"))).await;
    assert_eq!((status, retained["update_id"].clone()), (StatusCode::ACCEPTED, json!(id)));
    assert_eq!((retained["retained"].clone(), retained["intent_verified"].clone()), (json!(true), json!(true)), "{retained}");
    // Server #934: other arguments under the same request id conflict.
    let (status, conflict) = request(&app, "POST", "/api/workflows/validated/update/approve_me", update_body(99, Some("r1"))).await;
    assert_eq!((status, conflict["reason"].clone()), (StatusCode::CONFLICT, json!("request_id_conflict")), "{conflict}");
    let (status, retained) = request(&app, "POST", "/api/workflows/validated/update/reject_me", update_body(2, Some("r2"))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{retained}");
    assert_eq!(retained["reason"], "update_validator_rejected");
    assert_eq!((retained["retained"].clone(), retained["intent_verified"].clone()), (json!(true), json!(true)), "{retained}");
    assert_eq!(retained["validation_errors"], json!({"v":["too small"]}));
    let (status, plain) = request(&app, "POST", "/api/workflows/validated/update/plain", update_body(4, Some("p1"))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{plain}");

    let after = history().await;
    let rejected_events = events(&after, "UpdateRejected");
    assert_eq!(rejected_events.len(), 1, "{after}");
    assert_eq!(rejected_events[0]["payload"]["update_id"], rejected["update_id"]);
    assert_eq!(rejected_events[0]["payload"]["validation_errors"], json!({"v":["too small"]}));
    let accepted = events(&after, "UpdateAccepted");
    assert_eq!(accepted.len(), 2, "{after}");
    assert_eq!(accepted[0]["payload"]["update_id"], json!(id));
    assert_eq!(accepted[0]["payload"]["request_id"], "r1");
}

#[tokio::test]
async fn replay_only_keeps_legacy_completion_for_untracked_validation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_replay();
    let app = router(runtime);
    validating_worker(&app, "validator", "vq", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "legacy-validation", "vq", "validator").await;

    let pending = send_update(&app, "legacy-validation", "approve_me", update_body(3, Some("original")));
    let task = poll_validation(&app, "validator", "vq").await;
    assert!(task.get("workflow_task_turns").is_none(), "{task}");
    let id = task["update_validation_task_id"].as_str().unwrap();
    let (status, approved) = complete(&app, id, "approve", json!({
        "lease_owner":"validator","update_validation_attempt":task["update_validation_attempt"],
    })).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["outcome"], "approved");
    let (status, accepted) = pending.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["update_id"], id);

    let path = "/api/workflows/legacy-validation/update/approve_me";
    let (status, retained) = request(&app, "POST", path, update_body(3, Some("original"))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retained}");
    assert_eq!(retained["update_id"], id);
    assert_eq!(retained["retained"], true);
    let (status, conflict) = request(&app, "POST", path, update_body(99, Some("original"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["reason"], "request_id_conflict");
    assert_eq!(conflict["retained"], true);
}

/// A validator runs because the worker declares it. Whether the worker also
/// describes the parameters of its queries and updates doesn't matter.
#[tokio::test]
async fn a_declared_validator_runs_when_a_handler_has_no_contract() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (worker, field, value) in [("bare-query", "queries", json!(["state"])), ("bare-update", "update_contracts", json!([]))] {
        let mut registration = validating_registration(worker, worker, Some(json!(["approve_me"])), true);
        registration["workflow_command_contracts"]["echo"][field] = value;
        let (status, body) = request(&app, "POST", "/api/worker/register", registration).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        waiting_run(&app, worker, worker, worker).await;
        let caller = send_update(&app, worker, "approve_me", update_body(3, Some("v1")));
        let task = poll_validation(&app, worker, worker).await;
        assert_eq!(task["update_name"], "approve_me", "{worker}: {task}");
        let (status, body) = complete(&app, task["update_validation_task_id"].as_str().unwrap(), "approve",
            json!({"lease_owner":worker,"update_validation_attempt":1})).await;
        assert_eq!(status, StatusCode::OK, "{worker}: {body}");
        let (status, body) = caller.await.unwrap();
        assert_eq!((status, &body["update_id"]), (StatusCode::ACCEPTED, &task["update_validation_task_id"]), "{worker}: {body}");
    }
    // A worker that doesn't say which updates have a validator gets no
    // update, however little else it says.
    let mut registration = validating_registration("silent", "silent", None, true);
    registration["workflow_command_contracts"]["echo"]["queries"] = json!(["state"]);
    let (status, body) = request(&app, "POST", "/api/worker/register", registration).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    waiting_run(&app, "silent", "silent", "silent").await;
    let (status, body) = request(&app, "POST", "/api/workflows/silent/update/plain", update_body(1, None)).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("update_validator_contract_missing")), "{body}");
    drop(app);
    database.remove().await;
}

#[tokio::test]
async fn validation_routes_time_out_and_fence_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    // A worker contract without validators makes every remote update refuse.
    validating_worker(&app, "silent", "q-missing", None, true).await;
    waiting_run(&app, "missing", "q-missing", "silent").await;
    let (status, body) = request(&app, "POST", "/api/workflows/missing/update/plain", update_body(1, None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "update_validator_contract_missing");
    assert_eq!(body["retryable"], false);

    // No capable worker, or none matching the run.
    validating_worker(&app, "incapable", "q-cap", Some(json!(["approve_me"])), false).await;
    waiting_run(&app, "incapable-run", "q-cap", "incapable").await;
    let (status, body) = request(&app, "POST", "/api/workflows/incapable-run/update/approve_me", update_body(1, Some("c1"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!((body["reason"].clone(), body["retryable"].clone()), (json!("update_validation_capability_unsupported"), json!(false)));
    assert_eq!(body["approved"], false);
    assert!(body["update_id"].is_string(), "{body}");
    let (status, body) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":"incapable","task_queue":"q-cap","timeout_seconds":0})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("update_validation_capability_not_advertised")));
    let (status, body) = request(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"incapable","task_queue":"q-cap","timeout_seconds":0,"task_kinds":["update_validation"]})).await;
    assert_eq!((status, body["poll_status"].clone()), (StatusCode::CONFLICT, json!("unsupported")));
    validating_worker(&app, "changed", "q-changed", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "changed-run", "q-changed", "changed").await;
    validating_worker(&app, "changed", "q-changed", Some(json!([])), true).await;
    let (status, body) = request(&app, "POST", "/api/workflows/changed-run/update/approve_me", update_body(1, Some("i1"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!((body["reason"].clone(), body["retryable"].clone()), (json!("update_validator_worker_incompatible"), json!(true)));
    let (status, body) = request_refused(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"changed","task_queue":"q-changed","timeout_seconds":0,"task_kinds":["workflow","activity"]}),
        "unknown task kind").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["errors"], json!({"task_kinds.1":["The selected task_kinds.1 is invalid."]}));

    // Nobody claims: the request waits out the timeout, and a retry validates again.
    validating_worker(&app, "idle", "q-idle", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "idle-run", "q-idle", "idle").await;
    let unclaimed = send_update(&app, "idle-run", "approve_me", update_body(5, Some("r3")));

    // A claimed task whose worker leaves.
    validating_worker(&app, "leaver", "q-lost", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "lost-run", "q-lost", "leaver").await;
    let lost = send_update(&app, "lost-run", "approve_me", update_body(6, Some("l1")));
    let task = poll_validation(&app, "leaver", "q-lost").await;
    let lost_id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    assert_eq!(request(&app, "DELETE", "/api/workers/leaver", Value::Null).await.0, StatusCode::OK);
    let (status, body) = complete(&app, &lost_id, "approve", json!({"lease_owner":"leaver","update_validation_attempt":1})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("update_validator_worker_lost")));

    let (status, body) = unclaimed.await.unwrap();
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["reason"], "update_validation_task_not_claimed");
    assert_eq!((body["update_validation_attempt"].clone(), body["retryable"].clone()), (json!(0), json!(true)));
    let (status, empty) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":"idle","task_queue":"q-idle","timeout_seconds":0})).await;
    assert_eq!((status, empty["poll_status"].clone()), (StatusCode::OK, json!("empty")), "no caller waits: {empty}");
    let (status, conflict) = request(&app, "POST", "/api/workflows/idle-run/update/approve_me", update_body(6, Some("r3"))).await;
    assert_eq!((status, conflict["reason"].clone()), (StatusCode::CONFLICT, json!("update_validation_idempotency_conflict")));
    let again = send_update(&app, "idle-run", "approve_me", update_body(5, Some("r3")));
    let task = poll_validation(&app, "idle", "q-idle").await;
    assert_eq!(task["update_validation_task_id"], body["update_id"], "{task}");
    let id = task["update_validation_task_id"].as_str().unwrap();
    assert_eq!(complete(&app, id, "approve", json!({"lease_owner":"idle","update_validation_attempt":1})).await.0, StatusCode::OK);
    let (status, again) = again.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    let (status, body) = lost.await.unwrap();
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["reason"], "update_validator_worker_lost");

    // With no worker left on the queue.
    let (status, body) = request(&app, "POST", "/api/workflows/lost-run/update/approve_me", update_body(7, Some("u1"))).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("update_validator_worker_unavailable")));
}

// Server #2345: a caller's timeout ends its wait, not the validation. The
// worker still answers under its lease, and a retry with the same request ID
// gets that verdict, before or after it is there. The update runs once.
#[tokio::test]
async fn a_retry_after_a_timeout_gets_the_verdict_of_the_worker_that_was_late() {
    if !server_windows("update_validation::a_retry_after_a_timeout_gets_the_verdict_of_the_worker_that_was_late") {
        return;
    }
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "tardy", "q-tardy", Some(json!(["approve_me"])), true).await;
    // The verdict of each run, and whether it comes before the retry.
    let cases = [("tardy-approved", "approve", true), ("tardy-joined", "approve", false), ("tardy-rejected", "reject", true)];
    let mut callers = vec![];
    for (run, ..) in cases {
        waiting_run(&app, run, "q-tardy", "tardy").await;
        callers.push(send_update(&app, run, "approve_me", update_body(5, Some("t1"))));
    }
    let mut tasks = std::collections::HashMap::new();
    for _ in cases {
        let task = poll_validation(&app, "tardy", "q-tardy").await;
        tasks.insert(task["workflow_id"].as_str().unwrap().to_owned(), task["update_validation_task_id"].as_str().unwrap().to_owned());
    }
    // Busy with a long replay, it sends no heartbeat either.
    let heard = (chrono::Utc::now() - chrono::Duration::seconds(45)).format("%Y-%m-%d %H:%M:%S");
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_worker_registrations SET last_heartbeat_at='{heard}' WHERE worker_id='tardy'"))).await;
    for ((run, verdict, before), caller) in cases.into_iter().zip(callers) {
        let (status, body) = caller.await.unwrap();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{run}: {body}");
        assert_eq!((body["reason"].clone(), body["retryable"].clone()), (json!("update_validation_execution_timeout"), json!(true)));
        let id = &tasks[run];
        let mut answer = json!({"lease_owner":"tardy","update_validation_attempt":1});
        if verdict == "reject" {
            answer["failure"] = json!({"message":"too small"});
        }
        let retry = || send_update(&app, run, "approve_me", update_body(5, Some("t1")));
        let joined = (!before).then(retry);
        if joined.is_some() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let (status, body) = complete(&app, id, verdict, answer).await;
        assert_eq!(status, StatusCode::OK, "{run}: {body}");
        let (status, body) = joined.unwrap_or_else(retry).await.unwrap();
        if verdict == "reject" {
            assert_eq!((status, body["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("update_validator_rejected")), "{run}: {body}");
            continue;
        }
        assert_eq!(status, StatusCode::ACCEPTED, "{run}: {body}");
        let (status, again) = retry().await.unwrap();
        assert_eq!((status, &again["update_id"]), (StatusCode::ACCEPTED, &body["update_id"]), "{run}: {again}");
    }
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_updates WHERE status='accepted'").await, 2, "one update for each approval");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE attempt_count=1").await, 3);
}

/// A worker that replays a long run can't send a heartbeat meanwhile. Its
/// verdict counts as one.
#[tokio::test]
async fn the_verdict_of_a_silent_worker_counts() {
    if !server_windows("update_validation::the_verdict_of_a_silent_worker_counts") {
        return;
    }
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "busy", "q-busy", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "busy-run", "q-busy", "busy").await;
    let silent = |status: &str| {
        let heard = (chrono::Utc::now() - chrono::Duration::seconds(45)).format("%Y-%m-%d %H:%M:%S");
        sqlx::AssertSqlSafe(format!("UPDATE workflow_worker_registrations SET status='{status}', last_heartbeat_at='{heard}' WHERE worker_id='busy'"))
    };
    let caller = send_update(&app, "busy-run", "approve_me", update_body(1, Some("b1")));
    let task = poll_validation(&app, "busy", "q-busy").await;
    let id = task["update_validation_task_id"].as_str().unwrap();
    let verdict = json!({"lease_owner":"busy","update_validation_attempt":1});

    // A registration that was replaced is over, silent or not.
    database.execute(silent("superseded")).await;
    let (status, body) = complete(&app, id, "approve", verdict.clone()).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("update_validator_worker_lost")), "{body}");

    database.execute(silent("active")).await;
    let (status, body) = complete(&app, id, "approve", verdict).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = caller.await.unwrap();
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let worker = request(&app, "GET", "/api/workers/busy", Value::Null).await.1;
    assert_eq!(worker["status"], "active", "{worker}");
}

/// Wait until `count` validation tasks are open, so a close finds them.
async fn open_validations(database: &TestDatabase, count: i64) {
    for _ in 0..400 {
        if task_retry::rows(database, "SELECT COUNT(*) FROM workflow_update_validation_tasks WHERE status IN ('pending','leased')").await == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("expected {count} open validation tasks");
}

/// The answer an update sent to a closed run gets (`run_not_active`, 409).
fn assert_closed_run_rejection(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["outcome"], "rejected_not_active", "{body}");
    assert_eq!(body["reason"], "run_not_active", "{body}");
    assert_eq!(body["update_status"], "rejected", "{body}");
}

// Server #1817: a terminate or cancel settles the run's open validation
// tasks in the transaction that closes it. The caller gets the answer an
// update sent to a closed run gets, no worker is offered a validation of
// the closed run, and a worker still holding a lease finds the task
// already settled.
#[tokio::test]
async fn closing_a_run_settles_its_open_validations() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "closer", "q-close", Some(json!(["approve_me"])), true).await;

    // Terminated before any worker claims the validation.
    let started = waiting_run(&app, "terminated-unclaimed", "q-close", "closer").await;
    let pending = send_update(&app, "terminated-unclaimed", "approve_me", update_body(1, Some("t1")));
    open_validations(&database, 1).await;
    let (status, body) = request(&app, "POST", "/api/workflows/terminated-unclaimed/terminate", json!({"reason":"stop"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, closed) = tokio::time::timeout(Duration::from_secs(5), pending).await.expect("the caller wakes").unwrap();
    assert_closed_run_rejection(status, &closed);
    open_validations(&database, 0).await;
    let (status, polled) = request(&app, "POST", "/api/worker/update-validation-tasks/poll",
        json!({"worker_id":"closer","task_queue":"q-close","timeout_seconds":0})).await;
    assert_eq!(status, StatusCode::OK, "{polled}");
    assert!(polled["task"].is_null(), "{polled}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let kinds: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap()).collect();
    assert_eq!(kinds[kinds.len() - 2..], ["WorkflowTerminated", "UpdateRejected"], "{kinds:?}");
    // A retry is answered from the recorded rejection.
    let (status, retried) = request(&app, "POST", "/api/workflows/terminated-unclaimed/update/approve_me", update_body(1, Some("t1"))).await;
    assert_closed_run_rejection(status, &retried);
    assert_eq!(retried["update_id"], closed["update_id"], "{retried}");

    // Cancelled while a worker holds the validation lease.
    let started = waiting_run(&app, "cancelled-leased", "q-close", "closer").await;
    let pending = send_update(&app, "cancelled-leased", "approve_me", update_body(2, Some("c1")));
    let task = poll_validation(&app, "closer", "q-close").await;
    let id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    cancel_without_cleanup(&app, &database, "/api/workflows/cancelled-leased", "stop").await;
    let (status, closed) = tokio::time::timeout(Duration::from_secs(5), pending).await.expect("the caller wakes").unwrap();
    assert_closed_run_rejection(status, &closed);
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"closer","update_validation_attempt":1})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("duplicate_update_validation_completion")), "{body}");
    let (_, described) = request(&app, "GET", "/api/workflows/cancelled-leased", Value::Null).await;
    assert_eq!(described["status"], "cancelled", "{described}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(events(&history, "UpdateAccepted").is_empty(), "{history}");
    assert_eq!(events(&history, "UpdateRejected").len(), 1, "{history}");
}

#[tokio::test]
async fn expired_validation_leases_are_claimed_again() {
    if !server_windows("update_validation::expired_validation_leases_are_claimed_again") {
        return;
    }
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "slow", "q-slow", Some(json!(["approve_me", "reject_me"])), true).await;
    waiting_run(&app, "slow-run", "q-slow", "slow").await;
    let pending = send_update(&app, "slow-run", "approve_me", update_body(8, Some("r4")));
    let first = poll_validation(&app, "slow", "q-slow").await;
    let id = first["update_validation_task_id"].as_str().unwrap().to_owned();
    // The lease is that of a workflow task.
    let expires = chrono::DateTime::parse_from_rfc3339(first["lease_expires_at"].as_str().unwrap()).unwrap();
    assert!((50..=60).contains(&(expires.to_utc() - chrono::Utc::now()).num_seconds()), "{expires}");
    database.execute("UPDATE workflow_update_validation_tasks SET lease_expires_at='2026-01-01 00:00:00'").await;
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"slow","update_validation_attempt":1})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("update_validation_lease_expired")));
    let second = poll_validation(&app, "slow", "q-slow").await;
    assert_eq!((second["update_validation_task_id"].clone(), second["update_validation_attempt"].clone()), (json!(id), json!(2)));
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"slow","update_validation_attempt":1})).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::CONFLICT, json!("stale_update_validation_completion")));
    assert_eq!(complete(&app, &id, "approve", json!({"lease_owner":"slow","update_validation_attempt":2})).await.0, StatusCode::OK);
    let (status, body) = pending.await.unwrap();
    assert_eq!((status, body["update_id"].clone()), (StatusCode::ACCEPTED, json!(id)));

    // A failure other than a validator rejection records no update.
    let pending = send_update(&app, "slow-run", "reject_me", update_body(9, Some("r5")));
    let task = poll_validation(&app, "slow", "q-slow").await;
    let id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    let (status, body) = complete(&app, &id, "reject", json!({"lease_owner":"slow","update_validation_attempt":1,
        "failure":{"message":"validator crashed","reason":"validator_error","type":"RuntimeError","stack_trace":"trace"}})).await;
    assert_eq!((status, body["outcome"].clone()), (StatusCode::OK, json!("failed")));
    let (status, failed) = pending.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{failed}");
    assert_eq!((failed["reason"].clone(), failed["failure_type"].clone()), (json!("validator_error"), json!("RuntimeError")));
    assert!(failed.get("update_status").is_none(), "{failed}");

    // The multiplexed poll alternates kinds after each lease.
    assert_eq!(request(&app, "POST", "/api/workflows/slow-run/update/plain", update_body(10, Some("p2"))).await.0, StatusCode::ACCEPTED);
    let pending = send_update(&app, "slow-run", "approve_me", update_body(11, Some("r6")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut kinds = vec![];
    for _ in 0..2 {
        let (status, body) = request(&app, "POST", "/api/worker/workflow-tasks/poll", json!({"worker_id":"slow",
            "task_queue":"q-slow","timeout_seconds":1,"task_kinds":["update_validation","workflow"]})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let task = &body["task"];
        kinds.push(task["task_kind"].clone());
        if task["task_kind"] == "update_validation" {
            let id = task["update_validation_task_id"].as_str().unwrap();
            assert_eq!(complete(&app, id, "approve", json!({"lease_owner":"slow","update_validation_attempt":1})).await.0, StatusCode::OK);
        }
    }
    assert_eq!(kinds, vec![json!("update_validation"), json!("workflow")]);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_declaring_validator_proves_its_verdict_with_its_registration_token() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "keyed-validator", "q-keyed", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "keyed-run", "q-keyed", "keyed-validator").await;
    // The same worker now declares that it proves its leases.
    let mut registration = validating_registration("keyed-validator", "q-keyed", Some(json!(["approve_me"])), true);
    registration["capabilities"].as_array_mut().unwrap().push(json!("lease_registration_token"));
    let (status, registered) = request(&app, "POST", "/api/worker/register", registration).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let token = registered["registration_token"].as_str().unwrap().to_owned();
    let pending = send_update(&app, "keyed-run", "approve_me", update_body(8, Some("kv1")));
    let task = poll_validation(&app, "keyed-validator", "q-keyed").await;
    let id = task["update_validation_task_id"].as_str().unwrap().to_owned();
    let lease = json!({"lease_owner":"keyed-validator","update_validation_attempt":1});
    for (verdict, presented) in [("approve", None), ("reject", None), ("approve", Some("0123456789abcdef0123456789abcdef"))] {
        let mut body = lease.clone();
        if verdict == "reject" {
            body["failure"] = json!({"message":"forged rejection","reason":"validator_error","type":"RuntimeError"});
        }
        body["registration_token"] = json!(presented);
        let (status, answer) = complete(&app, &id, verdict, body).await;
        assert_eq!((status, answer["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{verdict}: {answer}");
    }
    let mut body = lease;
    body["registration_token"] = json!(token);
    assert_eq!(complete(&app, &id, "approve", body).await.0, StatusCode::OK);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn re_registration_releases_the_replaced_workers_validation_leases() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "replaced", "q-replaced", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "replaced-run", "q-replaced", "replaced").await;
    let pending = send_update(&app, "replaced-run", "approve_me", update_body(8, Some("rr1")));
    let first = poll_validation(&app, "replaced", "q-replaced").await;
    let id = first["update_validation_task_id"].as_str().unwrap().to_owned();
    // A new registration of the same worker ID gets a new token; the lease the
    // replaced process held must not be settled under it.
    validating_worker(&app, "replaced", "q-replaced", Some(json!(["approve_me"])), true).await;
    let (status, body) = complete(&app, &id, "approve", json!({"lease_owner":"replaced","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let second = poll_validation(&app, "replaced", "q-replaced").await;
    assert_eq!((second["update_validation_task_id"].clone(), second["update_validation_attempt"].clone()), (json!(id), json!(2)));
    assert_eq!(complete(&app, &id, "approve", json!({"lease_owner":"replaced","update_validation_attempt":2})).await.0, StatusCode::OK);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
}

// Poll request IDs with validation tasks (`WorkflowTaskPollRequestStore` and
// `WorkflowTaskKindSelector`), as recorded against published 2.11.1.

async fn poll_kinds(app: &Router, worker: &str, queue: &str, request_id: Option<&str>, kinds: Option<Value>) -> (StatusCode, Value) {
    let mut body = json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":1});
    if let Some(id) = request_id {
        body["poll_request_id"] = json!(id);
    }
    if let Some(kinds) = kinds {
        body["task_kinds"] = kinds;
    }
    request(app, "POST", "/api/worker/workflow-tasks/poll", body).await
}

/// A delivery's kind, task and attempt.
fn delivery(body: &Value) -> (Value, Value, Value) {
    let task = &body["task"];
    let validation = task["task_kind"] == "update_validation";
    let (id, attempt) = if validation { ("update_validation_task_id", "update_validation_attempt") } else { ("task_id", "workflow_task_attempt") };
    (task["task_kind"].clone(), task[id].clone(), task[attempt].clone())
}

/// A 409 for an ID bound to another kind set, field by field.
fn assert_kinds_conflict(status: StatusCode, body: &Value, id: &str, requested: Value, bound: Value) {
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let expected = json!({"task":null,"poll_status":"conflict","reason":"poll_request_task_kinds_conflict",
        "error":"Poll request ID is already bound to a different task-kind set.","poll_request_id":id,
        "requested_task_kinds":requested,"bound_task_kinds":bound});
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&body[key], value, "{key}: {body}");
    }
}

async fn start_on(app: &Router, workflow: &str, queue: &str) {
    let (status, started) = request(app, "POST", "/api/workflows", json!({"workflow_id":workflow,"workflow_type":"echo",
        "task_queue":queue,"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
}

#[tokio::test]
async fn poll_request_ids_bind_their_normalized_kind_set() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "pr", "q-pr", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "pr-run", "q-pr", "pr").await;
    let pending = send_update(&app, "pr-run", "approve_me", update_body(21, Some("pr1")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let both = || Some(json!(["workflow", "update_validation"]));

    // A fresh cursor tries validation first.
    let (status, first) = poll_kinds(&app, "pr", "q-pr", Some("pr-x"), both()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let leased = delivery(&first);
    assert_eq!((leased.0.clone(), leased.2.clone()), (json!("update_validation"), json!(1)), "{first}");
    let task_id = leased.1.as_str().unwrap().to_owned();
    // Either order, padded or not, is the same ID and set: the same delivery.
    for (id, kinds) in [("pr-x", json!(["update_validation", "workflow"])), (" pr-x ", json!(["workflow", "update_validation"]))] {
        let (status, replay) = poll_kinds(&app, "pr", "q-pr", Some(id), Some(kinds)).await;
        assert_eq!((status, delivery(&replay)), (StatusCode::OK, leased.clone()), "{id}: {replay}");
    }
    // Another set is refused, and the lease stays held.
    for kinds in [json!(["workflow"]), json!(["update_validation"])] {
        let (status, refused) = poll_kinds(&app, "pr", "q-pr", Some("pr-x"), Some(kinds.clone())).await;
        assert_kinds_conflict(status, &refused, "pr-x", kinds, json!(["update_validation", "workflow"]));
    }
    // Once the lease expires the ID gets nothing. The next ID gets the same
    // task, attempt 2, and then replays it.
    database.execute("UPDATE workflow_update_validation_tasks SET lease_expires_at='2026-01-01 00:00:00'").await;
    let (status, used) = poll_kinds(&app, "pr", "q-pr", Some("pr-x"), both()).await;
    assert_eq!((status, used["poll_status"].clone(), used["task"].clone()), (StatusCode::OK, json!("empty"), Value::Null), "{used}");
    for _ in 0..2 {
        let (status, again) = poll_kinds(&app, "pr", "q-pr", Some("pr-y"), both()).await;
        assert_eq!((status, delivery(&again)), (StatusCode::OK, (json!("update_validation"), json!(task_id), json!(2))), "{again}");
    }
    let approved = complete(&app, &task_id, "approve", json!({"lease_owner":"pr","update_validation_attempt":2})).await;
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);

    // A default ID binds to the workflow kind alone.
    let (status, default) = poll_kinds(&app, "pr", "q-pr", Some("pr-z"), None).await;
    assert_eq!(status, StatusCode::OK, "{default}");
    let workflow = delivery(&default);
    assert_eq!((workflow.0.clone(), workflow.2.clone()), (json!("workflow"), json!(1)), "{default}");
    let (status, refused) = poll_kinds(&app, "pr", "q-pr", Some("pr-z"), Some(json!(["update_validation", "workflow"]))).await;
    assert_kinds_conflict(status, &refused, "pr-z", json!(["update_validation", "workflow"]), json!(["workflow"]));
    for kinds in [None, Some(json!(["workflow"]))] {
        let (status, replay) = poll_kinds(&app, "pr", "q-pr", Some("pr-z"), kinds).await;
        assert_eq!((status, delivery(&replay)), (StatusCode::OK, workflow.clone()), "{replay}");
    }
}

#[tokio::test]
async fn a_request_id_gets_nothing_after_its_validation_completed() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "fresh", "q-fresh", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "fresh-run", "q-fresh", "fresh").await;
    let pending = send_update(&app, "fresh-run", "approve_me", update_body(5, Some("f1")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let both = || Some(json!(["update_validation", "workflow"]));
    let (_, first) = poll_kinds(&app, "fresh", "q-fresh", Some("fresh-id"), both()).await;
    let (kind, task, attempt) = delivery(&first);
    assert_eq!((kind, attempt), (json!("update_validation"), json!(1)), "{first}");
    let approved = complete(&app, task.as_str().unwrap(), "approve", json!({"lease_owner":"fresh","update_validation_attempt":1})).await;
    assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
    // The approval is no longer deliverable. The next ID leases the update's
    // workflow task (the cursor turned to workflow), then replays it.
    let (status, used) = poll_kinds(&app, "fresh", "q-fresh", Some("fresh-id"), both()).await;
    assert_eq!((status, used["poll_status"].clone(), used["task"].clone()), (StatusCode::OK, json!("empty"), Value::Null), "{used}");
    let (status, next) = poll_kinds(&app, "fresh", "q-fresh", Some("next-id"), both()).await;
    assert_eq!(status, StatusCode::OK, "{next}");
    let workflow = delivery(&next);
    assert_eq!((workflow.0.clone(), workflow.2.clone()), (json!("workflow"), json!(1)), "{next}");
    let (_, replay) = poll_kinds(&app, "fresh", "q-fresh", Some("next-id"), both()).await;
    assert_eq!(delivery(&replay), workflow, "{replay}");
    // With nothing else ready, an ID answers empty each time.
    for _ in 0..2 {
        let (status, empty) = poll_kinds(&app, "fresh", "q-fresh", Some("empty-id"), both()).await;
        assert_eq!((status, empty["poll_status"].clone(), empty["task"].clone()), (StatusCode::OK, json!("empty"), Value::Null), "{empty}");
    }
}

// Concurrent polls with one ID share one delivery; the queue's cursor turns
// once per lease, so a new ID leases the other kind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicates_share_one_delivery_and_one_cursor_turn() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    validating_worker(&app, "dup", "q-dup", Some(json!(["approve_me"])), true).await;
    waiting_run(&app, "dup-run", "q-dup", "dup").await;
    let pending = send_update(&app, "dup-run", "approve_me", update_body(3, Some("d1")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    start_on(&app, "dup-other", "q-dup").await;
    let polls: Vec<_> = [json!(["workflow", "update_validation"]), json!(["update_validation", "workflow"]), json!(["workflow", "update_validation"])]
        .into_iter()
        .map(|kinds| {
            let app = app.clone();
            tokio::spawn(async move { poll_kinds(&app, "dup", "q-dup", Some("same"), Some(kinds)).await })
        })
        .collect();
    let mut deliveries = vec![];
    for poll in polls {
        let (status, body) = poll.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        deliveries.push(delivery(&body));
    }
    assert!(deliveries.iter().all(|one| *one == deliveries[0]), "{deliveries:?}");
    assert_eq!(deliveries[0].0, json!("update_validation"), "a fresh cursor tries validation first");
    let (_, other) = poll_kinds(&app, "dup", "q-dup", Some("other"), Some(json!(["workflow", "update_validation"]))).await;
    assert_eq!(delivery(&other).0, json!("workflow"), "{other}");
    let (_, empty) = poll_kinds(&app, "dup", "q-dup", Some("last"), Some(json!(["workflow", "update_validation"]))).await;
    assert_eq!(empty["poll_status"], "empty", "{empty}");
    let id = deliveries[0].1.as_str().unwrap();
    assert_eq!(complete(&app, id, "approve", json!({"lease_owner":"dup","update_validation_attempt":1})).await.0, StatusCode::OK);
    assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
}

// Concurrent probes take turns on the cursor: with two tasks of each kind
// ready, two simultaneous polls lease one of each kind, never two of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_probes_alternate_kinds_without_losing_a_turn() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for round in 0..4 {
        let (worker, queue) = (format!("alt-{round}"), format!("q-alt-{round}"));
        validating_worker(&app, &worker, &queue, Some(json!(["approve_me"])), true).await;
        let mut pending = vec![];
        for run in 0..2 {
            let workflow = format!("alt-{round}-run-{run}");
            waiting_run(&app, &workflow, &queue, &worker).await;
            pending.push(send_update(&app, &workflow, "approve_me", update_body(run, Some("v"))));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        for run in 0..2 {
            start_on(&app, &format!("alt-{round}-ready-{run}"), &queue).await;
        }
        let polls: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|id| {
                let (app, worker, queue) = (app.clone(), worker.clone(), queue.clone());
                tokio::spawn(async move { poll_kinds(&app, &worker, &queue, Some(id), Some(json!(["update_validation", "workflow"]))).await })
            })
            .collect();
        let mut kinds = vec![];
        for poll in polls {
            let (status, body) = poll.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
            kinds.push(body["task"]["task_kind"].as_str().unwrap().to_owned());
        }
        kinds.sort();
        assert_eq!(kinds, ["update_validation", "workflow"], "round {round}");
        // The cursor turned twice: validation comes first again.
        let (_, next) = poll_kinds(&app, &worker, &queue, None, Some(json!(["workflow", "update_validation"]))).await;
        assert_eq!(next["task"]["task_kind"], "update_validation", "round {round}: {next}");
        for update in pending {
            update.abort();
        }
    }
}

// A duplicate can lease either kind after a multiplexed poll's last probe and
// before that poll records `empty`. The held poll then returns the
// duplicate's lease, and a retry whose original response was lost recovers
// it. Debug builds stop the held poll between the two steps.
#[cfg(debug_assertions)]
mod terminal_races {
    use super::*;
    use durable_workflow_server::runtime::poll_pauses::{PollPoint, pause_workflow_poll};

    async fn multiplexed(app: &Router, worker: &str, queue: &str, request_id: &str, timeout: u64) -> (StatusCode, Value) {
        request(app, "POST", "/api/worker/workflow-tasks/poll", json!({"worker_id":worker,"task_queue":queue,
            "timeout_seconds":timeout,"poll_request_id":request_id,"task_kinds":["workflow","update_validation"]})).await
    }

    /// As for the other kinds of work: a poll whose connection broke unnoticed
    /// takes no validation once its repeat had one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_waiting_poll_takes_no_validation_once_its_repeat_had_one() {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        for (route, kinds) in [("workflow-tasks", json!(["update_validation"])), ("update-validation-tasks", Value::Null)] {
            let (worker, queue, id) = (format!("forgotten-{route}"), format!("q-{route}"), format!("forgotten-{route}"));
            let (worker, queue) = (worker.as_str(), queue.as_str());
            validating_worker(&app, worker, queue, Some(json!(["approve_me"])), true).await;
            for run in [1, 2] {
                waiting_run(&app, &format!("{id}-{run}"), queue, worker).await;
            }
            let poll = |id: &str, timeout: u64| {
                let mut body = json!({"worker_id":worker,"task_queue":queue,"timeout_seconds":timeout,"poll_request_id":id});
                if kinds.is_array() {
                    body["task_kinds"] = kinds.clone();
                }
                let app = app.clone();
                async move { request(&app, "POST", &format!("/api/worker/{route}/poll"), body).await }
            };
            let mut terminal = pause_workflow_poll(&id, PollPoint::Terminal);
            let forgotten = tokio::spawn(poll(&id, 1));
            (&mut terminal.reached).await.unwrap();

            let first = send_update(&app, &format!("{id}-1"), "approve_me", update_body(1, Some("f1")));
            let (status, repeated) = poll(&id, 10).await;
            assert_eq!((status, delivery(&repeated).0), (StatusCode::OK, json!("update_validation")), "{repeated}");
            let (_, again) = poll(&id, 0).await;
            assert_eq!(delivery(&again), delivery(&repeated), "its answer got lost: {again}");
            let approved = complete(&app, delivery(&repeated).1.as_str().unwrap(), "approve", json!({"lease_owner":worker,"update_validation_attempt":1})).await;
            assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
            assert_eq!(first.await.unwrap().0, StatusCode::ACCEPTED);

            let second = send_update(&app, &format!("{id}-2"), "approve_me", update_body(2, Some("f2")));
            let (_, used) = poll(&id, 2).await;
            assert!(used["task"].is_null(), "nobody reads this answer: {used}");
            terminal.release.send(()).unwrap();
            let (_, answered) = forgotten.await.unwrap();
            assert!(answered["task"].is_null(), "nobody reads this answer: {answered}");
            let (status, next) = poll(&format!("{id}-next"), 10).await;
            assert_eq!((status, delivery(&next).0), (StatusCode::OK, json!("update_validation")), "{next}");
            let approved = complete(&app, delivery(&next).1.as_str().unwrap(), "approve", json!({"lease_owner":worker,"update_validation_attempt":1})).await;
            assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
            assert_eq!(second.await.unwrap().0, StatusCode::ACCEPTED);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_lease_committed_before_the_empty_answer_replays_for_either_kind() {
        for kind in ["update_validation", "workflow"] {
            let database = TestDatabase::new().await;
            let runtime = database.open().await.unwrap();
            let app = router(runtime.clone());
            let (worker, queue, run) = ("late", format!("q-late-{kind}"), format!("late-run-{kind}"));
            validating_worker(&app, worker, &queue, Some(json!(["approve_me"])), true).await;
            waiting_run(&app, &run, &queue, worker).await;
            let id = format!("terminal-race-multiplexed-{kind}");
            let mut terminal = pause_workflow_poll(&id, PollPoint::Terminal);

            // The held poll finds neither kind and stops before answering.
            let held = {
                let (app, queue, id) = (app.clone(), queue.clone(), id.clone());
                tokio::spawn(async move { multiplexed(&app, worker, &queue, &id, 0).await })
            };
            (&mut terminal.reached).await.unwrap();
            // Work of one kind arrives, and a duplicate waits for it and
            // leases it; its response is lost.
            let pending = if kind == "update_validation" {
                Some(send_update(&app, &run, "approve_me", update_body(7, Some("late-update"))))
            } else {
                start_on(&app, &format!("late-ready-{kind}"), &queue).await;
                None
            };
            let (status, leased) = multiplexed(&app, worker, &queue, &id, 10).await;
            assert_eq!((status, leased["poll_status"].clone(), delivery(&leased).0), (StatusCode::OK, json!("leased"), json!(kind)), "{leased}");
            terminal.release.send(()).unwrap();

            let (status, answered) = held.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{answered}");
            assert_eq!((answered["poll_status"].clone(), delivery(&answered)), (json!("leased"), delivery(&leased)), "{kind}: {answered}");
            let (status, retried) = multiplexed(&app, worker, &queue, &id, 0).await;
            assert_eq!((status, delivery(&retried)), (StatusCode::OK, delivery(&leased)), "{kind}: {retried}");
            if let Some(pending) = pending {
                let task = delivery(&leased).1;
                let approved = complete(&app, task.as_str().unwrap(), "approve", json!({"lease_owner":worker,"update_validation_attempt":1})).await;
                assert_eq!(approved.0, StatusCode::OK, "{}", approved.1);
                assert_eq!(pending.await.unwrap().0, StatusCode::ACCEPTED);
            }
            runtime.close().await;
            database.remove().await;
        }
    }
}

// Server #2181: a validator decides updates of a run that started before its
// workflow was edited.
#[tokio::test]
async fn a_validator_of_an_edited_workflow_decides_updates_of_an_older_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for (worker, fingerprint) in [("original", "sha256:original"), ("edited", "sha256:edited")] {
        let mut registration = validating_registration(worker, "eq", Some(json!(["approve_me"])), true);
        registration["workflow_definition_fingerprints"] = json!({"echo":fingerprint});
        let (status, body) = request(&app, "POST", "/api/worker/register", registration).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        if worker == "original" {
            waiting_run(&app, "edited-validated", "eq", worker).await;
            let (status, body) = request(&app, "DELETE", "/api/workers/original", Value::Null).await;
            assert!(status.is_success(), "{body}");
        }
    }
    let pending = send_update(&app, "edited-validated", "approve_me", update_body(1, Some("edited-1")));
    let task = poll_validation(&app, "edited", "eq").await;
    let id = task["update_validation_task_id"].as_str().unwrap();
    let (status, body) = complete(&app, id, "approve", json!({"lease_owner":"edited","update_validation_attempt":1})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pending.abort();
}
