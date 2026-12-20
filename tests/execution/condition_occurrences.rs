use super::*;

fn condition(occurrence: Value) -> Value {
    json!({"type":"open_condition_wait","condition_key":"ready",
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64)),
        "condition_wait_occurrence_id":occurrence})
}

async fn register_signal_worker(app: &Router, worker: &str) {
    let response = request(
        app,
        "POST",
        "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"rust","supported_workflow_types":["echo"],
            "supported_activity_types":[],
            "workflow_command_contracts":{"echo":{"signals":["payload"],"signal_contracts":[{
                "name":"payload","parameters":[{"name":"args","position":0,"type":null,
                    "required":false,"variadic":true,"default_available":false,"default":null,"allows_null":true}]}]}}}),
    )
    .await;
    assert_eq!(response.0, StatusCode::CREATED, "{}", response.1);
}

fn occurrence_events(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == kind)
        .map(|event| event["payload"].clone()).collect()
}

async fn register_repeat_worker(app: &Router, worker: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"rust",
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"],
        "workflow_command_contracts":{"echo":{"signals":["payload"],
            "signal_contracts":[{"name":"payload","parameters":[]}]}}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["server_capabilities"]["condition_wait_idempotent_reopen"], true);
}

#[tokio::test]
async fn another_task_reopening_an_unresolved_occurrence_keeps_its_wait_and_deadline() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register_repeat_worker(&app, "occurrence-opener").await;
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["capabilities"]["condition_wait_idempotent_reopen"], true);
    let run = start(&app, "duplicate-open-run").await;
    let original = poll(&app, "occurrence-opener", "workflow").await;
    let mut open = condition(json!("rust:condition-wait:0"));
    open["timeout_seconds"] = json!(600);
    let (status, body) = finish_task(&app, &original, json!([
        open,
        {"type":"schedule_activity","activity_type":"activity-echo",
            "arguments":envelope(Payload::Array(vec![]))}
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let prefix = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let wait = occurrence_events(&prefix, "ConditionWaitOpened");
    let timer = occurrence_events(&prefix, "TimerScheduled");
    assert_eq!((wait.len(), timer.len()), (1, 1));

    // Activity completion creates another workflow task without satisfying
    // the condition. A fresh process must recognize its durable occurrence.
    let activity = poll(&app, "occurrence-opener", "activity").await;
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete",
        activity["task_id"].as_str().unwrap()), json!({
            "lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],
            "result":envelope(Payload::Long(7))
        })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(app);
    first.close().await;
    let cold = database.open().await.unwrap();
    let app = router(cold.clone());
    register_repeat_worker(&app, "occurrence-replayer").await;
    let next = poll(&app, "occurrence-replayer", "workflow").await;
    assert_ne!(next["task_id"], original["task_id"]);
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(occurrence_events(&before, "ConditionWaitSatisfied").is_empty());
    let mut duplicate = condition(json!("rust:condition-wait:0"));
    duplicate["timeout_seconds"] = json!(1);
    duplicate["condition_key"] = json!("changed-key");
    duplicate["condition_definition_fingerprint"] = json!("changed-fingerprint");
    let (status, body) = finish_task(&app, &next, json!([
        duplicate,
        {"type":"record_version_marker","change_id":"after-repeat","version":1,
            "min_supported":1,"max_supported":1}
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"], json!([]));
    let after = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(occurrence_events(&after, "ConditionWaitOpened"), wait);
    assert_eq!(occurrence_events(&after, "TimerScheduled"), timer);
    assert_eq!(after.as_array().unwrap().len(), before.as_array().unwrap().len() + 1);
    assert_eq!(occurrence_events(&after, "VersionMarkerRecorded")[0]["sequence"], 3);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='timer' AND status='ready'").await, 1);

    let (status, body) = request(&app, "POST", "/api/workflows/duplicate-open-run/signal/payload", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let resumed = poll(&app, "occurrence-replayer", "workflow").await;
    let (status, body) = finish_task(&app, &resumed, json!([
        {"type":"complete_workflow","result":envelope(Payload::Long(7))}
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["run_status"], "completed");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 0);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='timer' AND status='ready'").await, 0);
    cold.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_occurrence_is_idempotent_within_one_batch_without_combining_other_occurrences() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "batch-occurrences", json!(["echo"]), json!([])).await;
    let run = start(&app, "batch-occurrences").await;
    let task = poll(&app, "batch-occurrences", "workflow").await;
    let first = condition(json!("one"));
    let (status, body) = finish_task(&app, &task, json!([
        first.clone(), first, condition(json!("two"))
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let waits = occurrence_events(&history, "ConditionWaitOpened");
    assert_eq!(waits.len(), 2);
    assert_eq!((waits[0]["sequence"].clone(), waits[1]["sequence"].clone()), (json!(1), json!(2)));
    assert_eq!((waits[0]["condition_wait_occurrence_id"].clone(), waits[1]["condition_wait_occurrence_id"].clone()),
        (json!("one"), json!("two")));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn repeated_legacy_opens_without_an_occurrence_keep_distinct_waits_and_timers() {
    for occurrence in [None, Some(Value::Null), Some(json!(""))] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app, "legacy-opens", json!(["echo"]), json!([])).await;
        let run = start(&app, "legacy-opens").await;
        let task = poll(&app, "legacy-opens", "workflow").await;
        let mut command = condition(occurrence.clone().unwrap_or(Value::Null));
        if occurrence.is_none() {
            command.as_object_mut().unwrap().remove("condition_wait_occurrence_id");
        }
        command["timeout_seconds"] = json!(600);
        let (status, body) = finish_task(&app, &task, json!([command.clone(), command])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(occurrence_events(&history, "ConditionWaitOpened").len(), 2);
        assert_eq!(occurrence_events(&history, "TimerScheduled").len(), 2);
        assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 2);
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn an_occurrence_whose_timeout_fired_can_open_a_new_physical_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "expired-occurrence", json!(["echo"]), json!([])).await;
    let run = start(&app, "expired-occurrence").await;
    let task = poll(&app, "expired-occurrence", "workflow").await;
    let mut command = condition(json!("same"));
    command["timeout_seconds"] = json!(0);
    let (status, body) = finish_task(&app, &task, json!([command.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let next = poll(&app, "expired-occurrence", "workflow").await;
    assert!(!next.is_null());
    command["timeout_seconds"] = json!(600);
    let (status, body) = finish_task(&app, &next, json!([command])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let waits = occurrence_events(&history, "ConditionWaitOpened");
    assert_eq!(waits.len(), 2);
    assert_ne!(waits[0]["condition_wait_id"], waits[1]["condition_wait_id"]);
    assert_eq!(occurrence_events(&history, "TimerFired").len(), 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn authored_occurrences_survive_restart_and_completion_fences() {
    let database = TestDatabase::new().await;
    let first = database.open().await.unwrap();
    let app = router(first.clone());
    register_signal_worker(&app, "occurrence-original").await;
    let started = start(&app, "occurrence-original-run").await;
    let initial = poll(&app, "occurrence-original", "workflow").await;
    let first_wait = json!([condition(json!("rust:condition-wait:0"))]);
    assert_eq!(
        finish_task(&app, &initial, first_wait.clone()).await.0,
        StatusCode::OK
    );
    let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(prefix.as_array().unwrap().len(), 3);
    assert_eq!(
        prefix[2]["payload"]["condition_wait_occurrence_id"],
        "rust:condition-wait:0"
    );
    assert_eq!(
        finish_task(&app, &initial, first_wait).await.1["recorded"],
        false
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        prefix
    );
    drop(app);
    first.close().await;

    let second = database.open().await.unwrap();
    let app = router(second.clone());
    register_signal_worker(&app, "occurrence-resumed").await;
    let path = format!(
        "/api/workflows/{}/signal/payload",
        started["workflow_id"].as_str().unwrap()
    );
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(9007199254740993)]))});
    let first_signal = request(&app, "POST", &path, input.clone()).await;
    assert_eq!(first_signal.0, StatusCode::ACCEPTED, "{}", first_signal.1);
    let resumed = poll(&app, "occurrence-resumed", "workflow").await;
    assert_eq!(
        resumed["history_events"][2]["payload"],
        prefix[2]["payload"]
    );
    let second_wait = json!([condition(json!("rust:condition-wait:1"))]);
    let mut stale = completion(&resumed, second_wait.clone());
    stale["lease_owner"] = json!("occurrence-original");
    let completion_path = format!(
        "/api/worker/workflow-tasks/{}/complete",
        resumed["task_id"].as_str().unwrap()
    );
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(
        request(&app, "POST", &completion_path, stale).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        run_history(&app, &started["workflow_id"], &started["run_id"]).await,
        before
    );
    assert_eq!(
        finish_task(&app, &resumed, second_wait.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        finish_task(&app, &resumed, second_wait).await.1["recorded"],
        false
    );
    let middle = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(middle.as_array().unwrap().len(), 8);
    assert_eq!(
        middle[6]["payload"]["condition_wait_occurrence_id"],
        "rust:condition-wait:0"
    );
    assert_eq!(
        middle[6]["payload"]["condition_wait_id"],
        prefix[2]["payload"]["condition_wait_id"]
    );
    assert_eq!(
        middle[7]["payload"]["condition_wait_occurrence_id"],
        "rust:condition-wait:1"
    );
    drop(app);
    second.close().await;

    let third = database.open().await.unwrap();
    let app = router(third.clone());
    register_signal_worker(&app, "occurrence-replacement").await;
    let second_signal = request(&app, "POST", &path, input).await;
    assert_eq!(second_signal.0, StatusCode::ACCEPTED, "{}", second_signal.1);
    let replacement = poll(&app, "occurrence-replacement", "workflow").await;
    assert_eq!(
        replacement["history_events"][2]["payload"],
        prefix[2]["payload"]
    );
    assert_eq!(
        replacement["history_events"][6]["payload"],
        middle[6]["payload"]
    );
    assert_eq!(
        replacement["history_events"][7]["payload"],
        middle[7]["payload"]
    );
    let result = envelope(Payload::Long(9007199254740993));
    let commands = json!([{"type":"complete_workflow","result":result}]);
    assert_eq!(
        finish_task(&app, &replacement, commands.clone()).await.0,
        StatusCode::OK
    );
    assert_eq!(
        finish_task(&app, &replacement, commands).await.1["recorded"],
        false
    );
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(
        &history.as_array().unwrap()[..8],
        middle.as_array().unwrap().as_slice()
    );
    assert_eq!(
        history
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["event_type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "StartAccepted",
            "WorkflowStarted",
            "ConditionWaitOpened",
            "SignalReceived",
            "MessageCursorAdvanced",
            "SignalApplied",
            "ConditionWaitSatisfied",
            "ConditionWaitOpened",
            "SignalReceived",
            "MessageCursorAdvanced",
            "SignalApplied",
            "ConditionWaitSatisfied",
            "WorkflowCompleted"
        ]
    );
    assert_eq!(
        history[11]["payload"]["condition_wait_occurrence_id"],
        "rust:condition-wait:1"
    );
    assert_eq!(
        history[11]["payload"]["condition_wait_id"],
        middle[7]["payload"]["condition_wait_id"]
    );
    assert_eq!(history[12]["payload"]["output"], result);
    third.close().await;
    database.remove().await;
}

#[tokio::test]
async fn optional_occurrences_match_php_and_invalid_types_leave_the_attempt_usable() {
    // PHP omits absent/null/empty occurrences and keeps authored strings without
    // imposing the unrelated durable-ID length limit on this history metadata.
    for occurrence in [
        None,
        Some(Value::Null),
        Some(json!("")),
        Some(json!("λ".repeat(300))),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register(&app, "occurrence-validation", json!(["echo"]), json!([])).await;
        let started = start(&app, "occurrence-validation-run").await;
        let task = poll(&app, "occurrence-validation", "workflow").await;
        let prefix = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        for invalid in [json!(7), json!(true), json!([]), json!({})] {
            assert_eq!(
                published_schemas::refusing(
                    "condition wait occurrence id not a string",
                    finish_task(&app, &task, json!([condition(invalid)]))
                )
                .await
                .0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
            assert_eq!(
                run_history(&app, &started["workflow_id"], &started["run_id"]).await,
                prefix
            );
        }
        let mut command = condition(occurrence.clone().unwrap_or(Value::Null));
        if occurrence.is_none() {
            command
                .as_object_mut()
                .unwrap()
                .remove("condition_wait_occurrence_id");
        }
        assert_eq!(
            finish_task(&app, &task, json!([command])).await.0,
            StatusCode::OK
        );
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let recorded = history[2]["payload"].get("condition_wait_occurrence_id");
        if occurrence
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        {
            assert_eq!(recorded, occurrence.as_ref());
        } else {
            assert!(recorded.is_none());
        }
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn variadic_signal_arguments_preserve_values_and_refuse_invalid_tails() {
    let tail = |position: usize, kind: Value, nullable: bool| {
        json!({"name":"args","position":position,"type":kind,"required":false,
            "variadic":true,"default_available":false,"default":null,"allows_null":nullable})
    };
    let prefix = json!({"name":"label","position":0,"type":"string","required":true,
        "variadic":false,"default_available":false,"allows_null":false});
    let label = Payload::String("prefix λ".into());
    let map = Payload::Map(std::collections::BTreeMap::from([(
        "message".into(),
        Payload::String("variadic λ".into()),
    )]));
    for (parameters, accepted, rejected, reason) in [
        (
            json!([tail(0, Value::Null, true)]),
            vec![
                vec![],
                vec![Payload::Null, Payload::Long(9007199254740993), map.clone()],
            ],
            vec![],
            "invalid_signal_arguments",
        ),
        (
            json!([prefix.clone(), tail(1, json!("int"), false)]),
            vec![
                vec![label.clone()],
                vec![
                    label.clone(),
                    Payload::Long(9007199254740993),
                    Payload::Long(-9),
                ],
            ],
            vec![
                vec![],
                vec![Payload::Long(1)],
                vec![label.clone(), Payload::Null],
                vec![label.clone(), Payload::Boolean(true)],
                vec![
                    label.clone(),
                    Payload::Long(1),
                    Payload::String("wrong tail".into()),
                ],
            ],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, json!("float"), false)]),
            vec![
                vec![],
                vec![Payload::Long(9007199254740993), Payload::Double(1.25)],
            ],
            vec![
                vec![Payload::Null],
                vec![Payload::Boolean(false)],
                vec![Payload::String("1.25".into())],
            ],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, Value::Null, false)]),
            vec![vec![map]],
            vec![vec![Payload::Null], vec![label.clone(), Payload::Null]],
            "invalid_signal_arguments",
        ),
        (
            json!([tail(0, Value::Null, true), prefix]),
            vec![],
            vec![vec![], vec![Payload::Long(1)]],
            "unsupported_signal_contract",
        ),
    ] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let registered = request(
            &app,
            "POST",
            "/api/worker/register",
            json!({"worker_id":"variadic-worker","runtime":"rust","task_queue":"test",
                "supported_workflow_types":["echo"],"supported_activity_types":[],
                "workflow_command_contracts":{"echo":{"signals":["payload"],
                    "signal_contracts":[{"name":"payload","parameters":parameters}]}}}),
        )
        .await;
        assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
        let started = start(&app, "variadic-signal-run").await;
        // Keep the original workflow task leased: accepted signals are buffered,
        // while refused argument lists must add no command/history mutation.
        let _task = poll(&app, "variadic-worker", "workflow").await;
        let path = "/api/workflows/variadic-signal-run/signal/payload";
        for values in rejected {
            let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let response = request(
                &app,
                "POST",
                path,
                json!({"input":envelope(Payload::Array(values))}),
            )
            .await;
            assert_eq!(
                response.0,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{}",
                response.1
            );
            assert_eq!(response.1["reason"], reason);
            assert_eq!(
                run_history(&app, &started["workflow_id"], &started["run_id"]).await,
                before
            );
        }
        for values in accepted {
            let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let expected = Payload::Array(values);
            let response = request(
                &app,
                "POST",
                path,
                json!({"input":envelope(expected.clone())}),
            )
            .await;
            assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
            let after = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            let events = after.as_array().unwrap();
            assert_eq!(events.len(), before.as_array().unwrap().len() + 1);
            assert_eq!(
                &events[..events.len() - 1],
                before.as_array().unwrap().as_slice()
            );
            let event = events.last().unwrap();
            assert_eq!(event["event_type"], "SignalReceived");
            assert_eq!(
                event["payload"]["workflow_command_id"],
                response.1["command_id"]
            );
            assert_eq!(
                ValueCodec::new()
                    .unwrap()
                    .decode(event["payload"]["arguments"]["blob"].as_str().unwrap())
                    .unwrap(),
                expected
            );
        }
        runtime.close().await;
        database.remove().await;
    }
}

async fn register_clock_worker(app: &Router, worker_id: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":worker_id, "task_queue":"test", "runtime":"rust",
        "supported_workflow_types":["echo"], "supported_activity_types":["activity-echo"],
        "capabilities":["condition_wait_resolution_clock"],
        "workflow_command_contracts":{"echo":{"signals":["payload"],
            "signal_contracts":[{"name":"payload","parameters":[]}]}}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn confirmation_only_signal_and_activity_tasks_resume_the_settled_condition() {
    const CLOCK: &str = "condition_wait_resolution_clock";
    const CONFIRMED: &str = "condition_wait_resolution_clock_wait_id";
    for mode in ["signal-completion", "signal-waiting-report", "activity-completion"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register_clock_worker(&app, "clock-confirmer").await;
        let run = start(&app, "confirm-only").await;
        let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);
        let first = poll(&app, "clock-confirmer", "workflow").await;
        let mut open = condition(json!("clocked:0"));
        open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
        open["timeout_seconds"] = json!(600);
        let mut commands = vec![open.clone()];
        if mode == "activity-completion" {
            commands.push(json!({"type":"schedule_activity","activity_type":"activity-echo",
                "arguments":envelope(Payload::Array(vec![]))}));
        }
        let (status, result) = finish_task(&app, &first, json!(commands)).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let history = run_history(&app, workflow, run_id).await;
        let wait = occurrence_events(&history, "ConditionWaitOpened");
        let timer = occurrence_events(&history, "TimerScheduled");
        let wait_id = &wait[0]["condition_wait_id"];
        assert_eq!(timer[0]["timer_kind"], "condition_timeout", "{history}");

        if mode == "activity-completion" {
            let activity = poll(&app, "clock-confirmer", "activity").await;
            let (status, result) = request(&app, "POST", &format!(
                "/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap(),
            ), json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],
                "result":envelope(Payload::Long(1))})).await;
            assert_eq!(status, StatusCode::OK, "{result}");
        } else {
            let (status, result) = request(
                &app, "POST", "/api/workflows/confirm-only/signal/payload", json!([]),
            ).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{result}");
        }
        let resumed = poll(&app, "clock-confirmer", "workflow").await;
        let expected_clock = resumed.get(CLOCK);
        assert_eq!(expected_clock.is_some(), mode != "activity-completion", "{resumed}");
        if expected_clock.is_some() {
            assert_eq!(&resumed[CONFIRMED], wait_id);
        }
        if mode == "activity-completion" {
            let path = format!("/api/worker/workflow-tasks/{}/complete", resumed["task_id"].as_str().unwrap());
            let before = run_history(&app, workflow, run_id).await;
            for (reported_wait, commands) in [(json!("unknown-wait"), json!([])), (wait_id.clone(), json!([open]))] {
                let mut body = completion(&resumed, commands);
                body[CONFIRMED] = reported_wait;
                let (status, result) = request(&app, "POST", &path, body).await;
                assert_eq!(status, StatusCode::CONFLICT, "{result}");
                assert_eq!(result["reason"], "condition_wait_resolution_clock_wait_mismatch");
                assert_eq!(run_history(&app, workflow, run_id).await, before);
            }
        }
        let (endpoint, mut body) = if mode == "signal-waiting-report" {
            ("fail", json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
                "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Replay the confirmed condition."}}))
        } else {
            ("complete", completion(&resumed, json!([])))
        };
        body[CONFIRMED] = wait_id.clone();
        let path = format!("/api/worker/workflow-tasks/{}/{endpoint}", resumed["task_id"].as_str().unwrap());
        let (status, result) = request(&app, "POST", &path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {result}");
        let next = if endpoint == "fail" {
            &result["next_task_id"]
        } else {
            assert_eq!(result["created_task_ids"].as_array().unwrap().len(), 1, "{mode}: {result}");
            &result["created_task_ids"][0]
        };
        let history = run_history(&app, workflow, run_id).await;
        let settled = occurrence_events(&history, "ConditionWaitSatisfied");
        assert_eq!(settled.len(), 1, "{mode}: {history}");
        assert_eq!(&settled[0]["condition_wait_id"], wait_id);
        assert_eq!(settled[0].get(CLOCK), expected_clock);
        let cancelled = occurrence_events(&history, "TimerCancelled");
        assert_eq!(cancelled.len(), 1, "{history}");
        assert_eq!(cancelled[0]["timer_id"], timer[0]["timer_id"]);

        runtime.close().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        if endpoint == "complete" {
            let (status, receipt) = request(&app, "POST", &path, body).await;
            assert_eq!(status, StatusCode::OK, "{mode}: {receipt}");
            assert_eq!(receipt["recorded"], false, "{mode}: {receipt}");
            assert_eq!(receipt["created_task_ids"], json!([next]), "{mode}: {receipt}");
            assert_eq!(run_history(&app, workflow, run_id).await, history);
        }
        let replay = poll(&app, "clock-confirmer", "workflow").await;
        assert_eq!(&replay["task_id"], next, "{mode}: {result}");
        assert_eq!(occurrence_events(&replay["history_events"], "ConditionWaitSatisfied"), settled);
        assert!(poll(&app, "clock-confirmer", "workflow").await.is_null(), "{mode} scheduled a duplicate replay");
        let (status, result) = finish_task(&app, &replay, json!([
            {"type":"complete_workflow","result":envelope(Payload::Long(1))}
        ])).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {result}");
        assert_eq!(result["run_status"], "completed");
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn a_non_signal_confirmation_refuses_a_timed_out_marked_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_clock_worker(&app, "timeout-confirmer").await;
    let run = start(&app, "timeout-confirmation").await;
    let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);
    let first = poll(&app, "timeout-confirmer", "workflow").await;
    let mut open = condition(json!("clocked:0"));
    open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    open["timeout_seconds"] = json!(0);
    let (status, result) = finish_task(&app, &first, json!([open])).await;
    assert_eq!(status, StatusCode::OK, "{result}");

    let resumed = poll(&app, "timeout-confirmer", "workflow").await;
    let before = run_history(&app, workflow, run_id).await;
    let waits = occurrence_events(&before, "ConditionWaitOpened");
    let fired = occurrence_events(&before, "TimerFired");
    assert_eq!(fired.len(), 1, "{before}");
    assert_eq!(fired[0]["condition_wait_id"], waits[0]["condition_wait_id"]);
    assert!(resumed.get("condition_wait_resolution_clock").is_none());
    let commands = json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}]);
    let mut body = completion(&resumed, commands.clone());
    body["condition_wait_resolution_clock_wait_id"] = waits[0]["condition_wait_id"].clone();
    let (status, result) = request(&app, "POST", &format!(
        "/api/worker/workflow-tasks/{}/complete", resumed["task_id"].as_str().unwrap(),
    ), body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert_eq!(result["reason"], "condition_wait_resolution_clock_wait_mismatch");
    assert_eq!(run_history(&app, workflow, run_id).await, before);

    let (status, result) = finish_task(&app, &resumed, commands).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["run_status"], "completed");
    let history = run_history(&app, workflow, run_id).await;
    assert!(occurrence_events(&history, "ConditionWaitSatisfied").is_empty());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn two_open_marked_waits_allow_exact_confirmation_without_offering_a_clock() {
    const CLOCK: &str = "condition_wait_resolution_clock";
    const CONFIRMED: &str = "condition_wait_resolution_clock_wait_id";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_clock_worker(&app, "two-marked-waits").await;
    let run = start(&app, "two-marked-waits").await;
    let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);
    let first = poll(&app, "two-marked-waits", "workflow").await;
    let mut open_first = condition(json!("clocked:0"));
    open_first["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    let mut open_second = open_first.clone();
    open_second["condition_wait_occurrence_id"] = json!("clocked:1");
    open_second["timeout_seconds"] = json!(60);
    let (status, result) = finish_task(&app, &first, json!([open_first, open_second])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let initial = run_history(&app, workflow, run_id).await;
    let openings = occurrence_events(&initial, "ConditionWaitOpened");
    assert_eq!(openings.len(), 2, "{initial}");

    let send = async || {
        let (status, result) = request(
            &app, "POST", "/api/workflows/two-marked-waits/signal/payload", json!([]),
        ).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{result}");
        let task = poll(&app, "two-marked-waits", "workflow").await;
        assert!(task.get(CLOCK).is_none(), "{task}");
        assert!(task.get(CONFIRMED).is_none(), "{task}");
        task
    };
    let first_signal = send().await;
    let pin = json!({"type":"record_version_marker","change_id":"applied-signal-view","version":1,
        "min_supported":1,"max_supported":1});
    let (status, result) = finish_task(&app, &first_signal, json!([pin.clone()])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert_eq!(result["reason"], "condition_wait_resolution_clock_confirmation_required");
    let (status, result) = finish_task(&app, &first_signal, json!([open_second.clone(), open_second.clone(), pin.clone()])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert_eq!(result["reason"], "condition_wait_resolution_clock_confirmation_required");
    let before_reopen = run_history(&app, workflow, run_id).await;
    for (field, value) in [("timeout_seconds", json!(61)), ("timeout_seconds", Value::Null),
        ("condition_key", json!("different")), ("condition_definition_fingerprint", json!("different"))] {
        let mut invalid = open_second.clone();
        invalid[field] = value;
        let (status, result) = finish_task(&app, &first_signal, json!([invalid])).await;
        assert_eq!(status, StatusCode::CONFLICT, "{result}");
        assert_eq!(result["reason"], "condition_wait_resolution_clock_wait_mismatch");
        assert_eq!(run_history(&app, workflow, run_id).await, before_reopen);
    }
    open_second["timeout_seconds"] = json!(45);
    let (status, result) = finish_task(&app, &first_signal, json!([open_second, pin])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let after_reopen = run_history(&app, workflow, run_id).await;
    assert_eq!(occurrence_events(&after_reopen, "ConditionWaitOpened"), openings);
    assert_eq!(occurrence_events(&after_reopen, "TimerScheduled"), occurrence_events(&initial, "TimerScheduled"));
    assert!(occurrence_events(&after_reopen, "ConditionWaitSatisfied").is_empty());
    assert_eq!(occurrence_events(&after_reopen, "VersionMarkerRecorded").len(), 1);

    let second_signal = send().await;
    let confirm_first = &openings[0]["condition_wait_id"];
    let mut body = completion(&second_signal, json!([]));
    body[CONFIRMED] = confirm_first.clone();
    let (status, result) = request(&app, "POST", &format!(
        "/api/worker/workflow-tasks/{}/complete", second_signal["task_id"].as_str().unwrap(),
    ), body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow, run_id).await;
    let settled = occurrence_events(&history, "ConditionWaitSatisfied");
    assert_eq!(settled.len(), 1, "{history}");
    assert_eq!(&settled[0]["condition_wait_id"], confirm_first);
    assert!(settled[0].get(CLOCK).is_none());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_fired_marked_wait_leaves_a_candidate_for_the_only_advanceable_wait() {
    const CLOCK: &str = "condition_wait_resolution_clock";
    const CONFIRMED: &str = "condition_wait_resolution_clock_wait_id";
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_clock_worker(&app, "mixed-clock-waits").await;
    let run = start(&app, "mixed-clock-waits").await;
    let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);
    let first = poll(&app, "mixed-clock-waits", "workflow").await;
    let mut live = condition(json!("clocked:live"));
    live["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    let mut expires = live.clone();
    expires["condition_wait_occurrence_id"] = json!("clocked:expired");
    expires["timeout_seconds"] = json!(0);
    let (status, result) = finish_task(&app, &first, json!([expires, live.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{result}");

    let timer_task = poll(&app, "mixed-clock-waits", "workflow").await;
    let before = run_history(&app, workflow, run_id).await;
    let openings = occurrence_events(&before, "ConditionWaitOpened");
    let fired = occurrence_events(&before, "TimerFired");
    assert_eq!(openings.len(), 2, "{before}");
    assert_eq!(fired.len(), 1, "{before}");
    assert_eq!(fired[0]["condition_wait_id"], openings[0]["condition_wait_id"]);
    let mut timed_reopen = live.clone();
    timed_reopen["timeout_seconds"] = json!(1);
    let (status, result) = finish_task(&app, &timer_task, json!([timed_reopen])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{result}");
    assert_eq!(result["reason"], "condition_wait_resolution_clock_wait_mismatch");
    assert_eq!(run_history(&app, workflow, run_id).await, before);
    let (status, result) = finish_task(&app, &timer_task, json!([live])).await;
    assert_eq!(status, StatusCode::OK, "{result}");

    let (status, result) = request(&app, "POST", "/api/workflows/mixed-clock-waits/signal/payload", json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{result}");
    let signal = poll(&app, "mixed-clock-waits", "workflow").await;
    let wait_id = &openings[1]["condition_wait_id"];
    assert_eq!(&signal[CONFIRMED], wait_id, "{signal}");
    assert!(signal[CLOCK].is_object(), "{signal}");
    let mut body = completion(&signal, json!([]));
    body[CONFIRMED] = wait_id.clone();
    let (status, result) = request(&app, "POST", &format!(
        "/api/worker/workflow-tasks/{}/complete", signal["task_id"].as_str().unwrap(),
    ), body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow, run_id).await;
    let satisfied = occurrence_events(&history, "ConditionWaitSatisfied");
    assert_eq!(satisfied.len(), 1, "{history}");
    assert_eq!(&satisfied[0]["condition_wait_id"], wait_id);
    assert_eq!(satisfied[0][CLOCK], signal[CLOCK]);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_marked_condition_records_only_the_confirmed_clock_after_worker_replacement() {
    for candidate in ["kept", "removed", "stale", "unknown-schema", "malformed"] {
        confirm_after_replacement(candidate).await;
    }
}

async fn confirm_after_replacement(candidate: &str) {
    let expected_candidate = candidate == "kept";
    const CLOCK: &str = "condition_wait_resolution_clock";
    const CONFIRMATION: &str = "condition_wait_resolution_clock_wait_id";

    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "legacy-clock", json!(["echo"]), json!([])).await;
    register_clock_worker(&app, "clock-author").await;
    register_clock_worker(&app, "clock-replacement").await;
    let run = start(&app, "condition-clock").await;
    let workflow = &run["workflow_id"];
    let run_id = &run["run_id"];
    let first = poll(&app, "clock-author", "workflow").await;
    assert_eq!(first["condition_wait_resolution_clock_authoring"], true);
    assert!(first.get(CLOCK).is_none());

    let mut open = condition(json!("clocked:0"));
    open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    let (status, result) = finish_task(&app, &first, json!([open.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{result}");

    let wake = async || {
        let (status, result) = request(
            &app, "POST", "/api/workflows/condition-clock/signal/payload", json!([]),
        ).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{result}");
    };
    wake().await;
    assert_eq!(poll(&app, "legacy-clock", "workflow").await, Value::Null);
    let unsatisfied = poll(&app, "clock-author", "workflow").await;
    assert!(unsatisfied[CLOCK]["resolved_at"].is_string(), "{unsatisfied}");
    let (status, result) = finish_task(&app, &unsatisfied, json!([open.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow, run_id).await;
    assert!(occurrence_events(&history, "ConditionWaitSatisfied").is_empty());
    let opened = occurrence_events(&history, "ConditionWaitOpened");
    assert_eq!(opened.len(), 1);
    let wait_id = &opened[0]["condition_wait_id"];

    wake().await;
    if !expected_candidate {
        // Upgraded or repaired tasks can lack a candidate. A candidate from
        // before the observed opening also cannot authorize a clock read,
        // nor can a malformed or unknown-version one.
        let (field, value) = match candidate {
            "stale" => ("resolved_at", "2000-01-01T00:00:00.000000Z"),
            "unknown-schema" => ("schema", "durable-workflow.condition-wait-resolution-clock/v2"),
            "malformed" => ("resolved_at", "2026-13-01T00:00:00Z"),
            _ => ("", ""),
        };
        let expression = match (&database, field) {
            (TestDatabase::Postgres { .. }, "") =>
                "(payload::jsonb-'condition_wait_resolution_clock')::json".to_owned(),
            (TestDatabase::Postgres { .. }, field) =>
                format!("jsonb_set(payload::jsonb,'{{condition_wait_resolution_clock,{field}}}',to_jsonb('{value}'::text))::json"),
            (_, "") => "JSON_REMOVE(payload,'$.condition_wait_resolution_clock')".to_owned(),
            (_, field) => format!("JSON_SET(payload,'$.condition_wait_resolution_clock.{field}','{value}')"),
        };
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_tasks SET payload={expression} WHERE task_type='workflow' AND status='ready'"
        ))).await;
    }
    let poll_body = json!({"worker_id":"clock-author","task_queue":"test","timeout_seconds":0,
        "poll_request_id":"condition-clock-request"});
    let (status, original) = request(&app, "POST", "/api/worker/workflow-tasks/poll", poll_body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{original}");
    let (status, repeated) = request(&app, "POST", "/api/worker/workflow-tasks/poll", poll_body).await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    let original = &original["task"];
    assert_eq!(repeated["task"][CLOCK], original[CLOCK]);
    assert_eq!(repeated["task"]["workflow_task_attempt"], original["workflow_task_attempt"]);

    database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE lease_owner='clock-author' AND status='leased'").await;
    assert_eq!(poll(&app, "legacy-clock", "workflow").await, Value::Null);
    let replacement = poll(&app, "clock-replacement", "workflow").await;
    assert_eq!(replacement["task_id"], original["task_id"]);
    assert_ne!(replacement["workflow_task_attempt"], original["workflow_task_attempt"]);
    let instant = replacement.get(CLOCK);
    assert_eq!(instant, original.get(CLOCK));
    assert_eq!(instant.is_some(), expected_candidate, "{candidate}: {replacement}");
    if let Some(instant) = instant {
        assert_eq!(instant["schema"], "durable-workflow.condition-wait-resolution-clock/v1");
        assert_eq!(&replacement[CONFIRMATION], wait_id);
    } else {
        assert!(replacement.get(CONFIRMATION).is_none());
    }

    let path = format!("/api/worker/workflow-tasks/{}/complete", replacement["task_id"].as_str().unwrap());
    let finish = json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]);
    for (confirmed, commands) in [(json!("wrong-wait"), finish.clone()), (wait_id.clone(), json!([open]))] {
        let mut invalid = completion(&replacement, commands);
        invalid[CONFIRMATION] = confirmed;
        let (status, refusal) = request(&app, "POST", &path, invalid).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert_eq!(refusal["reason"], "condition_wait_resolution_clock_wait_mismatch");
    }
    for commands in [finish.clone(), json!([{"type":"start_timer","delay_seconds":5}])] {
        let (status, refusal) = request(&app, "POST", &path, completion(&replacement, commands)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refusal}");
        assert_eq!(refusal["reason"], "condition_wait_resolution_clock_confirmation_required");
    }

    let mut confirmed = completion(&replacement, finish);
    confirmed[CONFIRMATION] = wait_id.clone();
    let (status, result) = request(&app, "POST", &path, confirmed).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow, run_id).await;
    let satisfied = occurrence_events(&history, "ConditionWaitSatisfied");
    assert_eq!(satisfied.len(), 1);
    assert_eq!(satisfied[0].get(CLOCK), instant, "{candidate}");
    let (status, exported) = request(&app, "GET", &format!(
        "/api/workflows/condition-clock/runs/{}/history/export", run_id.as_str().unwrap(),
    ), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let exported = exported["history_events"].as_array().unwrap().iter()
        .find(|event| event["type"] == "ConditionWaitSatisfied").unwrap();
    assert_eq!(exported["payload"].get(CLOCK), instant);

    runtime.close().await;
    database.remove().await;
}

/// A signal-resumed task without the exact confirmation records no
/// satisfaction. It can still close the run with `fail_workflow` (a throwing
/// signal handler or a cancellation delivered at the wait); the open wait and
/// its timeout close with the run. Successful closure, continue-as-new and
/// advancing work stay refused.
#[tokio::test]
async fn an_unconfirmed_marked_wake_can_fail_the_run_but_not_advance_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_clock_worker(&app, "clock-failure").await;
    let run = start(&app, "condition-clock-failure").await;
    let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);
    let first = poll(&app, "clock-failure", "workflow").await;
    let mut open = condition(json!("clocked:0"));
    open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    open["timeout_seconds"] = json!(600);
    let (status, result) = finish_task(&app, &first, json!([open])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow, run_id).await;
    let timers = occurrence_events(&history, "TimerScheduled");
    assert_eq!(timers.len(), 1, "{history}");
    assert_eq!(timers[0]["timer_kind"], "condition_timeout");

    let (status, result) = request(
        &app, "POST", "/api/workflows/condition-clock-failure/signal/payload", json!([]),
    ).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{result}");
    let wake = poll(&app, "clock-failure", "workflow").await;
    assert!(wake["condition_wait_resolution_clock"]["resolved_at"].is_string(), "{wake}");
    let path = format!("/api/worker/workflow-tasks/{}/complete", wake["task_id"].as_str().unwrap());
    let fail = json!({"type":"fail_workflow","message":"signal handler threw"});
    for commands in [
        json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}]),
        json!([{"type":"continue_as_new"}]),
        json!([{"type":"start_timer","delay_seconds":5}]),
        json!([{"type":"start_timer","delay_seconds":5}, fail.clone()]),
        json!([condition(json!("clocked:1"))]),
    ] {
        let (status, refusal) = request(&app, "POST", &path, completion(&wake, commands.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT, "{commands}: {refusal}");
        assert_eq!(refusal["reason"], "condition_wait_resolution_clock_confirmation_required", "{commands}");
    }

    let (status, result) = request(&app, "POST", &path, completion(&wake, json!([fail]))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["run_status"], "failed", "{result}");
    let history = run_history(&app, workflow, run_id).await;
    assert!(occurrence_events(&history, "ConditionWaitSatisfied").is_empty(), "{history}");
    assert_eq!(occurrence_events(&history, "SignalApplied").len(), 1, "{history}");
    let cancelled = occurrence_events(&history, "TimerCancelled");
    assert_eq!(cancelled.len(), 1, "{history}");
    assert_eq!(cancelled[0]["timer_id"], timers[0]["timer_id"]);
    assert_eq!(occurrence_events(&history, "WorkflowFailed").len(), 1, "{history}");
    let (status, described) = request(&app, "GET", "/api/workflows/condition-clock-failure", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!(described["status"], "failed", "{described}");
    assert!(described["wait_kind"].is_null(), "{described}");
    assert_eq!(poll(&app, "clock-failure", "workflow").await, Value::Null);

    runtime.close().await;
    database.remove().await;
}
