use super::*;

const PROTOCOL: &str = "1.24";
const EFFECTIVE: &str = "effective_sdk_behavior_flags";
const READER_CAPABILITY: &str = "sdk_behavior_flags_reader";
const PROPOSAL: &str = "sdk_behavior_flags";
const ACTIVATION: &str = "sdk_behavior_flags_activation";
const ACTIVATED: &str = "SdkBehaviorFlagsActivated";
const AUTHORING_CAPABILITY: &str = "sdk_behavior_flags_authoring";

/// Server #1784: the release-build configuration that authors flags, as a
/// server started with `DW_WORKFLOW_TURN_ENROLLMENT=true` runs. No debug
/// fixture is involved, so these cases also run in release builds.
fn authoring(runtime: Runtime) -> Runtime {
    runtime.with_workflow_turn_rollout()
}

fn registration(worker: &str, offers_reader: bool) -> Value {
    let mut registration = json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["cooperative_cancellation","workflow_updates","query_tasks","update_validation_tasks"],
        "capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "continue_as_new_target_build":{"supported":true,"minimum_protocol_version":"1.21"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":PROTOCOL}
        },
        "workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[]}],
            "queries":["state"],"query_contracts":[{"name":"state","parameters":[]}],
            "updates":["set","validate"],"update_validators":["validate"],"update_contracts":[{"name":"set","parameters":[]},{"name":"validate","parameters":[]}]
        }},
    });
    if offers_reader {
        registration["capability_manifest"][READER_CAPABILITY] = json!({"supported":true,"minimum_protocol_version":PROTOCOL});
    }
    registration
}

async fn register(app: &Router, worker: &str, offers_reader: bool) -> Value {
    let (status, response) = request_protocol(app, "POST", "/api/worker/register", registration(worker, offers_reader), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    assert_eq!(response["protocol_version"], PROTOCOL);
    assert!(response["server_capabilities"].get(PROPOSAL).is_none(), "{response}");
    response
}

fn poll_request(worker: &str, id: &str) -> Value {
    json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2,"poll_request_id":id})
}

async fn claim(app: &Router, poll: Value) -> Value {
    let (status, response) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll", poll, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(response["task"].is_object(), "{response}");
    response["task"].clone()
}

fn complete_path(task: &Value) -> String {
    format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap())
}

async fn export(app: &Router, workflow: &str, run: &Value) -> Value {
    let path = format!("/api/workflows/{workflow}/runs/{}/history/export?schema_version=3", run["run_id"].as_str().unwrap());
    let (status, response) = request(app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["schema_version"], 3);
    response
}

fn activations(history: &Value) -> Vec<&Value> {
    history.as_array().unwrap().iter().filter(|event| event["type"] == ACTIVATED || event["event_type"] == ACTIVATED).collect()
}

async fn task_history(app: &Router, task: &Value, mut token: Value) -> (Vec<Value>, Vec<Value>) {
    let path = format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap());
    let mut events = Vec::new();
    let mut turns = Vec::new();
    for _ in 0..20 {
        assert!(token.is_string());
        let (status, page) = request_protocol(app, "POST", &path, json!({
            "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":token,"history_page_size":1,
        }), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page[EFFECTIVE], task[EFFECTIVE], "{page}");
        events.extend_from_slice(page["history_events"].as_array().unwrap());
        turns.extend_from_slice(page["workflow_task_turns"].as_array().unwrap());
        let next = &page["next_history_page_token"];
        if next.is_null() {
            return (events, turns);
        }
        assert_ne!(next, &token);
        token = next.clone();
    }
    panic!("the worker history pages did not reach the claim cutoff");
}

#[tokio::test]
async fn an_advancing_completion_applies_flags_to_the_carried_turn_only() {
    let database = TestDatabase::new().await;
    let runtime = authoring(database.open().await.unwrap());
    let app = router(runtime.clone());
    let worker = "activating-worker";
    let workflow = "retained-flag-emitter";
    let registration = register(&app, worker, true).await;
    assert_eq!(registration["server_capabilities"][READER_CAPABILITY]["supported"], true);
    let run = start(&app, workflow).await;
    let initial_poll = poll_request(worker, "flag-initial");
    let first = claim(&app, initial_poll.clone()).await;
    assert_eq!(first[EFFECTIVE], json!([]));

    let checkpoint_path = format!("/api/worker/workflow-tasks/{}/cancellation-scopes/checkpoint", first["task_id"].as_str().unwrap());
    let mut checkpoint = completion(&first, json!([{"type":"record_version_marker","change_id":"retained-prefix",
        "version":1,"min_supported":1,"max_supported":1}]));
    checkpoint["checkpoint_id"] = json!("retained-prefix");
    checkpoint["start_sequence"] = json!(1);
    let mut checkpoint_with_flags = checkpoint.clone();
    checkpoint_with_flags[PROPOSAL] = json!(["go.refused-checkpoint"]);
    let (status, refused) = request_protocol(&app, "POST", &checkpoint_path, checkpoint_with_flags, PROTOCOL).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "sdk_behavior_flags_unavailable");
    let (status, retained) = request_protocol(&app, "POST", &checkpoint_path, checkpoint, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{retained}");
    assert_eq!(retained["checkpointed"], true, "{retained}");
    let (events, turns) = task_history(&app, &first, retained["history_refresh_page_token"].clone()).await;
    assert_eq!(turns, [first["workflow_task_turn"].clone()]);
    assert!(events.iter().any(|event| event["event_type"] == "VersionMarkerRecorded"));
    assert!(events.iter().all(|event| event["event_type"] != ACTIVATED));
    let repeated = claim(&app, initial_poll).await;
    assert_eq!(repeated, first, "the exact poll still returns its original projection");

    let failure_path = format!("/api/worker/workflow-tasks/{}/fail", first["task_id"].as_str().unwrap());
    let (status, failure) = request_protocol(&app, "POST", &failure_path, json!({"lease_owner":worker,
        "workflow_task_attempt":first["workflow_task_attempt"],"failure":{"type":"RuntimeException","message":"replace the attempt"}}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{failure}");
    let replacement = claim(&app, poll_request(worker, "flag-replacement")).await;
    assert_eq!(replacement["task_id"], failure["next_task_id"]);
    assert_eq!(replacement["task_id"], first["task_id"]);
    assert_eq!(replacement["workflow_task_turn"], first["workflow_task_turn"]);
    assert_eq!(replacement[EFFECTIVE], json!([]));
    assert!(replacement["history_events"].as_array().unwrap().iter().any(|event| event["event_type"] == "VersionMarkerRecorded"));

    let (status, admitted) = request(&app, "POST", &format!("/api/workflows/{workflow}/update/set"),
        json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    let path = complete_path(&replacement);
    let mut invalid = completion(&replacement, json!([{"type":"invalid_fixture_command"}]));
    invalid[PROPOSAL] = json!(["go.refused-command"]);
    let (status, _) = request_protocol(&app, "POST", &path, invalid, PROTOCOL).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(activations(&history).is_empty(), "{history}");

    let mut carrier = poll_request(worker, "flag-carried-update");
    carrier["history_page_size"] = json!(1);
    let mut emitting = completion(&replacement, json!([]));
    emitting[PROPOSAL] = json!(["go.selector-order"]);
    emitting["workflow_poll"] = carrier.clone();
    let (status, receipt) = request_protocol(&app, "POST", &path, emitting.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let successor = &receipt["workflow_poll"]["answer"]["task"];
    assert_eq!(successor["run_id"], run["run_id"], "{receipt}");
    assert_eq!(successor[EFFECTIVE], json!(["go.selector-order"]));
    assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 2);
    assert_eq!(receipt["carried_workflow_task_turn"][EFFECTIVE], successor[EFFECTIVE]);
    assert_eq!(claim(&app, carrier).await, *successor);
    let (events, turns) = task_history(&app, successor, successor["next_history_page_token"].clone()).await;
    assert_eq!(turns, [successor["workflow_task_turn"].clone()]);
    assert!(events.iter().any(|event| event["event_type"] == "UpdateApplied" && event["payload"]["update_id"] == admitted["update_id"]));
    let paged = events.iter().find(|event| event["event_type"] == ACTIVATED).expect("activation on the carried claim's history pages");
    assert_eq!(paged["payload"], receipt[ACTIVATION]);
    assert_eq!(paged["sequence"], receipt[ACTIVATION]["effective_history_sequence"]);
    let bundle = export(&app, workflow, &run).await;
    let [event] = activations(&bundle["history_events"])[..] else { panic!("{bundle}") };
    assert_eq!(event["payload"], receipt[ACTIVATION]);
    assert_eq!(event["payload"]["effective_history_sequence"], event["sequence"]);
    assert_eq!(event["payload"]["turn_sequence"], 1);
    // The first turn ends before what the next one was handed out with.
    let applied_at = events.iter().find(|event| event["event_type"] == "UpdateApplied").unwrap()["sequence"].as_i64().unwrap();
    assert_eq!(bundle["workflow_task_turns"][0]["history_end_sequence"], applied_at - 1);

    let (status, advanced) = request_protocol(&app, "POST", &complete_path(successor), completion(successor,
        json!([{"type":"complete_update","update_id":admitted["update_id"],"result":envelope(Payload::Long(7))}])), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{advanced}");
    let (status, retry) = request_protocol(&app, "POST", &path, emitting, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(retry["recorded"], false);
    assert_eq!(retry[ACTIVATION], receipt[ACTIVATION]);
    assert_eq!(retry["carried_workflow_task_turn"], receipt["carried_workflow_task_turn"]);
    assert!(retry.get("workflow_poll").is_none(), "the retry grants no new lease");
    let bundle = export(&app, workflow, &run).await;
    assert_eq!(activations(&bundle["history_events"]).len(), 1);
    assert!(bundle["workflow_task_turns"][1]["history_end_sequence"].is_number());
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn import_recreates_the_open_turn_flags_and_refuses_them_on_an_unqualified_target() {
    let source_db = TestDatabase::new().await;
    let target_db = TestDatabase::new().await;
    let source_runtime = authoring(source_db.open().await.unwrap());
    let target_storage = target_db.open().await.unwrap();
    let target_runtime = target_storage.clone().with_workflow_turn_replay();
    let source = router(source_runtime.clone());
    let target = router(target_runtime.clone());
    let workflow = "portable-flag-turn";
    register(&source, "source", true).await;
    let run = start(&source, workflow).await;
    let first = claim(&source, poll_request("source", "source-first")).await;
    let mut body = completion(&first, json!([{"type":"start_timer","delay_seconds":0}]));
    body[PROPOSAL] = json!(["go.selector-order"]);
    let (status, receipt) = request_protocol(&source, "POST", &complete_path(&first), body, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let open = claim(&source, poll_request("source", "source-open")).await;
    assert_eq!(open[EFFECTIVE], json!(["go.selector-order"]));
    register(&source, "source", true).await;

    let bundle = export(&source, workflow, &run).await;
    assert_eq!(bundle["workflow_task_open_turn"]["workflow_task_id"], open["task_id"]);
    for task in bundle["tasks"].as_array().unwrap() {
        assert!(task["payload"].get("_server_effective_sdk_behavior_flags").is_none());
    }
    let import_path = "/api/workflows/import/history";
    // Only a debug fixture records turns without reading flags.
    #[cfg(debug_assertions)]
    {
        let closed_gate = router(target_storage.clone().with_workflow_turn_negotiation());
        let (status, rejected) = request(&closed_gate, "POST", import_path, json!({"bundle":bundle})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
        workflow_import_fences::refused(&rejected, "turns.sdk_behavior_flags_unavailable", "runnable SDK behavior flag histories");

        let registration = register(&closed_gate, "default-worker", true).await;
        assert!(registration["server_capabilities"].get(READER_CAPABILITY).is_none());
        let legacy = start(&closed_gate, "gated-proposal").await;
        let legacy_claim = claim(&closed_gate, poll_request("default-worker", "no-flags")).await;
        assert!(legacy_claim.get(EFFECTIVE).is_none());
        let legacy_path = complete_path(&legacy_claim);
        let mut legacy_body = completion(&legacy_claim, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
        legacy_body[PROPOSAL] = json!(["go.selector-order"]);
        let (status, rejected) = request_protocol(&closed_gate, "POST", &legacy_path, legacy_body.clone(), PROTOCOL).await;
        assert_eq!(status, StatusCode::CONFLICT, "{rejected}");
        assert_eq!(rejected["reason"], "sdk_behavior_flags_unavailable");
        legacy_body.as_object_mut().unwrap().remove(PROPOSAL);
        let (status, done) = request_protocol(&closed_gate, "POST", &legacy_path, legacy_body, PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{done}");
        let legacy_history = run_history(&closed_gate, &legacy["workflow_id"], &legacy["run_id"]).await;
        assert!(activations(&legacy_history).is_empty());
    }

    let (status, imported) = request(&target, "POST", import_path, json!({"bundle":bundle})).await;
    assert_eq!((status, imported["status"].as_str()), (StatusCode::CREATED, Some("imported")), "{imported}");
    let registration = register(&target, "target", true).await;
    assert_eq!(registration["server_capabilities"][READER_CAPABILITY]["supported"], true);
    let replacement = register(&target, "target", false).await;
    assert!(replacement["server_capabilities"].get(READER_CAPABILITY).is_none());
    let mut poll = poll_request("target", "replacement-without-reader");
    poll["timeout_seconds"] = json!(0);
    let (status, incompatible) = request_protocol(&target, "POST", "/api/worker/workflow-tasks/poll", poll, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{incompatible}");
    assert!(incompatible["task"].is_null(), "{incompatible}");

    let unflagged = start(&target, "unflagged-on-the-same-queue").await;
    let ordinary = claim(&target, poll_request("target", "ordinary-without-reader")).await;
    assert_eq!(ordinary["run_id"], unflagged["run_id"]);
    let mut complete = completion(&ordinary, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}]));
    // A run outside logical turns has nowhere to record a flag.
    complete[PROPOSAL] = json!(["go.selector-order"]);
    let (status, refused) = request_protocol(&target, "POST", &complete_path(&ordinary), complete.clone(), PROTOCOL).await;
    assert_eq!((status, refused["reason"].as_str()), (StatusCode::CONFLICT, Some("sdk_behavior_flags_unavailable")), "{refused}");
    complete.as_object_mut().unwrap().remove(PROPOSAL);
    let (status, recorded) = request_protocol(&target, "POST", &complete_path(&ordinary), complete, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{recorded}");

    register(&target, "target", true).await;
    let restored = claim(&target, poll_request("target", "restored-open")).await;
    assert_eq!(restored["task_id"], open["task_id"]);
    assert_eq!(restored["workflow_task_turn"], open["workflow_task_turn"]);
    assert_eq!(restored[EFFECTIVE], open[EFFECTIVE]);
    // The replay-only release configuration authors on an imported turn.
    let mut closure = completion(&restored, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    let history = run_history(&target, &run["workflow_id"], &run["run_id"]).await;
    closure[PROPOSAL] = json!(["go.selector-order"]);
    let (status, refused) = request_protocol(&target, "POST", &complete_path(&restored), closure.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "sdk_behavior_flag_already_active");
    assert_eq!(claim(&target, poll_request("target", "restored-open")).await, restored);
    assert_eq!(run_history(&target, &run["workflow_id"], &run["run_id"]).await, history);
    closure[PROPOSAL] = json!(["go.final-order"]);
    let (status, done) = request_protocol(&target, "POST", &complete_path(&restored), closure, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let finished = export(&target, workflow, &run).await;
    assert_eq!(finished["history_complete"], true);
    let [first, terminal_flag] = activations(&finished["history_events"])[..] else { panic!("{finished}") };
    assert_eq!(first["payload"], receipt[ACTIVATION]);
    assert_eq!(terminal_flag["payload"], done[ACTIVATION]);
    assert_eq!(terminal_flag["payload"]["turn_sequence"], 2);
    let terminal = finished["history_events"].as_array().unwrap().iter().find(|event| event["type"] == "WorkflowCompleted").unwrap();
    assert!(terminal_flag["sequence"].as_i64() < terminal["sequence"].as_i64());

    let source_attempt = claim(&source, poll_request("source", "source-reclaimed")).await;
    assert_eq!(source_attempt[EFFECTIVE], open[EFFECTIVE]);
    assert_eq!(source_attempt["workflow_task_turn"], open["workflow_task_turn"]);
    let mut continue_run = completion(&source_attempt, json!([{"type":"continue_as_new"}]));
    continue_run["workflow_poll"] = poll_request("source", "new-run-carried");
    let (status, continuation) = request_protocol(&source, "POST", &complete_path(&source_attempt), continue_run, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{continuation}");
    let successor = &continuation["workflow_poll"]["answer"]["task"];
    assert!(successor.is_object(), "{continuation}");
    assert_ne!(successor["run_id"], run["run_id"]);
    assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 1);
    assert_eq!(successor[EFFECTIVE], json!([]));
    drop(target);
    drop(source);
    target_runtime.close().await;
    source_runtime.close().await;
    target_db.remove().await;
    source_db.remove().await;
}

#[tokio::test]
async fn flagged_query_and_validation_require_a_reader_on_the_selected_protocol() {
    let database = TestDatabase::new().await;
    let runtime = authoring(database.open().await.unwrap());
    let app = router(runtime.clone());
    let worker = register(&app, "reader", true).await;
    register(&app, "turn-reader", false).await;
    let workflow_id = "flagged-read-snapshots";
    let run = start(&app, workflow_id).await;
    let first = claim(&app, poll_request("reader", "writer")).await;
    let mut complete = completion(&first, json!([{"type":"open_signal_wait","signal_name":"finish"}]));
    complete[PROPOSAL] = json!(["go.selector-order"]);
    let (status, wrote) = request_protocol(&app, "POST", &complete_path(&first), complete, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{wrote}");
    assert!(wrote[ACTIVATION].is_object(), "{wrote}");

    let query_app = app.clone();
    let query = tokio::spawn(async move {
        request(&query_app, "POST", "/api/workflows/flagged-read-snapshots/query/state", json!({"input":[]})).await
    });
    let query_path = "/api/worker/query-tasks/poll";
    let poll = async |worker: &str, id: &str, protocol: &str| {
        let body = json!({"worker_id":worker,"task_queue":"test","poll_request_id":id,"timeout_seconds":1});
        let (status, response) = request_protocol(&app, "POST", query_path, body, protocol).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        response["task"].clone()
    };
    assert!(poll("turn-reader", "query-without-reader", PROTOCOL).await.is_null());
    assert!(poll("reader", "query-older-protocol", "1.20").await.is_null());
    let task = poll("reader", "query-qualified", PROTOCOL).await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    assert_eq!(activations(&task["history_events"])[0]["payload"], wrote[ACTIVATION]);
    assert_eq!(task["workflow_task_turns"][0]["history_end_sequence"], task["last_history_sequence"]);
    assert!(poll("reader", "query-qualified", "1.20").await.is_null());
    let retry = poll("reader", "query-qualified", PROTOCOL).await;
    assert_eq!(retry["query_task_id"], task["query_task_id"]);
    assert_eq!(retry["query_task_attempt"], task["query_task_attempt"]);
    assert_eq!(retry["history_events"], task["history_events"]);
    let (status, result) = request_protocol(&app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":"reader","query_task_attempt":task["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(7))}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let (status, result) = query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{result}");

    // Queue a wake without claiming it. Validation now needs a history cut
    // past the emitter's end while the run still has that one recorded turn.
    let (status, signal) = request(&app, "POST", "/api/workflows/flagged-read-snapshots/signal/finish",
        json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{signal}");
    for multiplexed in [false, true] {
        let paths = ("/api/worker/update-validation-tasks/poll", "/api/worker/workflow-tasks/poll");
        let path = if multiplexed { paths.1 } else { paths.0 };
        let pending = update_validation::send_update(&app, workflow_id, "validate", json!({
            "input":envelope(Payload::Array(vec![])),
            "request_id":if multiplexed { "mixed-read" } else { "dedicated-read" },
            "wait_for":"accepted",
        }));
        let validation = |reader: &str, id: &str| {
            let mut body = json!({"worker_id":reader,"task_queue":"test","timeout_seconds":1});
            if multiplexed {
                body["task_kinds"] = json!(["update_validation"]);
                body["poll_request_id"] = json!(id);
            }
            body
        };
        for (id, reader, protocol) in [("no-role", "turn-reader", PROTOCOL), ("older-version", "reader", "1.20")] {
            let (status, response) = request_protocol(&app, "POST", path, validation(reader, id), protocol).await;
            assert_eq!(status, StatusCode::OK, "{response}");
            assert!(response["task"].is_null(), "{response}");
        }
        let qualified = validation("reader", "qualified-validator");
        let (status, response) = request_protocol(&app, "POST", path, qualified.clone(), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let task = &response["task"];
        assert_eq!(task["run_id"], run["run_id"], "{response}");
        assert_eq!(activations(&task["history_events"])[0]["payload"], wrote[ACTIVATION]);
        assert_eq!(task["workflow_task_turns"], retry["workflow_task_turns"]);
        let history = task["history_events"].as_array().unwrap();
        assert!(history.iter().any(|event| event["event_type"] == "SignalReceived"), "{task}");
        assert_eq!(history.last().unwrap()["sequence"], task["last_history_sequence"]);
        assert!(task["last_history_sequence"].as_i64() > retry["last_history_sequence"].as_i64());
        if multiplexed {
            let (status, downgrade) = request_protocol(&app, "POST", path, qualified.clone(), "1.20").await;
            assert_eq!(status, StatusCode::CONFLICT, "{downgrade}");
            assert!(downgrade["history_events"].is_null(), "{downgrade}");
            let (status, retried) = request_protocol(&app, "POST", path, qualified, PROTOCOL).await;
            assert_eq!(status, StatusCode::OK, "{retried}");
            assert_eq!(retried["task"], *task);
        }
        let (status, result) = request_protocol(&app, "POST",
            &format!("/api/worker/update-validation-tasks/{}/reject", task["update_validation_task_id"].as_str().unwrap()),
            json!({"lease_owner":"reader","update_validation_attempt":task["update_validation_attempt"],
                "registration_token": worker["registration_token"],"failure":{
                    "type":"FixtureRefusal","message":"Keep the run waiting for the next validation case.",
                }}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["outcome"], "rejected", "{result}");
        let (status, result) = pending.await.unwrap();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{result}");
        assert_eq!(result["update_status"], "rejected", "{result}");
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn flagged_activity_continuations_save_the_result_for_an_ordinary_workflow_claim() {
    let database = TestDatabase::new().await;
    let runtime = authoring(database.open().await.unwrap());
    let app = router(runtime.clone());
    let worker = "flagged-continuation-reader";
    let mut body = registration(worker, true);
    body["build_id"] = json!("flag-reader");
    body["supported_activity_types"] = json!(["activity"]);
    body["capabilities"].as_array_mut().unwrap().extend([json!("sticky_execution"), json!("sticky_history_suffix")]);
    body["capability_manifest"]["sticky_execution"]["supported"] = json!(true);
    body["capability_manifest"]["sticky_history_suffix"] = json!({"supported":true,"minimum_protocol_version":"1.18","version":1});
    let (status, registered) = request_protocol(&app, "POST", "/api/worker/register", body, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(registered["server_capabilities"][READER_CAPABILITY]["supported"], true);

    for version in [1, 2] {
        let workflow = format!("flagged-continuation-{version}");
        let run = start(&app, &workflow).await;
        let first = claim(&app, poll_request(worker, &format!("{workflow}-first"))).await;
        let sticky = |sequence: &Value| json!({"worker_id":worker,"workflow_id":run["workflow_id"],"run_id":run["run_id"],
            "build_id":"flag-reader","ttl_seconds":60,"history_last_sequence":sequence});
        let mut schedule = completion(&first, json!([{"type":"schedule_activity","activity_type":"activity",
            "arguments":envelope(Payload::Array(vec![]))}]));
        schedule[PROPOSAL] = json!(["go.selector-order"]);
        schedule["sticky_cache"] = sticky(&first["history_last_sequence"]);
        schedule["continuation_tail"] = json!({"version":2});
        let (status, scheduled) = request_protocol(&app, "POST", &complete_path(&first), schedule, PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{scheduled}");
        assert_eq!(scheduled["continuation_tail"], json!({"version":2,
            "after_sequence":first["history_last_sequence"],"omitted":"tail_unavailable"}));

        let (status, polled) = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll",
            poll_request(worker, &format!("{workflow}-activity")), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{polled}");
        let activity = &polled["task"];
        assert_eq!(activity["run_id"], run["run_id"], "{polled}");
        let path = format!("/api/worker/activity-tasks/{}/continuation", activity["task_id"].as_str().unwrap());
        let (status, history) = request_protocol(&app, "POST", &format!("{path}/history"),
            json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"]}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{history}");
        assert_eq!(history["continuation"], json!({"version":1,"eligible":false,
            "reason":"sdk_behavior_flags_require_workflow_claim"}));
        assert!(history.get("history_events").is_none(), "{history}");

        // Use the exact current boundary to distinguish the flag fence from
        // an ordinary prefix mismatch.
        let bundle = export(&app, &workflow, &run).await;
        let boundary = bundle["history_events"].as_array().unwrap().last().unwrap();
        assert!(boundary["id"].is_string(), "missing continuation boundary identity");
        let mut body = json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],
            "result":envelope(Payload::Long(7)),
            "workflow_poll":{"worker_id":worker,"task_queue":"test","timeout_seconds":0,"poll_request_id":format!("{workflow}-fallback")},
            "continuation":{"version":version,"history_through_sequence":boundary["sequence"],"history_last_event_id":boundary["id"],
                "commands":[{"type":"start_timer","delay_seconds":3600}]}});
        if version == 2 {
            body["continuation"]["sticky_cache"] = sticky(&boundary["sequence"]);
            body["activity_poll"] = poll_request(worker, &format!("{workflow}-speculative-activity"));
            body["activity_poll"]["timeout_seconds"] = json!(0);
        }
        let (status, result) = request_protocol(&app, "POST", &format!("{path}/complete"), body.clone(), "1.20").await;
        assert_eq!(status, StatusCode::OK, "v{version}: {}", result["reason"]);
        let reason = if version == 1 { "history_changed" } else { "sdk_behavior_flags_require_workflow_claim" };
        assert_eq!(result["continuation"], json!({"version":version,"outcome":"declined","reason":reason}), "{result}");
        assert_eq!(result["recorded"], true, "{result}");
        assert_ne!(result["workflow_poll"]["leased"], true, "{result}");
        assert!(result.get("continuation_tail").is_none(), "{result}");
        let after = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let events = after.as_array().unwrap();
        assert_eq!(events.iter().filter(|event| event["event_type"] == "ActivityCompleted").count(), 1, "{after}");
        assert!(!events.iter().any(|event| event["event_type"] == "TimerScheduled"), "{after}");

        let (status, retry) = request_protocol(&app, "POST", &format!("{path}/complete"), body, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{retry}");
        assert_eq!(retry["continuation"], result["continuation"], "{retry}");
        assert_eq!(retry["recorded"], false, "{retry}");
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, after);

        let next = claim(&app, poll_request(worker, &format!("{workflow}-ordinary"))).await;
        assert_eq!(next["task_id"], result["next_task_id"], "{next}");
        assert_eq!(next[EFFECTIVE], json!(["go.selector-order"]));
        assert_eq!(next["workflow_task_turn"]["turn_sequence"], 2);
        let complete = completion(&next, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
        let (status, done) = request_protocol(&app, "POST", &complete_path(&next), complete, PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert_eq!(done["run_status"], "completed");
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn unsupported_flag_releases_the_same_turn_for_a_different_registration() {
    let database = TestDatabase::new().await;
    let stored = database.open().await.unwrap();
    #[cfg(debug_assertions)]
    {
        let ordinary = router(stored.clone().with_workflow_turn_negotiation());
        let (status, discovery) = request(&ordinary, "GET", "/api/cluster/info", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{discovery}");
        assert!(discovery["worker_protocol"]["server_capabilities"].get(READER_CAPABILITY).is_none());
        assert!(discovery["worker_protocol"]["server_capabilities"].get(AUTHORING_CAPABILITY).is_none());
    }

    let runtime = authoring(stored);
    let app = router(runtime.clone());
    let (status, discovery) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    let advertised = &discovery["worker_protocol"]["server_capabilities"][READER_CAPABILITY];
    assert_eq!(advertised["supported"], true);
    assert_eq!(advertised["minimum_protocol_version"], PROTOCOL);
    let writer = register(&app, "emitter", true).await;
    let reader = register(&app, "replay-reader", true).await;
    assert_eq!(reader["server_capabilities"][READER_CAPABILITY], *advertised);
    let run = start(&app, "unsupported-flag-release").await;
    let first = claim(&app, poll_request("emitter", "flag-release-emitter")).await;
    let mut body = completion(&first, json!([{"type":"start_timer","delay_seconds":0}]));
    body[PROPOSAL] = json!(["go.selector-order"]);
    let (status, wrote) = request_protocol(&app, "POST", &complete_path(&first), body, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{}", wrote["reason"]);

    let pending = claim(&app, poll_request("replay-reader", "flag-first-reader")).await;
    assert_eq!(pending[EFFECTIVE], json!(["go.selector-order"]));
    let path = format!("/api/worker/workflow-tasks/{}/fail", pending["task_id"].as_str().unwrap());
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let report = json!({"lease_owner":"replay-reader","registration_token":reader["registration_token"],
        "workflow_task_attempt":pending["workflow_task_attempt"],"sdk_behavior_flag_incompatibility":{
            "flag_id":"go.selector-order","turn_sequence":pending["workflow_task_turn"]["turn_sequence"],
        }});

    let mut wrong_turn = report.clone();
    wrong_turn["sdk_behavior_flag_incompatibility"]["turn_sequence"] = json!(1);
    let mut wrong_flag = report.clone();
    wrong_flag["sdk_behavior_flag_incompatibility"]["flag_id"] = json!("go.foreign");
    for invalid in [wrong_turn, wrong_flag] {
        let (status, response) = request_protocol(&app, "POST", &path, invalid, PROTOCOL).await;
        assert_eq!((status, response["reason"].as_str()), (StatusCode::CONFLICT, Some("sdk_behavior_flag_incompatibility_mismatch")));
    }
    let mut wrong_token = report.clone();
    wrong_token["registration_token"] = writer["registration_token"].clone();
    let (status, lost) = request_protocol(&app, "POST", &path, wrong_token, PROTOCOL).await;
    assert_eq!((status, lost["reason"].as_str()), (StatusCode::CONFLICT, Some("worker_registration_lost_authority")));
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history);

    let (status, released) = request_protocol(&app, "POST", &path, report.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{}", released["reason"]);
    assert_eq!(released["outcome"], "released");
    assert_eq!(released["reason"], "unsupported_sdk_behavior_flag");
    assert_eq!(released["task_id"], pending["task_id"]);
    let (status, retry) = request_protocol(&app, "POST", &path, report.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{}", retry["reason"]);
    assert_eq!(untimed((status, retry)), untimed((status, released)));
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history);
    let mut poll = poll_request("replay-reader", "flag-refused-reader");
    poll["timeout_seconds"] = json!(0);
    let (status, answer) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", poll, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{}", answer["reason"]);
    assert!(answer["task"].is_null());

    let new = register(&app, "replay-reader", true).await;
    assert_ne!(reader["registration_token"], new["registration_token"]);
    let recovered = claim(&app, poll_request("replay-reader", "flag-compatible-reader")).await;
    assert_eq!(recovered["task_id"], pending["task_id"]);
    assert_eq!(recovered["workflow_task_turn"], pending["workflow_task_turn"]);
    assert_eq!(recovered[EFFECTIVE], pending[EFFECTIVE]);
    assert_eq!(recovered["workflow_task_attempt"].as_i64().unwrap(), pending["workflow_task_attempt"].as_i64().unwrap() + 1);

    let (status, lost) = request_protocol(&app, "POST", &path, report, PROTOCOL).await;
    assert_eq!((status, lost["reason"].as_str()), (StatusCode::CONFLICT, Some("worker_registration_lost_authority")));
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history);
    let complete = completion(&recovered, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    let (status, done) = request_protocol(&app, "POST", &complete_path(&recovered), complete, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{}", done["reason"]);
    assert_eq!(done["run_status"], "completed");
    let completed = export(&app, "unsupported-flag-release", &run).await;
    for task in completed["tasks"].as_array().unwrap() {
        assert!(task["payload"].get("_server_sdk_behavior_flag_refusals").is_none());
        assert!(task["payload"].get("_server_sdk_behavior_flag_claim_incarnation").is_none());
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

// Only the debug fixture can turn authoring off while flags are read.
#[cfg(debug_assertions)]
#[tokio::test]
async fn replay_after_authoring_is_disabled_keeps_flags_and_the_original_receipt() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_sdk_behavior_flags_fixture();
    let app = router(runtime.clone());
    let workflow_id = "flag-authoring-stopped";
    register(&app, "emitter", true).await;
    let run = start(&app, workflow_id).await;
    let initial = claim(&app, poll_request("emitter", "before-authoring-stops")).await;
    let mut completion_with_flag = completion(&initial, json!([{"type":"start_timer","delay_seconds":0}]));
    completion_with_flag[PROPOSAL] = json!(["go.timer-ceil-v1"]);
    let (status, recorded) = request_protocol(
        &app, "POST", &complete_path(&initial), completion_with_flag.clone(), PROTOCOL,
    ).await;
    assert_eq!(status, StatusCode::OK, "{recorded}");
    assert_eq!(recorded["recorded"], true);
    assert_eq!(recorded[ACTIVATION]["added_sdk_behavior_flags"], completion_with_flag[PROPOSAL]);
    drop(app);
    runtime.close().await;

    let runtime = database.open().await.unwrap().with_sdk_behavior_flags_replay_fixture();
    let app = router(runtime.clone());
    let registered = register(&app, "reader", true).await;
    assert_eq!(registered["server_capabilities"][READER_CAPABILITY]["supported"], true);
    let (status, replay) = request_protocol(
        &app, "POST", &complete_path(&initial), completion_with_flag, PROTOCOL,
    ).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["reason"], "already_completed");
    assert_eq!(replay["recorded"], false);
    assert_eq!(replay[ACTIVATION], recorded[ACTIVATION]);

    let reader_poll = poll_request("reader", "after-authoring-stops");
    let successor = claim(&app, reader_poll.clone()).await;
    assert_eq!(successor["run_id"], run["run_id"]);
    assert_eq!(successor[EFFECTIVE], json!(["go.timer-ceil-v1"]));
    assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 2);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let finish = completion(&successor, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    let mut proposed = finish.clone();
    proposed[PROPOSAL] = json!(["go.fixture-future-branch"]);
    let (status, refused) = request_protocol(&app, "POST", &complete_path(&successor), proposed, PROTOCOL).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "sdk_behavior_flags_unavailable");
    assert_eq!(claim(&app, reader_poll).await, successor);
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history);

    let (status, done) = request_protocol(&app, "POST", &complete_path(&successor), finish, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["run_status"], "completed");
    let exported = export(&app, workflow_id, &run).await;
    let retained = activations(&exported["history_events"]);
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0]["payload"], recorded[ACTIVATION]);
    drop(app);
    runtime.close().await;
    database.remove().await;
}

/// Server #1784: release builds accept a proposal only on a logical turn that
/// the live, acknowledged reader registration claimed. The flag it records
/// then goes only to readers.
#[tokio::test]
async fn release_builds_accept_proposals_only_from_an_acknowledged_reader() {
    let database = TestDatabase::new().await;
    let runtime = authoring(database.open().await.unwrap());
    let app = router(runtime.clone());
    let (status, discovery) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    let advertised = &discovery["worker_protocol"]["server_capabilities"];
    let descriptor = json!({"supported":true,"minimum_protocol_version":PROTOCOL});
    assert_eq!(advertised[AUTHORING_CAPABILITY], descriptor, "{advertised}");
    assert_eq!(advertised[READER_CAPABILITY], descriptor, "{advertised}");
    let reader = register(&app, "reader", true).await;
    assert_eq!(reader["server_capabilities"][READER_CAPABILITY], descriptor);
    assert_eq!(reader["server_capabilities"][AUTHORING_CAPABILITY], descriptor);
    let plain = register(&app, "turn-only", false).await;
    assert_eq!(plain["server_capabilities"]["workflow_task_turns"]["supported"], true, "{plain}");
    assert!(plain["server_capabilities"].get(READER_CAPABILITY).is_none(), "{plain}");
    assert!(plain["server_capabilities"].get(AUTHORING_CAPABILITY).is_none(), "{plain}");

    let workflow = "release-flag-author";
    let run = start(&app, workflow).await;
    let refused_by = async |task: &Value, poll: Value, proposal: &str| {
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let mut body = completion(task, json!([{"type":"start_timer","delay_seconds":0}]));
        body[PROPOSAL] = json!([proposal]);
        let (status, refused) = request_protocol(&app, "POST", &complete_path(task), body, PROTOCOL).await;
        assert_eq!((status, refused["reason"].as_str()), (StatusCode::CONFLICT, Some("sdk_behavior_flags_reader_required")), "{refused}");
        assert_eq!(claim(&app, poll).await, *task, "the refused claim keeps its lease");
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history, "a refusal writes nothing");
    };
    let advance = async |task: &Value| {
        let body = completion(task, json!([{"type":"start_timer","delay_seconds":0}]));
        let (status, done) = request_protocol(&app, "POST", &complete_path(task), body, PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{done}");
        assert!(done.get(ACTIVATION).is_none(), "{done}");
    };

    // A turn worker that never acknowledged the reader.
    let poll = poll_request("turn-only", "non-reader-claim");
    let first = claim(&app, poll.clone()).await;
    assert_eq!(first["run_id"], run["run_id"]);
    assert_eq!(first["workflow_task_turn"]["turn_sequence"], 1, "{first}");
    refused_by(&first, poll, "go.selector-order").await;
    advance(&first).await;

    // A reader that re-registers without the reader loses its claim, and
    // its next claim can't author either.
    let stale = claim(&app, poll_request("reader", "replaced-reader-claim")).await;
    assert_eq!(stale["workflow_task_turn"]["turn_sequence"], 2, "{stale}");
    let replaced = register(&app, "reader", false).await;
    assert_ne!(replaced["registration_token"], reader["registration_token"]);
    assert!(replaced["server_capabilities"].get(AUTHORING_CAPABILITY).is_none(), "{replaced}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let mut body = completion(&stale, json!([{"type":"start_timer","delay_seconds":0}]));
    body[PROPOSAL] = json!(["go.selector-order"]);
    let (status, lost) = request_protocol(&app, "POST", &complete_path(&stale), body, PROTOCOL).await;
    assert_eq!((status, lost["reason"].as_str()), (StatusCode::CONFLICT, Some("task_not_leased")), "{lost}");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, history);
    let poll = poll_request("reader", "former-reader-claim");
    let second = claim(&app, poll.clone()).await;
    assert_eq!(second["workflow_task_turn"], stale["workflow_task_turn"], "{second}");
    refused_by(&second, poll, "go.selector-order").await;
    advance(&second).await;

    // The live acknowledged reader authors on its own claim.
    register(&app, "reader", true).await;
    let third = claim(&app, poll_request("reader", "acknowledged-reader-claim")).await;
    assert_eq!(third["workflow_task_turn"]["turn_sequence"], 3, "{third}");
    assert_eq!(third[EFFECTIVE], json!([]));
    let mut body = completion(&third, json!([{"type":"start_timer","delay_seconds":0}]));
    body[PROPOSAL] = json!(["go.selector-order"]);
    let (status, wrote) = request_protocol(&app, "POST", &complete_path(&third), body.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{wrote}");
    assert_eq!(wrote["recorded"], true, "{wrote}");
    let activation = &wrote[ACTIVATION];
    assert_eq!(activation["added_sdk_behavior_flags"], json!(["go.selector-order"]), "{wrote}");
    assert_eq!(activation["turn_sequence"], 3, "{wrote}");
    let (status, repeated) = request_protocol(&app, "POST", &complete_path(&third), body, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!((repeated["recorded"].as_bool(), &repeated[ACTIVATION]), (Some(false), activation));
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let [recorded] = activations(&history)[..] else { panic!("{history}") };
    assert_eq!(recorded["payload"], *activation);

    // The flagged successor goes only to a reader.
    let mut idle = poll_request("turn-only", "flagged-non-reader");
    idle["timeout_seconds"] = json!(0);
    let (status, answer) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll", idle, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert!(answer["task"].is_null(), "{answer}");
    let flagged = claim(&app, poll_request("reader", "flagged-reader")).await;
    assert_eq!(flagged["run_id"], run["run_id"]);
    assert_eq!(flagged[EFFECTIVE], json!(["go.selector-order"]));
    assert_eq!(flagged["workflow_task_turn"]["turn_sequence"], 4);
    let finish = completion(&flagged, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    let (status, done) = request_protocol(&app, "POST", &complete_path(&flagged), finish, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["run_status"], "completed");
    let exported = export(&app, workflow, &run).await;
    assert_eq!(activations(&exported["history_events"]).len(), 1, "{exported}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}
