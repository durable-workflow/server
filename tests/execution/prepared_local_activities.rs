use super::*;

// Server #1827: native serves the prepared local-activity routes that
// `durable-workflow/workflow`'s `PreparedLocalActivityTaskBridge` and the
// retired Laravel Server's `PreparedLocalActivityController` served.

pub(super) const PREPARED: &str = "prepared_local_activities";

pub(super) async fn register(app: &Router, worker: &str, capabilities: Value) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

pub(super) async fn claim(app: &Router, worker: &str) -> Value {
    let response = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

async fn checkpoint(app: &Router, task: &Value, fields: Value, protocol: &str) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/checkpoint",
        task["task_id"].as_str().unwrap()), body, protocol).await
}

fn marker(change: &str) -> Value {
    json!({"type":"record_version_marker","change_id":change,"version":1,"min_supported":1,"max_supported":1})
}

fn history_types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

/// `checkpointLocalActivityPrefix`: the scope checkpoint's commit, with the
/// local reasons and its own retained receipt.
#[tokio::test]
async fn a_local_prefix_commits_under_the_claim_and_retries_from_its_receipt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "local-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "local-prefix").await;
    let task = claim(&app, "local-worker").await;
    let commands = json!([{"type":"record_side_effect","result":envelope(Payload::Long(7))}, marker("before-local")]);

    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"local-1","start_sequence":1,"commands":commands}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!((receipt["checkpointed"].clone(), receipt["duplicate"].clone(), receipt["reason"].clone()),
        (json!(true), json!(false), Value::Null), "{receipt}");
    assert_eq!((receipt["checkpoint_id"].clone(), receipt["start_sequence"].clone(), receipt["next_sequence"].clone()),
        (json!("local-1"), json!(1), json!(3)), "{receipt}");
    assert_eq!(receipt["history_refresh_page_token"], "MA==");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(recorded.ends_with(&["SideEffectRecorded".to_owned(), "VersionMarkerRecorded".to_owned()]), "{recorded:?}");

    let (status, again) = checkpoint(&app, &task, json!({"checkpoint_id":"local-1","start_sequence":1,"commands":commands}), "1.20").await;
    assert_eq!((status, again["duplicate"].clone(), again["fingerprint"].clone()), (StatusCode::OK, json!(true), receipt["fingerprint"].clone()));
    let (status, mismatch) = checkpoint(&app, &task,
        json!({"checkpoint_id":"local-1","start_sequence":1,"commands":[marker("other")]}), "1.20").await;
    assert_eq!((status, mismatch["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_checkpoint_mismatch")), "{mismatch}");
    let (status, stale) = checkpoint(&app, &task,
        json!({"checkpoint_id":"local-2","start_sequence":1,"commands":[marker("late")]}), "1.20").await;
    assert_eq!((status, stale["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_checkpoint_sequence_mismatch")), "{stale}");
    // A local report reconstructs an executed callback; it is not a prefix.
    let (status, report) = published_schemas::refusing("a bare record_local_activity report in a prefix", checkpoint(&app, &task,
        json!({"checkpoint_id":"local-3","start_sequence":3,"commands":[{"type":"record_local_activity"}]}), "1.20")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{report}");

    // The two receipts are separate: a scope checkpoint with the same id is
    // not a retry of the local one.
    let (status, scope) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/checkpoint", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "checkpoint_id":"local-1","start_sequence":3,"commands":[marker("scope")]}), "1.20").await;
    assert_eq!((status, scope["duplicate"].clone(), scope["start_sequence"].clone()), (StatusCode::OK, json!(false), json!(3)), "{scope}");
}

/// The claim must have been issued to a worker that registered
/// `prepared_local_activities`, and the request must be protocol 1.20.
#[tokio::test]
async fn a_local_prefix_needs_a_prepared_claim_and_protocol_1_20() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "cooperative-only", json!(["cooperative_cancellation"])).await;
    let run = start(&app, "local-prefix-refused").await;
    let task = claim(&app, "cooperative-only").await;
    let fields = json!({"checkpoint_id":"local-1","start_sequence":1,"commands":[marker("m")]});

    let (status, refused) = checkpoint(&app, &task, fields, "1.20").await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!((refused["reason"].clone(), refused["required_capability"].clone(), refused["unavailable"].clone()),
        (json!("prepared_local_activity_not_supported"), json!(PREPARED), json!(["worker_claim_capability"])), "{refused}");
    assert_eq!(refused["worker_id"], task["lease_owner"]);

    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(!recorded.contains(&"VersionMarkerRecorded".to_owned()), "{recorded:?}");
}

pub(super) fn descriptor(fields: Value) -> Value {
    let mut descriptor = json!({"type":"record_local_activity","activity_type":"greet","arguments":envelope(Payload::Long(3))});
    for (key, value) in fields.as_object().unwrap() {
        descriptor[key] = value.clone();
    }
    descriptor
}

pub(super) async fn prepare(app: &Router, task: &Value, sequence: i64, worker_attempt: &str, descriptor: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/prepare", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":sequence,
            "worker_attempt_id":worker_attempt,"descriptor":descriptor}), "1.20").await
}

pub(super) async fn operate(app: &Router, task: &Value, attempt: &Value, route: &str, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (key, value) in fields.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/{}/{route}",
        task["task_id"].as_str().unwrap(), attempt.as_str().unwrap()), body, "1.20").await
}

/// Prepare admits the attempt under the claim; control renews both leases,
/// heartbeat records progress, and outcome records the result once. The
/// worker then completes its turn after the activity's sequence.
#[tokio::test]
async fn a_prepared_attempt_runs_under_the_claim_and_records_its_result_once() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "prepared-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-complete").await;
    let task = claim(&app, "prepared-worker").await;

    let (status, prepared) = prepare(&app, &task, 1, "callback-1", descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert_eq!((prepared["prepared"].clone(), prepared["duplicate"].clone(), prepared["reason"].clone(), prepared["attempt_number"].clone()),
        (json!(true), json!(false), Value::Null, json!(1)), "{prepared}");
    assert_eq!((prepared["worker_attempt_id"].clone(), prepared["workflow_task_id"].clone(), prepared["workflow_task_attempt"].clone(),
        prepared["lease_owner"].clone()), (json!("callback-1"), task["task_id"].clone(), task["workflow_task_attempt"].clone(), task["lease_owner"].clone()));
    assert!(prepared["lease_expires_at"].is_string() && prepared["start_to_close_deadline_at"].is_string(), "{prepared}");
    assert_eq!(prepared["history_refresh_page_token"], "MA==");
    let attempt = prepared["activity_attempt_id"].clone();
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let events = history.as_array().unwrap();
    let started = events.iter().find(|event| event["event_type"] == "ActivityStarted").expect("started");
    assert_eq!((started["payload"]["local_activity"].clone(), started["payload"]["local_preparation"]["worker_attempt_id"].clone(),
        started["payload"]["activity_attempt_id"].clone()), (json!(true), json!("callback-1"), attempt.clone()), "{started}");
    assert!(events.iter().any(|event| event["event_type"] == "ActivityScheduled" && event["payload"]["sequence"] == 1));

    // The same worker attempt asking again is answered from its attempt; a
    // different one at that sequence is refused.
    let (status, again) = prepare(&app, &task, 1, "callback-1", descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!((status, again["duplicate"].clone(), again["activity_attempt_id"].clone()), (StatusCode::OK, json!(true), attempt.clone()), "{again}");
    let (status, other) = prepare(&app, &task, 1, "callback-2", descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!((status, other["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_preparation_mismatch")), "{other}");
    let (status, changed) = prepare(&app, &task, 1, "callback-1", descriptor(json!({"start_to_close_timeout":30}))).await;
    assert_eq!((status, changed["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_preparation_mismatch")), "{changed}");

    let (status, control) = operate(&app, &task, &attempt, "control", json!({"renew_lease":true})).await;
    assert_eq!(status, StatusCode::OK, "{control}");
    assert_eq!((control["active"].clone(), control["renewed"].clone(), control["stop_required"].clone(), control["task_status"].clone()),
        (json!(true), json!(true), json!(false), json!("leased")), "{control}");
    let (status, beat) = operate(&app, &task, &attempt, "heartbeat", json!({"progress":{"message":"half","current":1,"total":2}})).await;
    assert_eq!((status, beat["heartbeat_recorded"].clone()), (StatusCode::OK, json!(true)), "{beat}");
    assert!(beat["heartbeat_history_event_id"].is_string(), "{beat}");
    let (status, bad) = published_schemas::refusing("progress that isn't a number",
        operate(&app, &task, &attempt, "heartbeat", json!({"progress":{"current":"many"}}))).await;
    assert_eq!((status, bad["reason"].clone()), (StatusCode::CONFLICT, json!("invalid_local_activity_heartbeat")), "{bad}");

    let report = json!({"outcome":"completed","result":envelope(Payload::Long(4))});
    let (status, recorded) = operate(&app, &task, &attempt, "outcome", json!({"report":report})).await;
    assert_eq!(status, StatusCode::OK, "{recorded}");
    assert_eq!((recorded["recorded"].clone(), recorded["duplicate"].clone(), recorded["event_type"].clone(), recorded["claim_released"].clone()),
        (json!(true), json!(false), json!("ActivityCompleted"), json!(false)), "{recorded}");
    let (status, duplicate) = operate(&app, &task, &attempt, "outcome", json!({"report":report})).await;
    assert_eq!((status, duplicate["duplicate"].clone(), duplicate["event_id"].clone()), (StatusCode::OK, json!(true), recorded["event_id"].clone()));
    let (status, differs) = operate(&app, &task, &attempt, "outcome",
        json!({"report":{"outcome":"failed","message":"late"}})).await;
    assert_eq!((status, differs["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_outcome_mismatch")), "{differs}");
    let (status, closed) = operate(&app, &task, &attempt, "control", json!({})).await;
    assert_eq!((status, closed["reason"].clone()), (StatusCode::CONFLICT, json!("stale_activity_attempt")), "{closed}");

    // The claim continues past the activity's sequence.
    let (status, finished) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(4))}])).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let types = history_types(&history);
    for kind in ["ActivityScheduled", "ActivityStarted", "ActivityHeartbeatRecorded", "ActivityCompleted", "WorkflowCompleted"] {
        assert!(types.contains(&kind.to_owned()), "{kind}: {types:?}");
    }
}

/// A failed attempt with attempts left schedules a retry on a new workflow
/// task and releases the claim; the worker prepares the next attempt there,
/// and the last attempt's failure is terminal.
#[tokio::test]
async fn a_failed_attempt_retries_on_a_new_claim_until_its_policy_is_spent() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "retry-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-retry").await;
    let task = claim(&app, "retry-worker").await;
    let shape = descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}));

    let (_, prepared) = prepare(&app, &task, 1, "first", shape.clone()).await;
    let attempt = prepared["activity_attempt_id"].clone();
    let (status, retried) = operate(&app, &task, &attempt, "outcome",
        json!({"report":{"outcome":"failed","message":"boom","exception_type":"Flaky"}})).await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_eq!((retried["event_type"].clone(), retried["claim_released"].clone()), (json!("ActivityRetryScheduled"), json!(true)), "{retried}");
    let created = retried["created_task_ids"].as_array().unwrap().clone();
    assert_eq!(created.len(), 1, "{retried}");

    let next = claim(&app, "retry-worker").await;
    assert_eq!(next["task_id"], created[0], "{next}");
    let (status, reused) = prepare(&app, &next, 1, "first", shape.clone()).await;
    assert_eq!((status, reused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_retry_worker_attempt_reused")), "{reused}");
    let (status, second) = prepare(&app, &next, 1, "second", shape.clone()).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!((second["attempt_number"].clone(), second["duplicate"].clone()), (json!(2), json!(false)), "{second}");
    let (status, failed) = operate(&app, &next, &second["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"failed","message":"boom again","exception_type":"Flaky"}})).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    assert_eq!((failed["event_type"].clone(), failed["claim_released"].clone(), failed["created_task_ids"].clone()),
        (json!("ActivityFailed"), json!(false), json!([])), "{failed}");
    let types = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert_eq!(types.iter().filter(|kind| *kind == "ActivityStarted").count(), 2, "{types:?}");
    assert!(types.contains(&"ActivityRetryScheduled".to_owned()) && types.contains(&"ActivityFailed".to_owned()), "{types:?}");
}

/// Preparation's refusals change nothing.
#[tokio::test]
async fn preparation_refuses_what_it_cannot_admit() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "plain-worker", json!(["cooperative_cancellation"])).await;
    register(&app, "able-worker", json!(["cooperative_cancellation", PREPARED])).await;
    start(&app, "prepared-refusals").await;
    let plain = claim(&app, "plain-worker").await;
    let (status, refused) = prepare(&app, &plain, 1, "a", descriptor(json!({}))).await;
    assert_eq!((status, refused["unavailable"].clone()), (StatusCode::CONFLICT, json!(["worker_claim_capability"])), "{refused}");
    // Release the plain claim to the prepared worker.
    let (status, failed) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", plain["task_id"].as_str().unwrap()),
        json!({"lease_owner":plain["lease_owner"],"workflow_task_attempt":plain["workflow_task_attempt"],
            "failure":{"message":"handoff"}}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let task = claim(&app, "able-worker").await;
    assert!(task.is_object(), "{task}");

    for (fields, sequence, reason) in [
        (json!({"type":"schedule_activity"}), 1, "invalid_local_activity_preparation"),
        (json!({"unexpected":true}), 1, "invalid_local_activity_preparation"),
        (json!({}), 2, "local_activity_command_prefix_not_recorded"),
        (json!({"parallel_group_path":[{"parallel_group_id":"g"}]}), 1, "local_activity_group_not_admitted"),
    ] {
        let (status, answer) = published_schemas::refusing("invalid local activity preparation vector",
            prepare(&app, &task, sequence, "a", descriptor(fields.clone()))).await;
        assert_eq!((status, answer["reason"].clone(), answer["prepared"].clone()), (StatusCode::CONFLICT, json!(reason), json!(false)), "{fields}: {answer}");
    }
    let (status, policy) = prepare(&app, &task, 1, "a", descriptor(json!({"cancellation_policy":"try_cancel"}))).await;
    assert_eq!((status, policy["reason"].clone()), (StatusCode::CONFLICT, json!("prepared_local_activity_cancellation_policy_not_supported")), "{policy}");
    let (status, contract) = prepare(&app, &task, 1, "a", descriptor(json!({"retry_policy":{"contract_version":2,"mode":"explicit","backoff_seconds":[0]}}))).await;
    assert_eq!((status, contract["required_capability"].clone()), (StatusCode::CONFLICT, json!("activity_retry_delay_override_v1")), "{contract}");
    let (status, missing) = operate(&app, &task, &json!("no-such-attempt"), "control", json!({})).await;
    assert_eq!((status, missing["reason"].clone()), (StatusCode::NOT_FOUND, json!("activity_attempt_not_found")), "{missing}");
    // Nothing was admitted: the first valid preparation is attempt 1.
    let (status, prepared) = prepare(&app, &task, 1, "a", descriptor(json!({}))).await;
    assert_eq!((status, prepared["attempt_number"].clone()), (StatusCode::OK, json!(1)), "{prepared}");
}

/// Runs the timeout pass for `execution` until its one-second deadline is
/// enforced, which records a `kind`. The server's own sweep may do that first.
async fn expire(app: &Router, run: &Value, execution: &Value, kind: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let (status, pass) = request(app, "POST", "/api/system/activity-timeouts/pass", json!({"execution_ids":[execution]})).await;
            assert_eq!(status, StatusCode::OK, "{pass}");
            assert_eq!(pass["failed"], 0, "{pass}");
            let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
            if let Some(event) = history.as_array().unwrap().iter().find(|event| event["event_type"] == kind) {
                return event.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }).await.unwrap_or_else(|_| panic!("no {kind}"))
}

/// The deadline sweep retries an expired prepared attempt on a workflow task
/// of its run, as `ActivityTimeoutEnforcer` does for a local execution, and
/// the worker prepares the next attempt there; the last expiry resumes the
/// workflow with `ActivityTimedOut`.
#[tokio::test]
async fn an_expired_prepared_attempt_retries_and_times_out_on_workflow_tasks() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "slow-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-timeout").await;
    let task = claim(&app, "slow-worker").await;
    let shape = descriptor(json!({"start_to_close_timeout":1,"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}));
    let (status, first) = prepare(&app, &task, 1, "first", shape.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let execution = first["activity_execution_id"].clone();
    let retry = expire(&app, &run, &execution, "ActivityRetryScheduled").await;
    let (status, late) = operate(&app, &task, &first["activity_attempt_id"], "outcome", json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
    assert_eq!((status, late["reason"].clone()), (StatusCode::CONFLICT, json!("stale_activity_attempt")), "{late}");
    assert_eq!((retry["payload"]["execution_mode"].clone(), retry["payload"]["retry_reason"].clone(), retry["payload"]["timeout_kind"].clone()),
        (json!("local"), json!("timeout"), json!("start_to_close")), "{retry}");

    // The hosting claim ends; the retry is a workflow task of the run.
    let (status, failed) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"failure":{"message":"timed out"}}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    let next = claim(&app, "slow-worker").await;
    assert_eq!(next["task_id"], retry["payload"]["retry_task_id"], "{next}");
    let (status, second) = prepare(&app, &next, 1, "second", shape.clone()).await;
    assert_eq!((status, second["attempt_number"].clone()), (StatusCode::OK, json!(2)), "{second}");

    let timed_out = expire(&app, &run, &execution, "ActivityTimedOut").await;
    assert_eq!((timed_out["payload"]["execution_mode"].clone(), timed_out["payload"]["local_activity"].clone()), (json!("local"), json!(true)), "{timed_out}");
}

/// A worker stops an attempt when a Server tells it that a limit is over. The
/// Server that gets the report takes it, also if its own clock is behind.
#[tokio::test]
async fn a_timeout_that_a_faster_server_saw_is_taken() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "slow-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-early-timeout").await;
    let task = claim(&app, "slow-worker").await;
    let (status, first) = prepare(&app, &task, 1, "first",
        descriptor(json!({"start_to_close_timeout":30,"schedule_to_close_timeout":60}))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let report = json!({"report":{"outcome":"timed_out"}});
    let (status, taken) = operate(&app, &task, &first["activity_attempt_id"], "outcome", report.clone()).await;
    assert_eq!((status, &taken["recorded"], &taken["event_type"]), (StatusCode::OK, &json!(true), &json!("ActivityTimedOut")), "{taken}");
    let (status, again) = operate(&app, &task, &first["activity_attempt_id"], "outcome", report).await;
    assert_eq!((status, &again["event_id"]), (StatusCode::OK, &taken["event_id"]), "{again}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let ended: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityTimedOut").collect();
    assert_eq!((ended.len(), &ended[0]["payload"]["timeout_kind"]), (1, &json!("start_to_close")), "{history}");
}

/// A retry is due when a Server hands its task out, also for the Server that
/// admits the attempt and whose clock is behind. The task doesn't come again.
#[tokio::test]
async fn a_retry_that_a_faster_server_handed_out_is_due() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let registered = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"slow-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation", PREPARED],
        "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let shape = || descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[30]}}));
    // The worker asks in the retry's own task, or it ends that one first.
    for (workflow, waits_first) in [("early-retry", false), ("early-retry-later", true)] {
        let run = start(&app, workflow).await;
        let task = claim(&app, "slow-worker").await;
        let (_, first) = prepare(&app, &task, 1, "first", shape()).await;
        let (status, retried) = operate(&app, &task, &first["activity_attempt_id"], "outcome",
            json!({"report":{"outcome":"failed","message":"boom","exception_type":"Flaky"}})).await;
        assert_eq!((status, &retried["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{retried}");
        // For the faster Server, the pause is over.
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET available_at='2000-01-01 00:00:00.000000' WHERE workflow_run_id='{}' AND status='ready'",
            run["run_id"].as_str().unwrap()))).await;
        let mut due = claim(&app, "slow-worker").await;
        if waits_first {
            let waited = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", due["task_id"].as_str().unwrap()),
                json!({"lease_owner":due["lease_owner"],"workflow_task_attempt":due["workflow_task_attempt"],
                    "failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}}), "1.20").await;
            assert_eq!(waited.0, StatusCode::OK, "{}", waited.1);
            // Something else wakes the run.
            let signalled = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!({"input":envelope(Payload::Array(vec![]))})).await;
            assert_eq!(signalled.0, StatusCode::ACCEPTED, "{}", signalled.1);
            due = claim(&app, "slow-worker").await;
        }
        let (status, second) = prepare(&app, &due, 1, "second", shape()).await;
        assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{second}");
        let (status, ended) = operate(&app, &due, &second["activity_attempt_id"], "outcome",
            json!({"report":{"outcome":"completed","result":envelope(Payload::Null)}})).await;
        assert_eq!(status, StatusCode::OK, "{ended}");
    }
}

async fn recover(app: &Router, task: &Value, sequence: i64, descriptor: Value) -> (StatusCode, Value) {
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/local-activities/recover", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"sequence":sequence,"descriptor":descriptor}),
        "1.20").await
}

/// The claim and attempt leases lapse, as when the worker that held them died.
pub(super) async fn lose(database: &TestDatabase, task: &Value, attempt: &Value) {
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        task["task_id"].as_str().unwrap()))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_attempts SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        attempt.as_str().unwrap()))).await;
}

/// A new claim recovers the attempt a lost claim left running: with
/// attempts left it schedules a cold-replay retry and releases the claim,
/// the receipt answers a retry of the request, and the lost worker's late
/// outcome is fenced.
#[tokio::test]
async fn a_new_claim_recovers_the_attempt_its_lost_claim_left_running() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "lost-worker", json!(["cooperative_cancellation", PREPARED])).await;
    register(&app, "next-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-recovery").await;
    let task = claim(&app, "lost-worker").await;
    let shape = descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}));
    let (_, first) = prepare(&app, &task, 1, "first", shape.clone()).await;
    let attempt = first["activity_attempt_id"].clone();

    // While the original claim's attempt is live, recovery waits.
    let (status, live) = recover(&app, &task, 1, shape.clone()).await;
    assert_eq!((status, live["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_previous_attempt_live")), "{live}");

    lose(&database, &task, &attempt).await;
    let next = claim(&app, "next-worker").await;
    assert_eq!((next["task_id"].clone(), next["workflow_task_attempt"].clone()), (task["task_id"].clone(), json!(2)), "{next}");
    for (sequence, shape, reason) in [
        (2, shape.clone(), "local_activity_preparation_not_found"),
        (1, descriptor(json!({"retry_policy":{"max_attempts":3}})), "local_activity_preparation_mismatch"),
    ] {
        let (status, refused) = recover(&app, &next, sequence, shape).await;
        assert_eq!((status, refused["reason"].clone(), refused["recovered"].clone()), (StatusCode::CONFLICT, json!(reason), json!(false)), "{refused}");
    }
    let (status, recovered) = recover(&app, &next, 1, shape.clone()).await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert_eq!((recovered["recovered"].clone(), recovered["duplicate"].clone(), recovered["event_type"].clone(),
        recovered["activity_attempt_id"].clone(), recovered["claim_released"].clone(), recovered["callback_stop_state"].clone()),
        (json!(true), json!(false), json!("ActivityRetryScheduled"), attempt.clone(), json!(true), json!("unknown")), "{recovered}");
    let (status, again) = recover(&app, &next, 1, shape.clone()).await;
    assert_eq!((status, again["duplicate"].clone(), again["event_id"].clone()), (StatusCode::OK, json!(true), recovered["event_id"].clone()), "{again}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let retry = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityRetryScheduled").unwrap_or_else(|| panic!("{history}"));
    let recovery = &retry["payload"]["local_recovery"];
    assert_eq!((retry["payload"]["retry_reason"].clone(), recovery["original_lease_owner"].clone(), recovery["original_workflow_task_attempt"].clone(),
        recovery["lease_owner"].clone(), recovery["workflow_task_attempt"].clone(), retry["payload"]["activity_attempt"]["status"].clone()),
        (json!("cold_replay"), json!("lost-worker"), json!(1), json!("next-worker"), json!(2), json!("expired")), "{retry}");
    assert_eq!(retry["payload"]["exception_type"], "interrupted", "{retry}");

    let (status, late) = operate(&app, &task, &attempt, "outcome", json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{late}");
    assert_eq!(late["recorded"], false, "{late}");

    let retried = claim(&app, "next-worker").await;
    assert_eq!(json!([retried["task_id"].clone()]), recovered["created_task_ids"], "{retried}");
    let (status, second) = prepare(&app, &retried, 1, "second", shape).await;
    assert_eq!((status, second["attempt_number"].clone()), (StatusCode::OK, json!(2)), "{second}");
}

/// With no attempts left, recovery records the interruption as the
/// activity's terminal failure and the recovering claim keeps its lease.
#[tokio::test]
async fn recovery_of_the_last_attempt_fails_the_activity_under_the_new_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "lost-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-recovery-final").await;
    let task = claim(&app, "lost-worker").await;
    let (_, first) = prepare(&app, &task, 1, "first", descriptor(json!({}))).await;
    lose(&database, &task, &first["activity_attempt_id"]).await;
    let next = claim(&app, "lost-worker").await;
    assert_eq!(next["workflow_task_attempt"], 2, "{next}");
    let (status, failed) = recover(&app, &next, 1, descriptor(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    assert_eq!((failed["event_type"].clone(), failed["claim_released"].clone(), failed["created_task_ids"].clone()),
        (json!("ActivityFailed"), json!(false), json!([])), "{failed}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let event = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityFailed").unwrap_or_else(|| panic!("{history}"));
    assert_eq!((event["payload"]["message"].clone(), event["payload"]["local_activity"].clone()),
        (json!("Local activity attempt was interrupted before a terminal event."), json!(true)), "{event}");
    assert_eq!((&event["payload"]["exception_type"], &event["payload"]["exception"]["type"]), (&json!("interrupted"), &json!("interrupted")), "{event}");
    let (status, finished) = finish_task(&app, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
}

/// A deadline due when the worker reports is recorded as the backend's own
/// timeout. The server's sweep may record it first; either way it is
/// recorded once.
#[tokio::test]
async fn a_due_deadline_is_recorded_as_the_timeout_once() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "late-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-due").await;
    let task = claim(&app, "late-worker").await;
    let (_, first) = prepare(&app, &task, 1, "first", descriptor(json!({"start_to_close_timeout":60}))).await;
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE activity_executions SET close_deadline_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
        first["activity_execution_id"].as_str().unwrap()))).await;
    let (status, late) = operate(&app, &task, &first["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
    if status == StatusCode::OK {
        assert_eq!((late["event_type"].clone(), late["recorded"].clone()), (json!("ActivityTimedOut"), json!(true)), "{late}");
    } else {
        assert_eq!(late["reason"], "stale_activity_attempt", "{late}");
    }
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let timed_out: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityTimedOut").collect();
    assert_eq!(timed_out.len(), 1, "{history}");
    assert_eq!((timed_out[0]["payload"]["timeout_kind"].clone(), timed_out[0]["payload"]["local_activity"].clone()),
        (json!("start_to_close"), json!(true)), "{history}");
    if status == StatusCode::OK {
        assert_eq!(timed_out[0]["payload"]["local_outcome"]["submitted_outcome"], "completed", "{history}");
    }

}

/// A retry prepared past the chain's total timeout records it instead.
#[tokio::test]
async fn a_retry_past_the_total_timeout_records_it() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "late-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-due-retry").await;
    let task = claim(&app, "late-worker").await;
    let shape = descriptor(json!({"schedule_to_close_timeout":1,"retry_policy":{"max_attempts":3,"backoff_seconds":[0]}}));
    let (_, first) = prepare(&app, &task, 1, "first", shape.clone()).await;
    let (status, retried) = operate(&app, &task, &first["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"failed","message":"boom","exception_type":"Flaky"}})).await;
    assert_eq!((status, retried["event_type"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled")), "{retried}");
    let next = claim(&app, "late-worker").await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, expired) = prepare(&app, &next, 1, "second", shape).await;
    assert_eq!(status, StatusCode::CONFLICT, "{expired}");
    if expired["reason"] == "local_activity_deadline_expired" {
        assert_eq!(expired["event_type"], "ActivityTimedOut", "{expired}");
    }
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let timed_out: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityTimedOut").collect();
    assert_eq!(timed_out.len(), 1, "{expired} {:?}", history_types(&history));
    assert_eq!(timed_out[0]["payload"]["timeout_kind"], "schedule_to_close", "{history}");
    assert_eq!(timed_out[0]["payload"]["local_activity"], true, "{history}");
    if expired["reason"] == "local_activity_deadline_expired" {
        assert!(expired["event_id"].is_string(), "{expired}");
    }
}

/// An accepted run cancellation fences the running prepared attempt: control
/// records `ActivityCancelled` under the request once, and later control,
/// outcome and recovery answer from it. The hosting claim stays leased.
#[tokio::test]
async fn run_cancellation_fences_the_prepared_attempt_once_and_keeps_the_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "fenced-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-cancel").await;
    let task = claim(&app, "fenced-worker").await;
    let (_, prepared) = prepare(&app, &task, 1, "first", descriptor(json!({"start_to_close_timeout":60}))).await;
    let attempt = prepared["activity_attempt_id"].clone();
    let (status, requested) = request(&app, "POST", "/api/workflows/prepared-cancel/cancel", json!({})).await;
    assert!(status.is_success(), "{requested}");

    let (status, fenced) = operate(&app, &task, &attempt, "control", json!({"renew_lease":true})).await;
    assert_eq!((status, fenced["reason"].clone(), fenced["fenced"].clone(), fenced["stop_required"].clone()),
        (StatusCode::OK, json!("cancellation_requested"), json!(true), json!(true)), "{fenced}");
    let event = fenced["cancellation_history_event_id"].clone();
    assert!(event.is_string(), "{fenced}");
    assert!(fenced["cancellation_request"]["request_id"].is_string(), "{fenced}");
    assert_eq!(fenced["task_status"], "leased", "{fenced}");

    let (_, again) = operate(&app, &task, &attempt, "control", json!({})).await;
    assert_eq!((again["fenced"].clone(), again["cancellation_history_event_id"].clone()), (json!(true), event.clone()), "{again}");
    let (status, outcome) = operate(&app, &task, &attempt, "outcome", json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
    assert_eq!((status, outcome["reason"].clone(), outcome["fenced"].clone(), outcome["cancellation_history_event_id"].clone()),
        (StatusCode::CONFLICT, json!("cancellation_requested"), json!(true), event.clone()), "{outcome}");
    let (status, recovered) = recover(&app, &task, 1, descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!((status, recovered["fenced"].clone(), recovered["cancellation_history_event_id"].clone()),
        (StatusCode::CONFLICT, json!(true), event), "{recovered}");

    // The hosting worker reports the stop it joined, once.
    let request_id = requested["cancellation_request"]["request_id"].clone();
    let (status, wrong) = operate(&app, &task, &attempt, "acknowledge-cancellation", json!({"request_id":"another-request"})).await;
    assert_eq!((status, wrong["reason"].clone()), (StatusCode::CONFLICT, json!("cancellation_request_mismatch")), "{wrong}");
    let (status, stopped) = operate(&app, &task, &attempt, "acknowledge-cancellation", json!({"request_id":request_id})).await;
    assert_eq!((status, stopped["acknowledged"].clone(), stopped["duplicate"].clone()), (StatusCode::OK, json!(true), json!(false)), "{stopped}");
    let (status, again) = operate(&app, &task, &attempt, "acknowledge-cancellation", json!({"request_id":request_id})).await;
    assert_eq!((status, again["duplicate"].clone(), again["history_event_id"].clone()),
        (StatusCode::OK, json!(true), stopped["history_event_id"].clone()), "{again}");

    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let types = history_types(&history);
    assert_eq!(types.iter().filter(|kind| *kind == "ActivityCancelled").count(), 1, "{types:?}");
    let receipt = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityCancellationAcknowledged")
        .unwrap_or_else(|| panic!("{types:?}"));
    assert_eq!((receipt["payload"]["evidence_source"].clone(), receipt["payload"]["local_activity"].clone(), receipt["payload"]["task"]["lease_owner"].clone()),
        (json!("workflow_worker"), json!(true), json!("fenced-worker")), "{receipt}");
    let (status, finished) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_ne!(status, StatusCode::NOT_FOUND, "{finished}");
}

/// After the run's cancellation is delivered, a local activity that proves
/// that delivery runs as cleanup: it is admitted under the request, its
/// total timeout is the request's cleanup deadline, and control and outcome
/// answer it normally until that deadline. A proof that names another
/// delivery is refused. A call without one takes the recorded delivery, see
/// `prepared_local_groups::a_cleanup_can_start_prepared_local_activities`.
#[tokio::test]
async fn cleanup_proving_the_delivered_request_runs_under_it() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "cleanup-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "prepared-cleanup").await;
    let task = claim(&app, "cleanup-worker").await;
    let (status, timer) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{timer}");
    let (status, requested) = request(&app, "POST", "/api/workflows/prepared-cleanup/cancel",
        json!({"reason":"stop","cleanup_timeout_seconds":60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let request_id = requested["cancellation_request"]["request_id"].clone();
    let resumed = claim(&app, "cleanup-worker").await;
    let (status, delivered) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", resumed["task_id"].as_str().unwrap()),
        json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"timer"}), "1.20").await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    let delivery = text_rows(&database,
        "SELECT id, event_type FROM workflow_history_events WHERE event_type='CooperativeCancellationDelivered'",
        "SELECT id, event_type FROM workflow_history_events WHERE event_type='CooperativeCancellationDelivered'",
        "SELECT id, event_type FROM workflow_history_events WHERE event_type='CooperativeCancellationDelivered'").await;
    let delivery = delivery[0].0.clone();

    let (status, forged) = prepare(&app, &resumed, 2, "forged",
        descriptor(json!({"cancellation_cleanup":{"request_id":request_id,"delivery_history_event_id":"01M9ZZZZZZZZZZZZZZZZZZZZZZ"}}))).await;
    assert_eq!((status, forged["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_cleanup_authority_mismatch")), "{forged}");

    let shape = descriptor(json!({"cancellation_cleanup":{"request_id":request_id,"delivery_history_event_id":delivery}}));
    let (status, cleanup) = prepare(&app, &resumed, 2, "cleanup", shape).await;
    assert_eq!(status, StatusCode::OK, "{cleanup}");
    assert_eq!(cleanup["cancellation_cleanup"]["request_id"], request_id, "{cleanup}");
    assert_eq!(cleanup["schedule_to_close_deadline_at"], cleanup["cancellation_cleanup"]["cleanup_deadline_at"], "{cleanup}");
    // With no heartbeat timeout, the cleanup deadline is its heartbeat
    // deadline, and no deadline or lease runs past it.
    assert_eq!(cleanup["heartbeat_deadline_at"], cleanup["cancellation_cleanup"]["cleanup_deadline_at"], "{cleanup}");
    let ceiling = chrono::DateTime::parse_from_rfc3339(cleanup["cancellation_cleanup"]["cleanup_deadline_at"].as_str().unwrap()).unwrap();
    for field in ["start_to_close_deadline_at", "lease_expires_at"] {
        let value = chrono::DateTime::parse_from_rfc3339(cleanup[field].as_str().unwrap_or_else(|| panic!("{field}: {cleanup}"))).unwrap();
        assert!(value <= ceiling, "{field}: {cleanup}");
    }
    let attempt = cleanup["activity_attempt_id"].clone();
    let (status, control) = operate(&app, &resumed, &attempt, "control", json!({"renew_lease":true})).await;
    assert_eq!((status, control["active"].clone(), control["renewed"].clone()), (StatusCode::OK, json!(true), json!(true)), "{control}");
    let (status, done) = operate(&app, &resumed, &attempt, "outcome", json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
    assert_eq!((status, done["event_type"].clone()), (StatusCode::OK, json!("ActivityCompleted")), "{done}");
    let types = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(!types.contains(&"ActivityCancelled".to_owned()), "{types:?}");
}

/// A worker that dies during a prepared local activity of a cleanup leaves time
/// for the next one, also in a short cleanup.
#[tokio::test]
async fn another_worker_finishes_the_local_activity_of_a_short_cleanup() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for worker in ["lost-worker", "next-worker"] {
        register(&app, worker, json!(["cooperative_cancellation", PREPARED])).await;
    }
    for (seconds, longest) in [(30, 15), (60, 20)] {
        let workflow = format!("short-cleanup-{seconds}");
        let run = start(&app, &workflow).await;
        let waits = claim(&app, "lost-worker").await;
        let (status, body) = finish_task(&app, &waits, json!([{"type":"start_timer","delay_seconds":3600}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"cleanup_timeout_seconds":seconds})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let request_id = body["cancellation_request"]["request_id"].clone();
        let task = claim(&app, "lost-worker").await;
        let (status, delivered) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                "request_id":request_id,"sequence":1,"call_kind":"timer"}), "1.20").await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
        let shape = descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}));
        let (status, first) = prepare(&app, &task, 2, &format!("first-{seconds}"), shape.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let attempt = first["activity_attempt_id"].clone();
        let (status, control) = operate(&app, &task, &attempt, "control", json!({"renew_lease":true})).await;
        assert_eq!((status, &control["renewed"]), (StatusCode::OK, &json!(true)), "{control}");
        let row = text_rows(&database, "SELECT lease_expires_at, id FROM activity_attempts WHERE status='running'",
            "SELECT to_char(lease_expires_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS.US'), id FROM activity_attempts WHERE status='running'",
            "SELECT CAST(lease_expires_at AS CHAR), id FROM activity_attempts WHERE status='running'").await;
        let ends = row[0].0.replace('T', " ").trim_end_matches('Z').trim_end_matches("+00:00").to_owned();
        let left = (chrono::NaiveDateTime::parse_from_str(&ends, "%Y-%m-%d %H:%M:%S%.f").unwrap().and_utc() - chrono::Utc::now()).num_seconds();
        assert!((longest - 4..=longest).contains(&left), "{seconds}: {left} seconds, {control}");

        lose(&database, &task, &attempt).await;
        let next = claim(&app, "next-worker").await;
        let (status, recovered) = recover(&app, &next, 2, shape.clone()).await;
        assert_eq!((status, &recovered["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{recovered}");
        let retried = claim(&app, "next-worker").await;
        let (status, second) = prepare(&app, &retried, 2, &format!("second-{seconds}"), shape).await;
        assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{second}");
        let (status, done) = operate(&app, &retried, &second["activity_attempt_id"], "outcome",
            json!({"report":{"outcome":"completed","result":envelope(Payload::Long(4))}})).await;
        assert_eq!((status, &done["event_type"]), (StatusCode::OK, &json!("ActivityCompleted")), "{done}");
        let (status, body) = finish_task(&app, &retried, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("cancelled")), "{body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(history.as_array().unwrap().last().unwrap()["payload"]["cancellation_cleanup"]["outcome"], "completed", "{history}");
    }
}

/// A claim issued with the policy capability admits a local
/// `wait_cancellation_completed` activity. The run's delivery waits for the
/// hosting worker's stop receipt, which resumes the run; a worker without
/// the capability cannot replay that run.
#[tokio::test]
async fn a_waiting_local_policy_holds_delivery_until_the_stop_receipt() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "policy-worker", json!(["cooperative_cancellation", PREPARED, "prepared_local_activity_cancellation_policies"])).await;
    let run = start(&app, "prepared-policy").await;
    let task = claim(&app, "policy-worker").await;
    let shape = descriptor(json!({"cancellation_policy":"wait_cancellation_completed"}));
    let (status, prepared) = prepare(&app, &task, 1, "first", shape).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let attempt = prepared["activity_attempt_id"].clone();
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let scheduled = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityScheduled").unwrap();
    assert_eq!(scheduled["payload"]["activity"]["cancellation_policy"], "wait_cancellation_completed", "{scheduled}");

    let (status, requested) = request(&app, "POST", "/api/workflows/prepared-policy/cancel", json!({"cleanup_timeout_seconds":60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    let request_id = requested["cancellation_request"]["request_id"].clone();
    let (_, fenced) = operate(&app, &task, &attempt, "control", json!({})).await;
    assert_eq!(fenced["fenced"], true, "{fenced}");
    let (status, held) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"local_activity"}), "1.20").await;
    assert_eq!((status, held["delivered"].clone(), held["reason"].clone()),
        (StatusCode::OK, json!(false), json!("cancellation_waiting_for_activity")), "{held}");

    // A worker without the policy capability cannot take the run over.
    register(&app, "legacy-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let (status, stopped) = operate(&app, &task, &attempt, "acknowledge-cancellation", json!({"request_id":request_id})).await;
    assert_eq!((status, stopped["acknowledged"].clone()), (StatusCode::OK, json!(true)), "{stopped}");
    let legacy = claim(&app, "legacy-worker").await;
    assert!(legacy.is_null(), "{legacy}");
    let resumed = claim(&app, "policy-worker").await;
    assert!(resumed.is_object(), "{resumed}");
    let (status, delivered) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", resumed["task_id"].as_str().unwrap()),
        json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"local_activity"}), "1.20").await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
}

/// Server #2095: the worker that ran the local activity is gone, and its lease
/// has ended. The next worker gets the cancellation at once.
#[tokio::test]
async fn a_lost_host_of_a_waiting_local_activity_does_not_hold_the_delivery() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let capabilities = json!(["cooperative_cancellation", PREPARED, "prepared_local_activity_cancellation_policies"]);
    register(&app, "lost-worker", capabilities.clone()).await;
    let run = start(&app, "lost-host").await;
    let task = claim(&app, "lost-worker").await;
    let (status, prepared) = prepare(&app, &task, 1, "first", descriptor(json!({"cancellation_policy":"wait_cancellation_completed"}))).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, requested) = request(&app, "POST", "/api/workflows/lost-host/cancel", json!({"cleanup_timeout_seconds":60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
    for table in ["workflow_tasks", "activity_attempts"] {
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='2020-01-02 03:04:05.000000' WHERE lease_expires_at IS NOT NULL"))).await;
    }
    register(&app, "next-worker", capabilities).await;
    let mut next = Value::Null;
    for _ in 0..200 {
        next = claim(&app, "next-worker").await;
        if next.is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(next.is_object(), "the next worker gets the run");
    let (status, delivered) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", next["task_id"].as_str().unwrap()),
        json!({"lease_owner":next["lease_owner"],"workflow_task_attempt":next["workflow_task_attempt"],
            "request_id":requested["cancellation_request"]["request_id"],"sequence":1,"call_kind":"local_activity"}), "1.20").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered} {history}");
}

// Server #2085: before the delivery, the prefix of a local activity accepts
// what a completion accepts.
#[tokio::test]
async fn a_local_prefix_is_accepted_before_a_cancellation_is_delivered() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "local-worker", json!(["cooperative_cancellation", PREPARED])).await;
    let run = start(&app, "local-cancelled").await;
    let task = claim(&app, "local-worker").await;
    let (status, body) = request(&app, "POST", "/api/workflows/local-cancelled/cancel", json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let commands = json!([{"type":"record_side_effect","result":envelope(Payload::Long(7))}, marker("before-local")]);
    let (status, receipt) = checkpoint(&app, &task, json!({"checkpoint_id":"local-1","start_sequence":1,"commands":commands}), "1.20").await;
    assert_eq!((status, receipt["checkpointed"].clone(), receipt["next_sequence"].clone()), (StatusCode::OK, json!(true), json!(3)), "{receipt}");
    let recorded = history_types(&run_history(&app, &run["workflow_id"], &run["run_id"]).await);
    assert!(recorded.ends_with(&["SideEffectRecorded".to_owned(), "VersionMarkerRecorded".to_owned()]), "{recorded:?}");
}

/// Another step ends while an attempt runs that gets a retry. The workflow may
/// wait for that step, so a worker gets a task at once. If it doesn't, the
/// worker acknowledges that the workflow waits, and the retry comes when due
/// (server#2410).
#[tokio::test]
async fn a_task_before_the_retry_is_due_ends_as_a_wait() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"retry-wait","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":["a"],"capabilities":["cooperative_cancellation", PREPARED]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let run = start(&app, "retry-wait").await;
    let first = claim(&app, "retry-wait").await;
    let schedule = || json!({"type":"schedule_activity","activity_type":"a","arguments":envelope(Payload::Array(vec![]))});
    let scheduled = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", first["task_id"].as_str().unwrap()),
        json!({"lease_owner":first["lease_owner"],"workflow_task_attempt":first["workflow_task_attempt"],"commands":[schedule(), schedule()]}), "1.20").await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = || async {
        let polled = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll",
            json!({"worker_id":"retry-wait","task_queue":"test","timeout_seconds":2}), "1.20").await;
        polled.1["task"].clone()
    };
    let (one, other) = (activity().await, activity().await);
    redrive::complete_activity(&app, &one).await;

    let task = claim(&app, "retry-wait").await;
    let shape = descriptor(json!({"retry_policy":{"max_attempts":2,"backoff_seconds":[3]}}));
    let (status, prepared) = prepare(&app, &task, 3, "first", shape.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    redrive::complete_activity(&app, &other).await;
    let (status, retried) = operate(&app, &task, &prepared["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"failed","message":"boom","exception_type":"Flaky"}})).await;
    assert_eq!((status, retried["event_type"].clone()), (StatusCode::OK, json!("ActivityRetryScheduled")), "{retried}");

    let early = claim(&app, "retry-wait").await;
    let (status, refused) = prepare(&app, &early, 3, "second", shape.clone()).await;
    assert_eq!((status, refused["reason"].clone()), (StatusCode::CONFLICT, json!("local_activity_retry_not_due")), "{refused}");
    let waited = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", early["task_id"].as_str().unwrap()),
        json!({"lease_owner":early["lease_owner"],"workflow_task_attempt":early["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}}), "1.20").await;
    assert_eq!((waited.0, waited.1["outcome"].clone()), (StatusCode::OK, json!("waiting_for_history")), "{}", waited.1);

    let mut due = Value::Null;
    for _ in 0..5 {
        due = claim(&app, "retry-wait").await;
        if !due.is_null() { break }
    }
    assert_eq!(due["workflow_task_attempt"], 1, "{due}");
    let (status, second) = prepare(&app, &due, 3, "second", shape).await;
    assert_eq!((status, second["attempt_number"].clone()), (StatusCode::OK, json!(2)), "{second}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(!history_types(&history).iter().any(|kind| kind == "WorkflowTaskFailed"), "{history}");
}
