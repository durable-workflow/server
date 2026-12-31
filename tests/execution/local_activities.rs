use super::*;

// `record_local_activity` as published Server 2.11.1 records it (the
// record-local-activity parity fixture holds the PHP recordings).

const EMPTY: &str = "wwHioz3/VYAiNwwA";
const DONE: &str = "wwHioz3/VYAiNwoIZG9uZQ==";

async fn local_worker(app: &Router, worker: &str, capabilities: Value) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker,
        "task_queue": "test", "runtime": "python", "supported_workflow_types": ["echo"], "supported_activity_types": [],
        "capabilities": capabilities}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn complete(app: &Router, task: &Value, commands: Value, protocol: &str) -> (StatusCode, Value) {
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    request_protocol(app, "POST", &path, completion(task, commands), protocol).await
}

fn record(fields: Value) -> Value {
    let mut command = json!({"type": "record_local_activity", "activity_type": "local.echo",
        "arguments": {"codec": "avro", "blob": EMPTY}, "result": {"codec": "avro", "blob": DONE}, "outcome": "completed",
        "attempts": [{"attempt_id": "w-1", "attempt_number": 1, "outcome": "completed", "duration_ms": 25}]});
    for (key, value) in fields.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

fn wait() -> Value {
    json!({"type": "open_signal_wait", "signal_name": "resume"})
}

fn instant(value: &Value) -> chrono::DateTime<chrono::FixedOffset> {
    chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap_or_else(|| panic!("a time: {value}"))).unwrap()
}

#[tokio::test]
async fn advertised_contract_and_capability_gates() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, cluster) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cluster}");
    let capabilities = &cluster["worker_protocol"]["server_capabilities"];
    assert_eq!(capabilities["local_activities"]["supported"], true);
    assert_eq!(capabilities["local_activities"]["command"]["failure_details"],
        json!({"version": 1, "max_envelope_bytes": 65536}));
    assert!(capabilities["supported_workflow_task_commands"].as_array().unwrap().contains(&json!("record_local_activity")));
    // Prepared local activities are served with both local cancellation
    // policies, and in groups.
    assert_eq!((&capabilities["prepared_local_activities"], &capabilities["prepared_local_activity_groups"],
        &capabilities["prepared_local_activity_cancellation_policies"]),
        (&json!(true), &json!(true), &json!(["try_cancel", "wait_cancellation_completed"])));

    local_worker(&app, "plain", json!([])).await;
    start(&app, "local-gates").await;
    let task = poll(&app, "plain", "workflow").await;
    // Ownership first, then the capability.
    let mut foreign = task.clone();
    foreign["lease_owner"] = json!("someone-else");
    let invalid = record(json!({"non_retryable": false}));
    let (status, body) = complete(&app, &foreign, json!([invalid]), "1.20").await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("lease_owner_mismatch")), "{body}");
    let (status, body) = complete(&app, &task, json!([record(json!({})), wait()]), "1.20").await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("worker_capability_not_supported")), "{body}");
    assert_eq!((&body["outcome"], &body["recorded"]), (&json!("rejected"), &json!(false)));
    // The claim survives every refusal.
    let (status, body) = complete(&app, &task, json!([wait()]), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn normalizer_refusals_follow_ownership_and_name_php_fields() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    local_worker(&app, "local", json!(["local_activities"])).await;
    start(&app, "local-refusals").await;
    let task = poll(&app, "local", "workflow").await;
    let report = record(json!({"non_retryable": false, "result": null, "schedule_to_start_timeout": 5,
        "attempts": [{"attempt_number": 2, "outcome": "failed", "extra": 1}]}));
    let (status, body) = published_schemas::refusing("local activity attempt with an unknown field",
        complete(&app, &task, json!([report]), "1.20")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], "Workflow task command field [schedule_to_start_timeout] is not valid on a record_local_activity command. schedule_to_start_timeout limits queue wait before an activity attempt starts and only applies to a schedule_activity command. (and 6 more errors)");
    assert_eq!(body["errors"]["commands.0.attempts.0.extra"], json!(["Field [extra] is not supported in a local activity attempt report."]));
    let mut missing = record(json!({}));
    missing.as_object_mut().unwrap().remove("attempts");
    let (status, body) = published_schemas::refusing("local activity record without attempts",
        complete(&app, &task, json!([missing, wait()]), "1.20")).await;
    assert_eq!((status, &body["message"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("Local activity attempts must be a non-empty ordered list.")));
}

#[tokio::test]
async fn a_recorded_local_activity_writes_its_attempts_history_and_failure() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    local_worker(&app, "local", json!(["local_activities"])).await;
    let run = start(&app, "local-recorded").await;
    let task = poll(&app, "local", "workflow").await;
    let retried = record(json!({"arguments": EMPTY, "payload_codec": "avro", "queue": "ignored", "connection": "ignored",
        "retry_policy": {"max_attempts": 2, "backoff_seconds": [1]}, "start_to_close_timeout": 300,
        "attempts": [
            {"attempt_id": "w-1", "attempt_number": 1, "outcome": "failed", "duration_ms": 1500, "message": " first ",
                "exception_type": "RuntimeException", "retry_reason": "failure", "backoff_seconds": 1,
                "heartbeats": [{"elapsed_ms": 500, "details": {}}]},
            {"attempt_id": "w-2", "attempt_number": 2, "outcome": "completed", "duration_ms": 200}]}));
    let failed = record(json!({"activity_type": "local.fatal", "outcome": "failed", "result": null, "message": "gave up",
        "exception_type": "App\\Fatal", "non_retryable": true,
        "attempts": [{"attempt_number": 1, "outcome": "failed", "message": "gave up", "non_retryable": true}]}));
    let timed_out = record(json!({"activity_type": "local.slow", "outcome": "timed_out", "result": null, "message": "late",
        "timeout_kind": "heartbeat", "attempts": [{"attempt_number": 1, "outcome": "timed_out", "message": "late",
            "timeout_kind": "heartbeat", "duration_ms": 10}]}));
    let (status, body) = complete(&app, &task, json!([retried, failed, timed_out, wait()]), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((&body["recorded"], &body["run_status"], &body["created_task_ids"]), (&json!(true), &json!("waiting"), &json!([])));

    let events = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let events = events.as_array().unwrap();
    let types: Vec<_> = events.iter().map(|event| event["event_type"].as_str().unwrap()).collect();
    assert_eq!(types[2..], ["ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded", "ActivityRetryScheduled",
        "ActivityStarted", "ActivityCompleted", "ActivityScheduled", "ActivityStarted", "ActivityFailed", "ActivityScheduled",
        "ActivityStarted", "ActivityTimedOut", "SignalWaitOpened"]);
    let payload = |index: usize| &events[index]["payload"];
    for index in 2..14 {
        assert_eq!((&payload(index)["execution_mode"], &payload(index)["local_activity"]), (&json!("local"), &json!(true)));
        assert_eq!(payload(index)["workflow_task_id"], task["task_id"]);
    }
    // The run's queue, not the command's; the sequences the commands consume.
    assert_eq!(payload(2)["activity"]["queue"], "test");
    assert_eq!((&payload(2)["sequence"], &payload(8)["sequence"], &payload(11)["sequence"]), (&json!(1), &json!(2), &json!(3)));
    // Attempt identities are uppercase and made last attempt first.
    let first = payload(3)["activity_attempt_id"].as_str().unwrap();
    let second = payload(6)["activity_attempt_id"].as_str().unwrap();
    assert!(first.len() == 26 && first == first.to_uppercase() && first > second, "{first} {second}");
    // Times walk back from the close by durations and the backoff.
    let close = instant(&payload(7)["activity"]["closed_at"]);
    let offset = |value: &Value| (instant(value) - close).num_milliseconds();
    assert_eq!(offset(&payload(6)["activity_attempt"]["started_at"]), -200);
    assert_eq!(offset(&payload(5)["activity_attempt"]["closed_at"]), -1200);
    assert_eq!(offset(&payload(3)["activity_attempt"]["started_at"]), -2700);
    assert_eq!(offset(&payload(4)["heartbeat_at"]), -2200);
    assert_eq!(payload(4)["progress"], json!({}));
    assert_eq!((&payload(5)["message"], &payload(5)["retry_backoff_seconds"]), (&json!(" first "), &json!(1)));
    assert_eq!(payload(7)["result"], json!({"codec": "avro", "blob": DONE}));
    assert_eq!(payload(7)["activity"]["retry_policy"], json!({"max_attempts": 2, "backoff_seconds": [1]}));
    assert!(payload(10)["failure_id"].is_string(), "{}", payload(10));
    assert_eq!((&payload(10)["failure_category"], &payload(10)["exception_type"], &payload(10)["non_retryable"]),
        (&json!("application"), &json!("App\\Fatal"), &json!(true)));
    assert!(payload(10)["activity"]["exception"].is_string(), "the serialized message: {}", payload(10));
    assert!(payload(10).get("exception").is_none());
    assert_eq!((&payload(13)["failure_category"], &payload(13)["timeout_kind"], &payload(13)["exception_class"]),
        (&json!("timeout"), &json!("heartbeat"), &Value::Null));

    let (status, view) = request(&app, "GET", &format!("/api/workflows/local-recorded/runs/{}/activities",
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let activities = view["activities"].as_array().unwrap();
    assert_eq!(activities.len(), 3);
    assert_eq!((&activities[0]["status"], &activities[0]["local_activity"], &activities[0]["attempt_count"]),
        (&json!("completed"), &json!(true), &json!(2)));
    assert_eq!(activities[0]["attempts"][0]["worker_attempt_id"], "w-1");
    assert_eq!(activities[0]["attempts"][0]["failure_reason"], Value::Null);
    assert_eq!(activities[2]["status"], "failed");
    // Closed local activities leave the run waiting on its signal.
    let (status, described) = request(&app, "GET", &format!("/api/workflows/local-recorded/runs/{}",
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!((&described["status"], &described["wait_kind"]), (&json!("waiting"), &json!("signal")), "{described}");
}

#[tokio::test]
async fn local_failure_details_are_bounded_and_preserved_in_durable_history() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    local_worker(&app, "local", json!(["local_activities"])).await;
    let run = start(&app, "local-typed-failure").await;
    let task = poll(&app, "local", "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;

    let fit = envelope(Payload::Bytes(vec![255; 49_117]));
    let too_large = envelope(Payload::Bytes(vec![255; 49_118]));
    assert_eq!(serde_json::to_vec(&fit).unwrap().len(), 65_534);
    assert_eq!(serde_json::to_vec(&too_large).unwrap().len(), 65_538);
    assert!(fit["blob"].as_str().unwrap().contains('/'));
    let report = |details: &Value| record(json!({"outcome": "failed", "result": null,
        "message": "gave up", "exception_type": "local.bad_input", "non_retryable": true,
        "failure_details": details,
        "attempts": [{"attempt_number": 1, "outcome": "failed", "message": "gave up", "non_retryable": true}]}));
    for rejected in [report(&too_large), report(&json!({"codec":"avro", "blob":"invalid"})),
        report(&Value::Null), record(json!({"failure_details": fit}))] {
        let (status, body) = published_schemas::refusing("invalid local failure_details vector",
            complete(&app, &task, json!([rejected, wait()]), "1.20")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let errors = body["errors"].as_object().unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors.keys().next().unwrap().starts_with("commands.0.failure_details"));
        assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);
    }

    let (status, confirmed) = complete(&app, &task, json!([report(&fit), wait()]), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    drop(app);
    runtime.close().await;

    let reopened = database.open().await.unwrap();
    let app = router(reopened.clone());
    let (status, exported) = request(&app, "GET", &format!("/api/workflows/local-typed-failure/runs/{}/history/export",
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let terminal = exported["history_events"].as_array().unwrap().iter()
        .find(|event| event["type"] == "ActivityFailed").unwrap();
    let expected = json!({"details": fit, "details_payload_codec": "avro"});
    assert_eq!(terminal["payload"]["exception"], expected);
    assert_eq!(terminal["payload"]["exception_type"], "local.bad_input");
    assert_eq!(terminal["payload"]["non_retryable"], true);

    local_worker(&app, "local-cold", json!(["local_activities"])).await;
    let (status, signal) = request(&app, "POST", "/api/workflows/local-typed-failure/signal/resume",
        json!({"arguments": envelope(Payload::Array(vec![]))})).await;
    assert!(status.is_success(), "{status} {signal}");
    let next = poll(&app, "local-cold", "workflow").await;
    let cold = next["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "ActivityFailed").unwrap();
    assert_eq!(cold["payload"]["exception"], expected);
    reopened.close().await;
    database.remove().await;
}

/// The shared version-1 structure fixtures (also consumed by SDK producers)
/// count logical Values: the root and each array element or map value, never
/// map keys or the Value schema's wrapper records. Each envelope is admitted
/// or refused exactly as the fixture says, at the codec and at the endpoint;
/// an admitted envelope is stored verbatim. Like `deep_json_bodies`, it runs
/// on the server's 64 MiB runtime stacks (`THREAD_STACK_BYTES`): a debug
/// build's Avro traversal of a 64-level Value does not fit in 2 MiB.
#[test]
fn local_failure_details_structure_limits_count_logical_values() {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(64 * 1024 * 1024)
                .enable_all()
                .build()
                .unwrap()
                .block_on(structure_limits_count_logical_values())
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn structure_limits_count_logical_values() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../Fixtures/local-activity-failure-details-structure-v1.json")).unwrap();
    assert_eq!((&fixture["contract"]["max_depth"], &fixture["contract"]["max_values"]), (&json!(64), &json!(16384)));
    let cases = fixture["cases"].as_array().unwrap().clone();
    for (limit, maximum) in [("max_depth", 64), ("max_values", 16384)] {
        let metric = if limit == "max_depth" { "max_depth" } else { "logical_values" };
        for (boundary, offset) in [("limit-1", -1), ("limit", 0), ("limit+1", 1)] {
            let case = cases.iter().find(|case| case["limit"] == limit && case["boundary"] == boundary)
                .unwrap_or_else(|| panic!("{limit} {boundary} fixture"));
            assert_eq!(case[metric], json!(maximum + offset), "{}", case["name"]);
        }
    }
    assert!(cases.iter().any(|case| case["expected"] == "admitted" && case["wrapper_inclusive"]["expected"] == "refused"));

    // The fixture's own metrics, from a decoded copy; validation never decodes.
    fn logical(value: &Payload, depth: u64) -> (u64, u64) {
        let children: Vec<&Payload> = match value {
            Payload::Array(items) => items.iter().collect(),
            Payload::Map(entries) => entries.values().collect(),
            _ => vec![],
        };
        children.into_iter().fold((1, depth), |(count, deepest), child| {
            let (values, deeper) = logical(child, depth + 1);
            (count + values, deepest.max(deeper))
        })
    }
    let codec = ValueCodec::new().unwrap();
    for case in &cases {
        let name = &case["name"];
        let blob = case["envelope"]["blob"].as_str().unwrap();
        let (values, depth) = logical(&codec.decode(blob).unwrap(), 0);
        assert_eq!((json!(values), json!(depth)), (case["logical_values"].clone(), case["max_depth"].clone()), "{name}");
        assert_eq!(serde_json::to_vec(&case["envelope"]).unwrap().len(), case["compact_envelope_bytes"].as_u64().unwrap() as usize);
        assert!(case["compact_envelope_bytes"].as_u64().unwrap() < 65_536, "{name}");
        assert_eq!(case["expected"] == "admitted", values <= 16_384 && depth <= 64, "{name}");
        assert_eq!(codec.validate_inline_v1_structure(blob).is_ok(), case["expected"] == "admitted", "{name}");
        // The generic stored-inline validator counts wrapper visits; the
        // fixture records where that count differed from the contract.
        assert_eq!(codec.validate_stored_inline(blob).is_ok(), case["wrapper_inclusive"]["expected"] == "admitted", "{name}");
    }

    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    local_worker(&app, "local", json!(["local_activities"])).await;
    let report = |details: &Value| record(json!({"outcome": "failed", "result": null,
        "message": "gave up", "exception_type": "local.bad_input", "non_retryable": true,
        "failure_details": details,
        "attempts": [{"attempt_number": 1, "outcome": "failed", "message": "gave up", "non_retryable": true}]}));
    let mut open: Option<(Value, Value)> = None;
    for (index, case) in cases.iter().enumerate() {
        let name = &case["name"];
        if open.is_none() {
            let run = start(&app, &format!("local-structure-{index}")).await;
            open = Some((run, poll(&app, "local", "workflow").await));
        }
        let (run, task) = open.clone().unwrap();
        let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let (status, body) = complete(&app, &task, json!([report(&case["envelope"]), wait()]), "1.20").await;
        if case["expected"] == "refused" {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name} {body}");
            assert_eq!(body["errors"].as_object().unwrap().keys().collect::<Vec<_>>(),
                vec!["commands.0.failure_details.blob"], "{name} {body}");
            assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before, "{name}");
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{name} {body}");
        let (status, exported) = request(&app, "GET", &format!("/api/workflows/{}/runs/{}/history/export",
            run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{name} {exported}");
        let terminal = exported["history_events"].as_array().unwrap().iter()
            .find(|event| event["type"] == "ActivityFailed").unwrap();
        assert_eq!(terminal["payload"]["exception"],
            json!({"details": case["envelope"], "details_payload_codec": "avro"}), "{name}");
        open = None;
    }
    runtime.close().await;
    database.remove().await;
}

/// Records written together, more of them than one statement takes, keep the
/// order and consecutive sequences of records written one at a time, and a
/// command between them is recorded between their histories.
#[tokio::test]
async fn a_long_run_of_local_activity_records_keeps_its_order() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    local_worker(&app, "local", json!(["local_activities"])).await;
    let run = start(&app, "local-long").await;
    let task = poll(&app, "local", "workflow").await;
    let mut commands: Vec<Value> = (0..40)
        .map(|index| record(json!({"activity_type": format!("local.step-{index}"),
            "attempts": [{"attempt_id": format!("w-{index}"), "attempt_number": 1, "outcome": "completed", "duration_ms": 5}]})))
        .collect();
    commands.insert(35, json!({"type": "record_side_effect", "result": DONE, "payload_codec": "avro"}));
    commands.push(wait());
    let (status, body) = complete(&app, &task, Value::Array(commands), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, history) = request(&app, "GET", &format!("/api/workflows/local-long/runs/{}/history?page_size=1000",
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let events = history["events"].as_array().unwrap();
    assert_eq!(events.len(), 2 + 40 * 3 + 2, "{history}");
    let sequences: Vec<i64> = events.iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(sequences, (1..=events.len() as i64).collect::<Vec<_>>());
    let local = |index: usize| {
        let at = 2 + 3 * index + usize::from(index >= 35);
        let types: Vec<_> = events[at..at + 3].iter().map(|event| event["event_type"].as_str().unwrap()).collect();
        assert_eq!(types, ["ActivityScheduled", "ActivityStarted", "ActivityCompleted"], "record {index}");
        assert_eq!(events[at]["payload"]["activity_type"], format!("local.step-{index}"));
        assert_eq!(events[at + 1]["payload"]["worker_attempt_id"], format!("w-{index}"));
        assert_eq!(events[at]["payload"]["sequence"], index as i64 + 1 + i64::from(index >= 35));
    };
    (0..40).for_each(local);
    assert_eq!((&events[2 + 3 * 35]["event_type"], &events[2 + 3 * 35]["payload"]["sequence"]), (&json!("SideEffectRecorded"), &json!(36)));
    assert_eq!(events.last().unwrap()["event_type"], "SignalWaitOpened");

    let (status, view) = request(&app, "GET", &format!("/api/workflows/local-long/runs/{}/activities",
        run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let activities = view["activities"].as_array().unwrap();
    assert_eq!(activities.len(), 40);
    for (index, activity) in activities.iter().enumerate() {
        assert_eq!((&activity["status"], &activity["attempt_count"]), (&json!("completed"), &json!(1)), "{activity}");
        assert_eq!(activity["attempts"][0]["worker_attempt_id"], format!("w-{index}"), "{activity}");
    }
}

/// What an ordinary activity may have, a recorded local activity may have too:
/// a list as a heartbeat's details, more waits than retries, and an error type
/// named twice. A refusal here comes after the activity ran, and it would run
/// again with every try of its task.
#[tokio::test]
async fn a_recorded_local_activity_takes_what_an_ordinary_one_takes() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    super::prepared_local_activities::register(&app, "worker", json!(["local_activities", "cooperative_cancellation"])).await;
    let policy = json!({"max_attempts":2,"backoff_seconds":[1, 2, 3],"non_retryable_error_types":["Declined", "Declined"]});
    let record = json!({"type":"record_local_activity","activity_type":"charge","arguments":envelope(Payload::Array(vec![])),
        "outcome":"completed","result":envelope(Payload::Null),"retry_policy":policy,"attempts":[
            {"attempt_id":"1","attempt_number":1,"outcome":"failed","message":"busy","duration_ms":1,"retry_reason":"failure","backoff_seconds":1},
            {"attempt_id":"2","attempt_number":2,"outcome":"completed","duration_ms":4,"heartbeats":[{"elapsed_ms":1,"details":[1, 2]},
                {"elapsed_ms":2,"details":{"note":"half"}},{"elapsed_ms":3,"details":[]},{"elapsed_ms":4}]}]});
    for route in ["complete", "cancellation-scopes/checkpoint"] {
        let run = start(&app, &format!("ordinary-{}", &route[..5])).await;
        let task = super::prepared_local_activities::claim(&app, "worker").await;
        let mut body = json!({"lease_owner":"worker","workflow_task_attempt":task["workflow_task_attempt"],"commands":[record]});
        if route == "complete" {
            body["commands"].as_array_mut().unwrap().push(json!({"type":"open_signal_wait","signal_name":"go"}));
        } else {
            body["checkpoint_id"] = json!("local");
            body["start_sequence"] = json!(1);
        }
        let (status, body) = request_protocol(&app, "POST",
            &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let progress: Vec<_> = history.as_array().unwrap().iter()
            .filter(|event| event["event_type"] == "ActivityHeartbeatRecorded").map(|event| event["payload"]["progress"].clone()).collect();
        assert_eq!(progress, [json!({"details":[1, 2]}), json!({"note":"half"}), json!({}), Value::Null], "{route}");
        let done = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityCompleted").unwrap();
        assert_eq!(done["payload"]["activity"]["retry_policy"],
            json!({"max_attempts":2,"backoff_seconds":[1, 2, 3],"non_retryable_error_types":["Declined"]}), "{route}");
        let path = format!("/api/workflows/{}/runs/{}", run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap());
        for view in ["", "/history/export", "/activities", "/observation", "/debug"] {
            let (status, body) = request(&app, "GET", &format!("{path}{view}"), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{route}{view}: {body}");
        }
    }
    // Neither route takes a single value.
    let mut single = record;
    for details in [json!("text"), json!(7), json!(true)] {
        single["attempts"][1]["heartbeats"] = json!([{"elapsed_ms":1,"details":details}]);
        start(&app, &format!("single-{details}").replace('"', "")).await;
        let task = super::prepared_local_activities::claim(&app, "worker").await;
        let (status, body) = published_schemas::refusing("a single value as heartbeat details", finish_task(&app, &task, json!([single]))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{details}: {body}");
    }
}
