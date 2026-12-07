use super::*;

const PROTOCOL: &str = "1.24";
const EFFECTIVE: &str = "effective_sdk_behavior_flags";
const READER_CAPABILITY: &str = "sdk_behavior_flags_reader";
const PROPOSAL: &str = "sdk_behavior_flags";
const ACTIVATION: &str = "sdk_behavior_flags_activation";
const ACTIVATED: &str = "SdkBehaviorFlagsActivated";

async fn register(app: &Router, worker: &str, offers_reader: bool) -> Value {
    let mut registration = json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["cooperative_cancellation","workflow_updates"],
        "capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "continue_as_new_target_build":{"supported":true,"minimum_protocol_version":"1.21"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":PROTOCOL}
        },
        "workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[]}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[]}]
        }},
    });
    if offers_reader {
        registration["capability_manifest"][READER_CAPABILITY] = json!({"supported":true,"minimum_protocol_version":PROTOCOL});
    }
    let (status, response) = request_protocol(app, "POST", "/api/worker/register", registration, "1.20").await;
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
    let runtime = database.open().await.unwrap().with_sdk_behavior_flags_fixture();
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
    assert_ne!(replacement["task_id"], first["task_id"]);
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
    assert_eq!(successor["workflow_update_id"], admitted["update_id"]);
    assert_eq!(successor[EFFECTIVE], json!(["go.selector-order"]));
    assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 2);
    assert_eq!(receipt["carried_workflow_task_turn"][EFFECTIVE], successor[EFFECTIVE]);
    assert_eq!(claim(&app, carrier).await, *successor);
    let (events, turns) = task_history(&app, successor, successor["next_history_page_token"].clone()).await;
    assert_eq!(turns, [successor["workflow_task_turn"].clone()]);
    let paged = events.iter().find(|event| event["event_type"] == ACTIVATED).expect("activation on the carried claim's history pages");
    assert_eq!(paged["payload"], receipt[ACTIVATION]);
    assert_eq!(paged["sequence"], receipt[ACTIVATION]["effective_history_sequence"]);
    let bundle = export(&app, workflow, &run).await;
    let [event] = activations(&bundle["history_events"])[..] else { panic!("{bundle}") };
    assert_eq!(event["payload"], receipt[ACTIVATION]);
    assert_eq!(event["payload"]["effective_history_sequence"], event["sequence"]);
    assert_eq!(event["payload"]["turn_sequence"], 1);
    assert_eq!(bundle["workflow_task_turns"][0]["history_end_sequence"], successor["workflow_task_turn"]["history_start_sequence"]);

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
    let source_runtime = source_db.open().await.unwrap().with_sdk_behavior_flags_fixture();
    let target_storage = target_db.open().await.unwrap();
    let target_runtime = target_storage.clone().with_sdk_behavior_flags_fixture();
    let source = router(source_runtime.clone());
    let target = router(target_runtime.clone());
    let closed_gate = router(target_storage.clone().with_workflow_turn_negotiation());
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
    let complete = completion(&ordinary, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}]));
    let (status, recorded) = request_protocol(&target, "POST", &complete_path(&ordinary), complete, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{recorded}");

    register(&target, "target", true).await;
    let restored = claim(&target, poll_request("target", "restored-open")).await;
    assert_eq!(restored["task_id"], open["task_id"]);
    assert_eq!(restored["workflow_task_turn"], open["workflow_task_turn"]);
    assert_eq!(restored[EFFECTIVE], open[EFFECTIVE]);
    let mut closure = completion(&restored, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]));
    closure[PROPOSAL] = json!(["go.selector-order"]);
    let (status, refused) = request_protocol(&target, "POST", &complete_path(&restored), closure.clone(), PROTOCOL).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["reason"], "sdk_behavior_flag_already_active");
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
    drop(closed_gate);
    drop(target);
    drop(source);
    target_runtime.close().await;
    source_runtime.close().await;
    target_db.remove().await;
    source_db.remove().await;
}
