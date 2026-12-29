use super::*;

// Server's POST …/cancellation-scopes/checkpoint over Core's
// checkpointCancellationScopePrefix: a cooperative worker commits the
// commands it recorded earlier in its turn, under the same claim, before
// opening a cancellation scope.

async fn register(app: &Router, worker: &str, capabilities: Value) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn claim(app: &Router, worker: &str) -> Value {
    let response = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

async fn snapshot_pages(app: &Router, task: &Value, mut token: Value, cut: &Value) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let path = format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap());
    let mut events = Vec::new();
    let mut turns = Vec::new();
    let mut inputs = Vec::new();
    for _ in 0..40 {
        let (status, page) = request_protocol(app, "POST", &path, json!({
            "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":token,"history_page_size":1,
        }), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(&page["last_history_sequence"], cut);
        for (field, records) in [("history_events", &mut events), ("workflow_task_turns", &mut turns), ("workflow_task_turn_inputs", &mut inputs)] {
            let page = page[field].as_array().unwrap();
            assert!(page.len() <= 1, "{field}");
            records.extend_from_slice(page);
        }
        let next = &page["next_history_page_token"];
        if next.is_null() {
            return (events, turns, inputs);
        }
        assert_ne!(next, &token);
        token = next.clone();
    }
    panic!("tracked history pages did not reach the snapshot end")
}

async fn checkpoint(app: &Router, task: &Value, fields: Value, protocol: &str) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/checkpoint",
        task["task_id"].as_str().unwrap()), body, protocol).await
}

fn marker(change: &str) -> Value {
    json!({"type":"record_version_marker","change_id":change,"version":1,"min_supported":1,"max_supported":1})
}

fn prefix() -> Value {
    json!([{"type":"record_side_effect","result":envelope(Payload::Long(7))}, marker("before-scope")])
}

fn history_types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn a_scope_prefix_commits_under_the_claim_and_retries_from_its_receipt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;
    let run = start(&app, "scope-prefix").await;
    let task = claim(&app, "scope-worker").await;

    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"prefix-1","start_sequence":1,"commands":prefix()}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!((receipt["checkpointed"].clone(), receipt["duplicate"].clone(), receipt["reason"].clone()),
        (json!(true), json!(false), Value::Null), "{receipt}");
    assert_eq!((receipt["checkpoint_id"].clone(), receipt["task_id"].clone(), receipt["workflow_run_id"].clone(),
        receipt["workflow_task_attempt"].clone(), receipt["lease_owner"].clone(), receipt["start_sequence"].clone(),
        receipt["next_sequence"].clone(), receipt["created_task_ids"].clone()),
        (json!("prefix-1"), task["task_id"].clone(), run["run_id"].clone(), task["workflow_task_attempt"].clone(),
            task["lease_owner"].clone(), json!(1), json!(3), json!([])));
    let fingerprint = receipt["fingerprint"].as_str().unwrap();
    assert!(fingerprint.len() == 64 && fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()), "{receipt}");
    assert!(receipt["lease_expires_at"].is_string() && receipt["recorded_at"].is_string(), "{receipt}");
    assert_eq!(receipt["history_refresh_page_token"], "MA==");
    assert!(receipt["protocol_version"].is_string() && receipt["server_capabilities"].is_object(), "{receipt}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let recorded = history_types(&history);
    assert!(recorded.ends_with(&["SideEffectRecorded".to_owned(), "VersionMarkerRecorded".to_owned()]), "{recorded:?}");
    let events = recorded.len();

    // An identical retry answers the retained receipt and writes nothing.
    let (status, again) = checkpoint(&app, &task, json!({"checkpoint_id":"prefix-1","start_sequence":1,"commands":prefix()}), "1.20").await;
    assert_eq!((status, again["duplicate"].clone()), (StatusCode::OK, json!(true)), "{again}");
    for field in ["fingerprint", "next_sequence", "recorded_at", "lease_expires_at", "created_task_ids"] {
        assert_eq!(again[field], receipt[field], "{field}");
    }
    // The same id with other commands, or a new id at a used sequence.
    let (status, mismatch) = checkpoint(&app, &task,
        json!({"checkpoint_id":"prefix-1","start_sequence":1,"commands":[marker("other")]}), "1.20").await;
    assert_eq!((status, mismatch["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_scope_checkpoint_mismatch")));
    assert_eq!((mismatch["checkpointed"].clone(), mismatch["duplicate"].clone(), mismatch["task_id"].clone()),
        (json!(false), json!(false), task["task_id"].clone()), "{mismatch}");
    let (status, stale) = checkpoint(&app, &task,
        json!({"checkpoint_id":"prefix-2","start_sequence":1,"commands":[marker("late")]}), "1.20").await;
    assert_eq!((status, stale["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_scope_checkpoint_sequence_mismatch")));
    assert_eq!(history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await).len(), events);

    // The claim is unchanged: the worker opens its scope at the next
    // sequence and completes the turn.
    let (status, opened) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":3}), "1.20").await;
    assert_eq!((status, opened["opened"].clone()), (StatusCode::OK, json!(true)), "{opened}");
    let canonical = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let canonical = canonical.as_array().unwrap();
    let last = canonical.last().unwrap();
    assert_eq!(last["event_type"], "CancellationScopeOpened");
    let history_path = format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap());
    let mut cursor = opened["history_refresh_page_token"].clone();
    let mut event_ids = std::collections::HashSet::new();
    for event in canonical {
        assert!(cursor.is_string(), "history ended before the canonical sequence {}", event["sequence"]);
        let (status, page) = request_protocol(&app, "POST", &history_path, json!({
            "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":cursor,"history_page_size":1
        }), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["history_events"].as_array().unwrap().len(), 1);
        let refreshed = &page["history_events"][0];
        assert_eq!(refreshed["namespace"], task["namespace"]);
        assert_eq!(refreshed["namespace"], "default");
        assert!(event_ids.insert(refreshed["id"].as_str().unwrap().to_owned()));
        if refreshed["event_type"] == "CancellationScopeOpened" {
            assert_eq!(refreshed["id"], opened["history_event_id"]);
        }
        for field in ["sequence", "event_type", "payload"] {
            assert_eq!(refreshed[field], event[field], "worker history {field}");
        }
        cursor = page["next_history_page_token"].clone();
    }
    assert!(cursor.is_null());
    let finished = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    assert_eq!(finished.1["run_status"], "completed", "{}", finished.1);
}

#[tokio::test]
async fn a_prefix_schedules_operations_and_refuses_what_closes_a_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;
    let run = start(&app, "scope-prefix-ops").await;
    let task = claim(&app, "scope-worker").await;
    for (commands, reason) in [
        (json!([marker("a"), {"type":"complete_workflow","result":envelope(Payload::Null)}]), "invalid_cancellation_scope_checkpoint_commands"),
    ] {
        let (status, refused) = checkpoint(&app, &task, json!({"checkpoint_id":"ops","start_sequence":1,"commands":commands}), "1.20").await;
        assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!(reason)), "{refused}");
        assert_eq!(refused["history_refresh_page_token"], "MA==", "{refused}");
    }
    assert!(!history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await).contains(&"VersionMarkerRecorded".to_owned()));

    // A timer in a prefix creates its task, as a completion would.
    let (status, receipt) = checkpoint(&app, &task,
        json!({"checkpoint_id":"ops","start_sequence":1,"commands":[{"type":"start_timer","delay_seconds":3600}]}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!((receipt["next_sequence"].clone(), receipt["created_task_ids"].as_array().map(Vec::len)), (json!(2), Some(1)), "{receipt}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(history_types(&history).contains(&"TimerScheduled".to_owned()));
}

#[tokio::test]
async fn the_route_checks_fields_and_claim_before_core() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;
    register(&app, "plain-worker", json!([])).await;
    start(&app, "scope-gates").await;
    let task = claim(&app, "scope-worker").await;

    let (status, invalid) = published_schemas::refusing("checkpoint without checkpoint_id and with start_sequence 0",
        checkpoint(&app, &task, json!({"start_sequence":0,"sticky_cache":{"ttl_seconds":1},"commands":prefix()}), "1.20")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    assert_eq!(invalid["errors"], json!({"checkpoint_id":["The checkpoint id field is required."],
        "start_sequence":["The start sequence field must be at least 1."],
        "sticky_cache":["The sticky cache field is prohibited."]}), "{invalid}");

    let mut other = task.clone();
    other["lease_owner"] = json!("someone-else");
    let (status, foreign) = checkpoint(&app, &other, json!({"checkpoint_id":"g","start_sequence":1,"commands":prefix()}), "1.20").await;
    assert_eq!((status, foreign["reason"].clone()), (StatusCode::CONFLICT, json!("lease_owner_mismatch")), "{foreign}");

    // A claim issued to a worker without cooperative cancellation.
    let finished = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    start(&app, "scope-gates-plain").await;
    let plain = claim(&app, "plain-worker").await;
    let (status, refused) = checkpoint(&app, &plain, json!({"checkpoint_id":"g","start_sequence":1,"commands":prefix()}), "1.20").await;
    assert_eq!((status, refused.get("task_id").cloned(), refused["reason"].clone()),
        (StatusCode::CONFLICT, None, json!("active_claim_cancellation_not_supported")), "{refused}");
    assert!(refused.get("history_refresh_page_token").is_none(), "{refused}");
}

#[tokio::test]
async fn after_a_root_cancellation_is_delivered_only_cleanup_is_checkpointed() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;

    // Requested while the worker runs the task: a checkpoint refuses what a
    // completion refuses.
    start(&app, "scope-behind").await;
    let behind = claim(&app, "scope-worker").await;
    assert_eq!(request(&app, "POST", "/api/workflows/scope-behind/cancel", json!({})).await.0, StatusCode::ACCEPTED);
    let child = json!([{"type":"start_child_workflow","workflow_type":"echo","arguments":envelope(Payload::Array(vec![]))}]);
    let (status, refused) = checkpoint(&app, &behind, json!({"checkpoint_id":"c","start_sequence":1,"commands":child}), "1.20").await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_requested")), "{refused}");

    start(&app, "scope-cancelled").await;
    picked_up(&database).await;
    let response = request(&app, "POST", "/api/workflows/scope-cancelled/cancel",
        json!({"reason":"stop","cleanup_timeout_seconds":30})).await;
    assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
    let pending = response.1["cancellation_request"].clone();
    let task = claim(&app, "scope-worker").await;

    // Delivered at sequence 1, a prefix after the boundary is cleanup.
    let delivered = super::cooperative_children::deliver(&app, &task, &pending, 1, "timer").await;
    assert_eq!(delivered.1["delivered"], true, "{}", delivered.1);
    let (status, early) = checkpoint(&app, &task, json!({"checkpoint_id":"c","start_sequence":1,"commands":prefix()}), "1.20").await;
    assert_eq!((status, early["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_requested")), "{early}");
    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"c","start_sequence":2,"commands":prefix()}), "1.20").await;
    assert_eq!((status, receipt["next_sequence"].clone()), (StatusCode::OK, json!(4)), "{receipt}");
}

/// A cooperative worker that declares the `finish` signal and the `set`
/// update, as `update_worker` does.
async fn contract_worker(app: &Router, worker: &str) {
    let registered = request_protocol(app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["cooperative_cancellation", "workflow_updates"],"workflow_command_contracts":{"echo":{
            "signals":["finish"],"signal_contracts":[{"name":"finish","parameters":[{"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}],
            "updates":["set"],"update_validators":[],"update_contracts":[{"name":"set","parameters":[{"name":"value","type":"int","required":true,"variadic":false,"default_available":false,"allows_null":false}]}]
        }}}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

// Core's recordAppliedSignalForSignalResume applies a resumed task's signal
// once: a prefix checkpoint applies it, and the second checkpoint and the
// completion on the same claim leave it applied. The retained application
// reference belongs to the claim that wrote it, including a condition that
// consumes an undeclared signal without a separate SignalApplied event.
#[tokio::test]
async fn a_signal_resumed_claim_checkpoints_then_completes() {
    for declared in [true, false] {
        assert_signal_checkpoint(declared, false).await;
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_tracked_signal_checkpoint_keeps_its_applying_turn_open() {
    for declared in [true, false] {
        assert_signal_checkpoint(declared, true).await;
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_tracked_activity_outcome_is_applied_once_on_the_resuming_turn() {
    for (outcome, event_type) in [("complete", "ActivityCompleted"), ("fail", "ActivityFailed"), ("timeout", "ActivityTimedOut")] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap().with_workflow_turn_recording();
        let app = router(runtime.clone());
        let worker = "tracked-activity-worker";
        let registered = request_protocol(&app, "POST", "/api/worker/register", json!({
            "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":["activity"],"capabilities":["cooperative_cancellation"],
        }), "1.20").await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        let run = start(&app, "tracked-activity").await;
        let first = claim(&app, worker).await;
        let scheduled = finish_task(&app, &first, json!([{
            "type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![])),
            "retry_policy":{"max_attempts":1,"backoff_seconds":[0],"start_to_close_timeout":60},
        }])).await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
        let activity = poll(&app, worker, "activity").await;
        let mut body = json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"]});
        let resumed = match outcome {
            "timeout" => {
                database.execute("UPDATE activity_executions SET close_deadline_at='2020-01-02 03:04:05'").await;
                claim(&app, worker).await
            }
            "fail" => {
                body["failure"] = json!({"type":"RuntimeException","message":"terminal fixture"});
                let path = format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap());
                let failed = request(&app, "POST", &path, body).await;
                assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
                claim(&app, worker).await
            }
            _ => {
                body["result"] = envelope(Payload::Long(7));
                body["workflow_poll"] = json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,
                    "poll_request_id":"tracked-activity-resumption"});
                let path = format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap());
                let done = request_protocol(&app, "POST", &path, body, "1.20").await;
                assert_eq!(done.0, StatusCode::OK, "{}", done.1);
                assert_eq!(done.1["workflow_poll"]["leased"], true, "{}", done.1);
                done.1["workflow_poll"]["answer"]["task"].clone()
            }
        };
        assert_eq!(resumed["run_id"], run["run_id"], "{outcome}");
        assert_eq!(resumed["workflow_task_turn"]["turn_sequence"], 2, "{outcome}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let events = events_of(&history, event_type);
        assert_eq!(events.len(), 1, "{history}");
        assert_eq!(events[0]["payload"]["activity_execution_id"], activity["activity_execution_id"], "{outcome}");
        let export_path = format!("/api/workflows/tracked-activity/runs/{}/history/export?schema_version=3", run["run_id"].as_str().unwrap());
        let (status, claimed) = request(&app, "GET", &export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{claimed}");
        assert_eq!(claimed["workflow_task_turn_inputs"], json!([]));

        for (sequence, id) in [(2, "observed-activity"), (3, "retained-activity")] {
            let (status, receipt) = checkpoint(&app, &resumed,
                json!({"checkpoint_id":id,"start_sequence":sequence,"commands":[marker(id)]}), "1.20").await;
            assert_eq!((status, receipt["checkpointed"].clone()), (StatusCode::OK, json!(true)), "{outcome}: {}", receipt["reason"]);
            let (status, retained) = request(&app, "GET", &export_path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{retained}");
            assert!(retained["workflow_task_turns"][1]["history_end_sequence"].is_null());
            assert_eq!(retained["workflow_task_turn_inputs"], json!([{"history_sequence":events[0]["sequence"],"turn_sequence":2}]));
        }
        if outcome == "complete" {
            let (status, completed) = finish_task(&app, &resumed, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
            assert_eq!((status, completed["run_status"].clone()), (StatusCode::OK, json!("completed")), "{completed}");
            let (status, closed) = request(&app, "GET", &export_path, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{closed}");
            assert_eq!(closed["history_complete"], true);
            assert_eq!(closed["workflow_task_turn_inputs"], json!([{"history_sequence":events[0]["sequence"],"turn_sequence":2}]));
        }
        drop(app);
        runtime.close().await;
        database.remove().await;
    }
}

async fn assert_signal_checkpoint(declared: bool, track_turns: bool) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    #[cfg(debug_assertions)]
    let runtime = if track_turns { runtime.with_workflow_turn_recording() } else { runtime };
    let app = router(runtime.clone());
    if declared {
        contract_worker(&app, "signal-worker").await;
    }
    let run = start(&app, "scope-signal").await;
    let export_path = format!("/api/workflows/scope-signal/runs/{}/history/export", run["run_id"].as_str().unwrap());
    let tracked_export_path = format!("{export_path}?schema_version=3");
    if track_turns {
        let (status, refused) = request(&app, "GET", &export_path, Value::Null).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["reason"], "history_export_workflow_turns_required");
        let (status, pending) = request(&app, "GET", &tracked_export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["schema_version"], 3);
        assert_eq!(pending["history_complete"], false);
        assert_eq!(pending["workflow_task_turns"], json!([]));
        assert_eq!(pending["workflow_task_turn_inputs"], json!([]));
    }
    if !declared {
        register(&app, "signal-worker", json!(["cooperative_cancellation"])).await;
    }
    let first = claim(&app, "signal-worker").await;
    let open = if declared {
        json!({"type":"open_signal_wait","signal_name":"finish"})
    } else {
        json!({"type":"open_condition_wait","condition_key":"finish"})
    };
    let parked = finish_task(&app, &first, json!([open])).await;
    assert_eq!(parked.0, StatusCode::OK, "{}", parked.1);
    let parked_cut = if track_turns {
        let parked_history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        Some(parked_history.as_array().unwrap().last().unwrap()["sequence"].to_string())
    } else {
        None
    };
    let signalled = request(&app, "POST", "/api/workflows/scope-signal/signal/finish",
        json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    assert_eq!(signalled.0, StatusCode::ACCEPTED, "{}", signalled.1);
    let task = claim(&app, "signal-worker").await;
    let task = if track_turns {
        let path = format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap());
        let body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"RuntimeException","message":"retry this fixture"}});
        let (status, refusal) = request_protocol(&app, "POST", &path, body, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{refusal}");
        let (status, replacement) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"signal-worker","task_queue":"test","history_page_size":1,"timeout_seconds":2}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{replacement}");
        let replacement = replacement["task"].clone();
        assert_eq!(replacement["task_id"], task["task_id"]);
        assert_eq!(replacement["task_id"], refusal["next_task_id"]);
        assert_eq!(replacement["workflow_task_attempt"].as_i64(), task["workflow_task_attempt"].as_i64().map(|attempt| attempt + 1));
        replacement
    } else {
        task
    };

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "SignalApplied").len(), 1, "{history}");
    let claim_cut = history.as_array().unwrap().last().unwrap()["sequence"].as_i64().unwrap();
    let mut prefix = json!({"checkpoint_id":"after-signal","start_sequence":2,"commands":[marker("after-signal")]});
    if !declared {
        prefix["commands"] = json!([{"type":"resolve_condition_wait","sequence":1}, marker("after-signal")]);
    }
    let (status, receipt) = checkpoint(&app, &task, prefix.clone(), "1.20").await;
    assert_eq!((status, receipt["next_sequence"].clone()), (StatusCode::OK, json!(3)), "{receipt}");
    let checkpointed = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let applications = events_of(&checkpointed, "SignalApplied");
    assert_eq!(applications.len(), 1, "{checkpointed}");
    let application = applications[0];
    if declared {
        assert_eq!(application["payload"]["signal_id"], events_of(&history, "SignalReceived")[0]["payload"]["signal_id"]);
    }
    if let Some(parked_cut) = parked_cut {
        let turns = text_rows(&database,
            "SELECT CAST(turn_sequence AS TEXT),COALESCE(CAST(history_end_sequence AS TEXT),writing_task_id) FROM dw_workflow_turns ORDER BY turn_sequence",
            "SELECT turn_sequence::text,COALESCE(history_end_sequence::text,writing_task_id) FROM dw_workflow_turns ORDER BY turn_sequence",
            "SELECT CAST(turn_sequence AS CHAR),COALESCE(CAST(history_end_sequence AS CHAR),writing_task_id) FROM dw_workflow_turns ORDER BY turn_sequence").await;
        assert_eq!(turns, [("1".into(), parked_cut), ("2".into(), task["task_id"].as_str().unwrap().into())]);
        assert_eq!(turn_inputs(&database).await, [(application["sequence"].to_string(), "2".into())]);
        let (status, open) = request(&app, "GET", &tracked_export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{open}");
        assert_eq!(open["history_complete"], false);
        assert_eq!(open["workflow_task_turns"].as_array().unwrap().len(), 2);
        assert_eq!(open["workflow_task_turns"][1], json!({
            "turn_sequence": 2, "history_start_sequence": claim_cut, "history_end_sequence": null,
        }));
        assert_eq!(open["workflow_task_turn_inputs"], json!([
            {"history_sequence":application["sequence"],"turn_sequence":2},
        ]));
    }

    let (status, same) = checkpoint(&app, &task, prefix.clone(), "1.20").await;
    assert_eq!((status, same["duplicate"].clone()), (StatusCode::OK, json!(true)), "{same}");
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, checkpointed);
    let (status, second) = checkpoint(&app, &task,
        json!({"checkpoint_id":"second","start_sequence":3,"commands":[marker("second")]}), "1.20").await;
    assert_eq!((status, second["next_sequence"].clone()), (StatusCode::OK, json!(4)), "{second}");
    if track_turns {
        assert_eq!(same["history_refresh_page_token"], receipt["history_refresh_page_token"]);
        assert_ne!(second["history_refresh_page_token"], receipt["history_refresh_page_token"]);
        let old_cut = history.as_array().unwrap().last().unwrap()["sequence"].clone();
        let (mut old_events, mut old_turns, mut old_inputs) = snapshot_pages(&app, &task, task["next_history_page_token"].clone(), &old_cut).await;
        old_events.insert(0, task["history_events"][0].clone());
        old_turns.insert(0, task["workflow_task_turns"][0].clone());
        old_inputs.splice(0..0, task["workflow_task_turn_inputs"].as_array().unwrap().clone());
        assert_eq!(old_events.last().unwrap()["sequence"], old_cut);
        assert_eq!(old_events.len(), history.as_array().unwrap().len());
        assert_eq!(old_turns.len(), 2);
        assert_eq!(old_turns[1], task["workflow_task_turn"]);

        let new_cut = checkpointed.as_array().unwrap().last().unwrap()["sequence"].clone();
        let (new_events, new_turns, new_inputs) = snapshot_pages(&app, &task, receipt["history_refresh_page_token"].clone(), &new_cut).await;
        assert_eq!(new_events.len(), checkpointed.as_array().unwrap().len());
        assert_eq!(new_events.last().unwrap()["sequence"], new_cut);
        assert_eq!(new_turns, old_turns);
        assert_eq!(new_inputs, [json!({"history_sequence":application["sequence"],"turn_sequence":2})]);
        assert_eq!(new_inputs, old_inputs);
        let old_received = old_events.iter().find(|event| event["event_type"] == "SignalReceived").unwrap();
        let new_received = new_events.iter().find(|event| event["event_type"] == "SignalReceived").unwrap();
        assert_eq!(old_received["payload"]["workflow_sequence"], application["payload"]["sequence"]);
        assert_eq!(new_received["payload"], old_received["payload"]);
        let (status, opened) = request_protocol(&app, "POST",
            &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":4}), "1.20").await;
        assert_eq!((status, opened["opened"].clone()), (StatusCode::OK, json!(true)), "{opened}");
        let opened_history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let opened_cut = &opened_history.as_array().unwrap().last().unwrap()["sequence"];
        let (opened_events, open_turns, open_inputs) = snapshot_pages(&app, &task, opened["history_refresh_page_token"].clone(), opened_cut).await;
        assert_eq!(opened_events.last().unwrap()["id"], opened["history_event_id"]);
        assert_eq!(open_turns, old_turns);
        assert_eq!(open_inputs, new_inputs);

        let path = format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap());
        let cursor = task["next_history_page_token"].as_str().unwrap();
        let (body, _) = cursor.rsplit_once('.').unwrap();
        let other_signature = format!("{body}.{}", "A".repeat(43));
        let (status, refused) = request_protocol(&app, "POST", &path, json!({
            "lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "next_history_page_token":other_signature,"history_page_size":1,
        }), "1.20").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["reason"], "invalid_workflow_turn_history_cursor");
    }
    let finished = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!((finished.0, finished.1["run_status"].clone()), (StatusCode::OK, json!("completed")), "{}", finished.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events_of(&history, "SignalApplied"), vec![application], "{history}");
    let (status, export) = request(&app, "GET", &export_path, Value::Null).await;
    if track_turns {
        assert_eq!(status, StatusCode::CONFLICT, "{export}");
        assert_eq!(export["reason"], "history_export_workflow_turns_required");
        let cuts = text_rows(&database,
            "SELECT CAST(history_start_sequence AS TEXT),CAST(history_end_sequence AS TEXT) FROM dw_workflow_turns WHERE turn_sequence=2",
            "SELECT history_start_sequence::text,history_end_sequence::text FROM dw_workflow_turns WHERE turn_sequence=2",
            "SELECT CAST(history_start_sequence AS CHAR),CAST(history_end_sequence AS CHAR) FROM dw_workflow_turns WHERE turn_sequence=2").await;
        let last_sequence = history.as_array().unwrap().last().unwrap()["sequence"].as_i64().unwrap();
        assert_eq!(cuts, [(claim_cut.to_string(), last_sequence.to_string())]);
        assert_eq!(turn_inputs(&database).await, [(application["sequence"].to_string(), "2".into())]);
        let (status, tracked) = request(&app, "GET", &tracked_export_path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{tracked}");
        assert_eq!(tracked["history_complete"], true);
        assert_eq!(tracked["schema_version"], 3);
        let turns = tracked["workflow_task_turns"].as_array().unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["turn_sequence"], 1);
        assert_eq!(turns[1], json!({"turn_sequence":2,"history_start_sequence":claim_cut,"history_end_sequence":last_sequence}));
        assert_eq!(tracked["workflow_task_turn_inputs"], json!([
            {"history_sequence":application["sequence"],"turn_sequence":2},
        ]));
        assert_eq!(tracked["history_events"][(application["sequence"].as_u64().unwrap() - 1) as usize]["type"], "SignalApplied");
        assert_eq!(tracked["integrity"]["checksum"], super::history_export::checksum(&tracked));
        let (_, repeated) = request(&app, "GET", &tracked_export_path, Value::Null).await;
        assert_eq!(repeated["dedupe_key"], tracked["dedupe_key"]);
    } else {
        assert_eq!(status, StatusCode::OK, "{export}");
        let exported = export["history_events"].as_array().unwrap().iter()
            .find(|event| event["sequence"] == application["sequence"]).unwrap();
        assert_eq!(exported["type"], "SignalApplied");
        assert_eq!(exported["workflow_task_id"], task["task_id"]);
    }
    runtime.close().await;
    database.remove().await;
}

// Core's nextDurableCommandSequence counts SearchAttributesUpserted, so a
// prefix that ends in an upsert is followed at its receipt's next sequence.
#[tokio::test]
async fn a_prefix_ending_in_a_search_attribute_upsert_is_followed_at_its_next_sequence() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let defined = request(&app, "POST", "/api/search-attributes", json!({"name":"ScopeCount","type":"int"})).await;
    assert_eq!(defined.0, StatusCode::CREATED, "{}", defined.1);
    register(&app, "scope-worker", json!(["cooperative_cancellation", "typed_search_attributes"])).await;
    start(&app, "scope-upsert").await;
    let task = claim(&app, "scope-worker").await;
    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"upsert","start_sequence":1,
        "commands":[{"type":"upsert_search_attributes","attributes":{"ScopeCount":1}}]}), "1.20").await;
    assert_eq!((status, receipt["next_sequence"].clone()), (StatusCode::OK, json!(2)), "{receipt}");
    let (status, opened) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":2}), "1.20").await;
    assert_eq!((status, opened["opened"].clone()), (StatusCode::OK, json!(true)), "{opened}");
}

// Core changes a run's status at completion (markRunWaiting), not at a
// prefix checkpoint: a timer in a prefix leaves the run as the claim found it.
#[tokio::test]
async fn a_prefix_leaves_the_run_status_until_completion() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;
    start(&app, "scope-status").await;
    let task = claim(&app, "scope-worker").await;
    let status_of = || async { request(&app, "GET", "/api/workflows/scope-status", Value::Null).await.1["status"].clone() };
    let claimed = status_of().await;
    assert_ne!(claimed, "waiting");
    let (status, receipt) = checkpoint(&app, &task,
        json!({"checkpoint_id":"timer","start_sequence":1,"commands":[{"type":"start_timer","delay_seconds":3600}]}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(status_of().await, claimed);
    let finished = finish_task(&app, &task, json!([marker("after-timer")])).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    assert_eq!(status_of().await, "waiting");
}

// The answer to an update takes no sequence: the command after it takes the
// workflow's next step, in a completion as in a prefix checkpoint.
#[tokio::test]
async fn the_answer_to_an_update_takes_no_sequence() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    contract_worker(&app, "update-worker").await;
    let run = start(&app, "scope-updates").await;
    let first = claim(&app, "update-worker").await;
    let parked = finish_task(&app, &first, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(parked.0, StatusCode::OK, "{}", parked.1);
    for (round, through) in [(1, "complete"), (2, "checkpoint")] {
        let accepted = request(&app, "POST", "/api/workflows/scope-updates/update/set",
            json!({"input":envelope(Payload::Array(vec![Payload::Long(round)])),"request_id":format!("set-{round}"),"wait_for":"accepted"})).await;
        assert_eq!(accepted.0, StatusCode::ACCEPTED, "{}", accepted.1);
        let task = claim(&app, "update-worker").await;
        assert_eq!(applied_update(&task), accepted.1["update_id"], "{task}");
        let commands = json!([{"type":"complete_update","update_id":accepted.1["update_id"],"result":envelope(Payload::Long(round))},
            marker(&format!("after-update-{round}"))]);
        if through == "complete" {
            let finished = finish_task(&app, &task, commands).await;
            assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
        } else {
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            let next = events_of(&history, "VersionMarkerRecorded").iter().filter_map(|event| event["payload"]["sequence"].as_i64()).max().unwrap() + 1;
            let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"update","start_sequence":next,"commands":commands}), "1.20").await;
            assert_eq!((status, receipt["next_sequence"].clone()), (StatusCode::OK, json!(next + 1)), "{receipt}");
        }
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let update = *events_of(&history, "UpdateCompleted").last().unwrap();
        let marker_event = events_of(&history, "VersionMarkerRecorded").into_iter()
            .find(|event| event["payload"]["change_id"] == format!("after-update-{round}")).unwrap();
        assert_eq!(marker_event["payload"]["sequence"].as_i64().unwrap(), update["payload"]["sequence"].as_i64().unwrap(),
            "{update} {marker_event}");
    }
}

// A checkpoint keeps its claim, so a child start turn (Server #966) has no
// turn to give there: the prefix is refused before any child starts. The
// same start without the flag still checkpoints.
#[tokio::test]
async fn a_prefix_refuses_a_child_start_turn() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation"])).await;
    let run = start(&app, "scope-child-turn").await;
    let task = claim(&app, "scope-worker").await;
    let child = |mode: Option<&str>| {
        let mut command = json!({"type":"start_child_workflow","workflow_type":"child","arguments":envelope(Payload::Array(vec![]))});
        if let Some(mode) = mode {
            command["await"] = json!(mode);
        }
        command
    };
    let (status, refused) = checkpoint(&app, &task,
        json!({"checkpoint_id":"turn","start_sequence":1,"commands":[child(Some("started"))]}), "1.20").await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("child_start_turn_not_at_checkpoint")), "{refused}");
    assert!(!history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await).contains(&"ChildWorkflowScheduled".to_owned()));
    let (status, receipt) = checkpoint(&app, &task,
        json!({"checkpoint_id":"turn","start_sequence":1,"commands":[child(Some("result"))]}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert!(history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await).contains(&"ChildWorkflowScheduled".to_owned()));
}

fn local_report() -> Value {
    json!({"type": "record_local_activity", "activity_type": "local.echo", "arguments": envelope(Payload::Array(vec![])),
        "result": envelope(Payload::Long(7)), "outcome": "completed",
        "attempts": [{"attempt_id": "w-1", "attempt_number": 1, "outcome": "completed", "duration_ms": 25}]})
}

async fn open_at(app: &Router, task: &Value, sequence: i64) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "sequence": sequence}), "1.20").await
}

/// Server #2101: `await localActivity(); await cancellationScope(...)`. The
/// report joins the scope's prefix, so the scope opens in the same task.
#[tokio::test]
async fn a_scope_opens_right_after_a_local_activity() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation", "local_activities"])).await;
    let run = start(&app, "local-then-scope").await;
    let task = claim(&app, "scope-worker").await;
    let block = &task["server_capabilities"]["cancellation_scopes"];
    assert!(block.is_null() || block["checkpoint_local_activities"] == true, "{block}");
    let fields = json!({"checkpoint_id": "local", "start_sequence": 1, "commands": [local_report()]});
    let (status, receipt) = checkpoint(&app, &task, fields.clone(), "1.20").await;
    assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(2)), "{receipt}");
    // Nothing waits for a finished local activity.
    assert_eq!(receipt["created_task_ids"], json!([]), "{receipt}");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert_eq!(recorded.iter().filter(|kind| *kind == "ActivityCompleted").count(), 1, "{recorded:?}");
    let (status, again) = checkpoint(&app, &task, fields, "1.20").await;
    assert_eq!((status, &again["duplicate"]), (StatusCode::OK, &json!(true)), "{again}");
    assert_eq!(history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await), recorded);

    let (status, opened) = open_at(&app, &task, 2).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
    let (status, finished) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(&task, json!([{"type": "start_timer", "delay_seconds": 60, "cancellation_scope_id": opened["scope_id"]}])),
        "1.20").await;
    assert_eq!((status, &finished["run_status"]), (StatusCode::OK, &json!("waiting")), "{finished}");
}

/// The local activity has run when a cancellation comes before its report. It
/// is recorded, and the workflow sees the cancellation at its next wait.
#[tokio::test]
async fn a_local_report_joins_the_prefix_of_a_run_being_cancelled() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation", "local_activities"])).await;
    let run = start(&app, "local-then-cancelled-scope").await;
    let task = claim(&app, "scope-worker").await;
    let (status, body) = request(&app, "POST", &format!("/api/workflows/{}/cancel", run["workflow_id"].as_str().unwrap()),
        json!({"cleanup_timeout_seconds": 60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, receipt) = checkpoint(&app, &task,
        json!({"checkpoint_id": "local", "start_sequence": 1, "commands": [local_report()]}), "1.20").await;
    assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(2)), "{receipt}");
    let (status, opened) = open_at(&app, &task, 2).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
}

/// A local activity that failed is finished work too: the workflow may catch
/// the failure and open a scope next.
#[tokio::test]
async fn a_scope_opens_after_a_failed_local_activity() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation", "local_activities"])).await;
    let run = start(&app, "failed-local-then-scope").await;
    let task = claim(&app, "scope-worker").await;
    let mut report = local_report();
    report.as_object_mut().unwrap().remove("result");
    report["outcome"] = json!("failed");
    report["message"] = json!("no");
    report["exception_type"] = json!("Refused");
    report["attempts"] = json!([{"attempt_id": "w-1", "attempt_number": 1, "outcome": "failed", "duration_ms": 25,
        "message": "no", "exception_type": "Refused"}]);
    let fields = json!({"checkpoint_id": "failed", "start_sequence": 1, "commands": [report]});
    let (status, receipt) = checkpoint(&app, &task, fields.clone(), "1.20").await;
    assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(2)), "{receipt}");
    let (status, again) = checkpoint(&app, &task, fields, "1.20").await;
    assert_eq!((status, &again["duplicate"]), (StatusCode::OK, &json!(true)), "{again}");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert_eq!(recorded.iter().filter(|kind| *kind == "ActivityFailed").count(), 1, "{recorded:?}");
    let (status, opened) = open_at(&app, &task, 2).await;
    assert_eq!((status, &opened["opened"]), (StatusCode::OK, &json!(true)), "{opened}");
}

/// Inside a scope as well: the local activity belongs to the outer scope, the
/// next one opens in it. A worker that dies after that finds both in history.
#[tokio::test]
async fn an_inner_scope_opens_after_a_local_activity_of_the_outer_one() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "scope-worker", json!(["cooperative_cancellation", "local_activities"])).await;
    let run = start(&app, "local-in-scope-then-scope").await;
    let task = claim(&app, "scope-worker").await;
    let (status, outer) = open_at(&app, &task, 1).await;
    assert_eq!((status, &outer["opened"]), (StatusCode::OK, &json!(true)), "{outer}");
    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id": "inner", "start_sequence": 2,
        "commands": [marker("before"), local_report()]}), "1.20").await;
    assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(4)), "{receipt}");
    let (status, inner) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", task["task_id"].as_str().unwrap()),
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "sequence": 4,
            "parent_scope_id": outer["scope_id"]}), "1.20").await;
    assert_eq!((status, &inner["opened"]), (StatusCode::OK, &json!(true)), "{inner}");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    let position = |kind: &str| recorded.iter().rposition(|event| event == kind).unwrap();
    assert!(position("ActivityCompleted") < position("CancellationScopeOpened"), "{recorded:?}");
}

/// Server #2259: the history that a receipt points to ends with the local
/// activities of its own checkpoint, also when they are its last commands.
#[cfg(debug_assertions)]
#[tokio::test]
async fn a_receipt_points_to_a_history_with_the_checkpoints_local_activities() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    register(&app, "local-worker", json!(["cooperative_cancellation", "local_activities"])).await;
    let run = start(&app, "local-prefix").await;
    let task = claim(&app, "local-worker").await;
    let local = |id: &str| json!({"type":"record_local_activity","activity_type":"local.echo","arguments":envelope(Payload::Array(vec![])),
        "result":envelope(Payload::Long(1)),"outcome":"completed","attempts":[{"attempt_id":id,"attempt_number":1,"outcome":"completed","duration_ms":1}]});
    for (id, sequence, commands, recorded) in [("one", 1, json!([marker("first"), local("a")]), 1), ("two", 3, json!([local("b"), local("c")]), 3),
        ("inside", 5, json!([local("d"), marker("last")]), 4)]
    {
        let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":id,"start_sequence":sequence,"commands":commands}), "1.20").await;
        assert_eq!((status, &receipt["checkpointed"]), (StatusCode::OK, &json!(true)), "{id}: {receipt}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(events_of(&history, "ActivityCompleted").len(), recorded, "{id}: {history}");
        let cut = &history.as_array().unwrap().last().unwrap()["sequence"];
        let (events, _, _) = snapshot_pages(&app, &task, receipt["history_refresh_page_token"].clone(), cut).await;
        assert_eq!(events.len(), history.as_array().unwrap().len(), "{id}");
        assert_eq!(events.last().unwrap()["sequence"], *cut, "{id}");
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}
