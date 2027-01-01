//! An activity worker's stop acknowledgement after cooperative delivery.
//! Native cancels a retried activity's live attempt and task, so its worker
//! can acknowledge the stop; published Server 2.11.1 delivers to the
//! execution's first task instead (Workflow #923), which the shared fixture
//! records as a documented reference boundary.
use super::*;

pub(super) async fn acknowledge(app: &Router, task: &Value, attempt: &Value, owner: &Value, request_id: &Value) -> (StatusCode, Value) {
    request_protocol(app, "POST",
        &format!("/api/worker/activity-tasks/{}/acknowledge-cancellation", task.as_str().unwrap()),
        json!({"activity_attempt_id":attempt,"lease_owner":owner,"request_id":request_id}), "1.20").await
}

/// Whether a task row has this status.
async fn task_has_status(database: &TestDatabase, task: &Value, status: &str) -> bool {
    let sql = format!("SELECT COUNT(*) FROM workflow_tasks WHERE id='{}' AND status='{status}'", task.as_str().unwrap());
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await == 1
}

#[tokio::test]
async fn a_retried_activity_acknowledges_on_its_live_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    let started = start(&app, "retried-ack").await;
    let task = cooperative_poll(&app, "workflow").await;
    let scheduled = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"stop-activity",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":2,"backoff_seconds":[0]},
        "start_to_close_timeout":300}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let first = cooperative_poll(&app, "activity").await;
    let failed = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/fail", first["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":first["activity_attempt_id"],"lease_owner":first["lease_owner"],
            "failure":{"message":"retry me","type":"parity.retryable","non_retryable":false}}), "1.20").await;
    assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
    let second = cooperative_poll(&app, "activity").await;
    assert_ne!(second["task_id"], first["task_id"], "the retry has its own task");
    let requested = request(&app, "POST", "/api/workflows/retried-ack/cancel",
        json!({"reason":"stop the retry","cleanup_timeout_seconds":60})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let request_id = requested.1["cancellation_request"]["request_id"].clone();
    let resumed = cooperative_poll(&app, "workflow").await;
    let delivered = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", resumed["task_id"].as_str().unwrap()),
        json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"activity"}), "1.20").await;
    assert_eq!((delivered.0, delivered.1["delivered"].clone()), (StatusCode::OK, json!(true)), "{}", delivered.1);

    // The live task is cancelled and the earlier one keeps its outcome.
    assert!(task_has_status(&database, &second["task_id"], "cancelled").await, "live task cancelled");
    assert!(task_has_status(&database, &first["task_id"], "completed").await, "earlier task keeps its outcome");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let cancelled = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityCancelled").unwrap();
    assert_eq!(cancelled["payload"]["task"]["id"], second["task_id"], "{cancelled}");
    assert_eq!(cancelled["payload"]["activity_attempt"]["id"], second["activity_attempt_id"], "{cancelled}");

    // The earlier attempt is fenced; the live attempt acknowledges once.
    let stale = acknowledge(&app, &first["task_id"], &first["activity_attempt_id"], &first["lease_owner"], &request_id).await;
    assert_eq!((stale.0, stale.1["reason"].clone()),
        (StatusCode::CONFLICT, json!("activity_cancellation_acknowledgement_fence_mismatch")), "{}", stale.1);
    let acknowledged = acknowledge(&app, &second["task_id"], &second["activity_attempt_id"], &second["lease_owner"], &request_id).await;
    assert_eq!((acknowledged.0, acknowledged.1["acknowledged"].clone(), acknowledged.1["duplicate"].clone()),
        (StatusCode::OK, json!(true), json!(false)), "{}", acknowledged.1);
    let repeated = acknowledge(&app, &second["task_id"], &second["activity_attempt_id"], &second["lease_owner"], &request_id).await;
    assert_eq!((repeated.0, repeated.1["duplicate"].clone(), repeated.1["history_event_id"].clone()),
        (StatusCode::OK, json!(true), acknowledged.1["history_event_id"].clone()), "{}", repeated.1);
    runtime.close().await;
    database.remove().await;
}

/// The bridge's refused delivery (`DefaultWorkflowTaskBridge::deliverCancellation`
/// over `CooperativeCancellationDelivery::validate`), as published PHP answers
/// it under 409, without the capability map.
pub(super) fn refused_delivery(task: &Value, run_id: &Value, reason: &str) -> Value {
    json!({"delivered":false,"task_id":task["task_id"],"workflow_run_id":run_id,"request_id":null,"sequence":null,
        "call_kind":null,"sequence_span":null,"operation_sequence":null,"operation_sequence_span":null,
        "reason":reason,"protocol_version":"1.20"})
}

pub(super) async fn deliver_at(app: &Router, task: &Value, request_id: &Value, sequence: i64, kind: &str) -> (StatusCode, Value) {
    let (status, mut body) = request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":request_id,"sequence":sequence,"call_kind":kind}), "1.20").await;
    let capabilities = body.as_object_mut().and_then(|body| body.remove("server_capabilities"));
    assert!(capabilities.is_some_and(|map| map.is_object()), "every delivery answer carries the worker envelope: {body}");
    (status, body)
}

/// A run whose activity at sequence 1 completed before the request and whose
/// timer at sequence 2 is still pending, with the request's workflow task
/// claimed. Returns the run, the claimed task and the request id.
async fn resolved_activity_then_timer(app: &Router, workflow: &str) -> (Value, Value, Value) {
    register_cooperative(app).await;
    let started = start(app, workflow).await;
    let task = cooperative_poll(app, "workflow").await;
    let scheduled = finish_task(app, &task, json!([{"type":"schedule_activity","activity_type":"stop-activity",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":1,"backoff_seconds":[]},
        "start_to_close_timeout":300}])).await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = cooperative_poll(app, "activity").await;
    let completed = request_protocol(app, "POST",
        &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
            "result":envelope(Payload::String("done".into()))}), "1.20").await;
    assert_eq!(completed.0, StatusCode::OK, "{}", completed.1);
    let resumed = cooperative_poll(app, "workflow").await;
    let timer = finish_task(app, &resumed, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(timer.0, StatusCode::OK, "{}", timer.1);
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason":"stop after the activity","cleanup_timeout_seconds":60})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    let claimed = cooperative_poll(app, "workflow").await;
    assert_eq!(claimed["cancellation_request"]["request_id"], requested.1["cancellation_request"]["request_id"], "{claimed}");
    (started, claimed, requested.1["cancellation_request"]["request_id"].clone())
}

// Published Workflow 2.11.1 validates an authored activity boundary against
// its typed history before cancelling anything
// (CooperativeCancellationDelivery::validateCallBoundary): another call's
// sequence is a shape mismatch, and an activity that resolved before the
// request is not eligible. Neither refusal records a delivery, and the
// request can still be delivered at its real boundary.
#[tokio::test]
async fn an_activity_delivery_is_refused_at_a_resolved_activity_or_another_calls_sequence() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, task, request_id) = resolved_activity_then_timer(&app, "resolved-activity").await;
    let run_id = &started["run_id"];
    let before = run_history(&app, &started["workflow_id"], run_id).await;
    let undelivered = "SELECT COUNT(*) FROM workflow_runs WHERE cancellation_request_command_id IS NOT NULL AND cancellation_delivery_sequence IS NULL AND cancellation_delivered_at IS NULL";
    assert_eq!(task_retry::rows(&database, undelivered).await, 1);

    let resolved = deliver_at(&app, &task, &request_id, 1, "activity").await;
    assert_eq!(untimed(resolved), (StatusCode::CONFLICT, refused_delivery(&task, run_id, "cancellation_delivery_not_eligible")));
    let timer_sequence = deliver_at(&app, &task, &request_id, 2, "activity").await;
    assert_eq!(untimed(timer_sequence), (StatusCode::CONFLICT, refused_delivery(&task, run_id, "cancellation_delivery_shape_mismatch")));
    let activity_sequence = deliver_at(&app, &task, &request_id, 1, "timer").await;
    assert_eq!(untimed(activity_sequence), (StatusCode::CONFLICT, refused_delivery(&task, run_id, "cancellation_delivery_shape_mismatch")));
    let beyond = deliver_at(&app, &task, &request_id, 4, "activity").await;
    assert_eq!(untimed(beyond), (StatusCode::CONFLICT, refused_delivery(&task, run_id, "cancellation_delivery_sequence_mismatch")));

    // Nothing was delivered or cancelled.
    assert_eq!(run_history(&app, &started["workflow_id"], run_id).await, before);
    assert_eq!(task_retry::rows(&database, undelivered).await, 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM activity_executions WHERE status='completed'").await, 1);
    let duplicate = request(&app, "POST", "/api/workflows/resolved-activity/cancel", json!({})).await;
    assert_eq!((duplicate.0, duplicate.1["duplicate"].clone()), (StatusCode::OK, json!(true)), "{}", duplicate.1);
    assert_eq!((duplicate.1["cancellation_request"]["delivery_sequence"].clone(),
        duplicate.1["cancellation_request"]["delivered_at"].clone()), (Value::Null, Value::Null), "{}", duplicate.1);

    // The pending timer still takes the delivery.
    let delivered = deliver_at(&app, &task, &request_id, 2, "timer").await;
    assert_eq!((delivered.0, delivered.1["delivered"].clone(), delivered.1["sequence"].clone()),
        (StatusCode::OK, json!(true), json!(2)), "{}", delivered.1);
    let history = run_history(&app, &started["workflow_id"], run_id).await;
    let events = history.as_array().unwrap();
    assert_eq!(&events[..before.as_array().unwrap().len()], before.as_array().unwrap().as_slice());
    let appended: Vec<_> = events[before.as_array().unwrap().len()..].iter().map(|event| event["event_type"].clone()).collect();
    assert_eq!(appended, [json!("TimerCancelled"), json!("CooperativeCancellationDelivered")], "{history}");
    runtime.close().await;
    database.remove().await;
}

// The next sequence may be a call the workflow has not authored yet, so it
// takes an activity delivery without typed history, as published PHP does.
#[tokio::test]
async fn an_activity_delivery_at_the_next_sequence_needs_no_authored_activity() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, task, request_id) = resolved_activity_then_timer(&app, "next-activity").await;
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let delivered = deliver_at(&app, &task, &request_id, 3, "activity").await;
    assert_eq!((delivered.0, delivered.1["delivered"].clone(), delivered.1["sequence"].clone(), delivered.1["call_kind"].clone()),
        (StatusCode::OK, json!(true), json!(3), json!("activity")), "{}", delivered.1);
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let appended: Vec<_> = history.as_array().unwrap()[before.as_array().unwrap().len()..].iter()
        .map(|event| event["event_type"].clone()).collect();
    assert_eq!(appended, [json!("CooperativeCancellationDelivered")], "{history}");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 1);
    runtime.close().await;
    database.remove().await;
}

/// Registers the cooperative `cleanup-worker` on protocol 1.20.
async fn register_cooperative(app: &Router) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":["stop-activity"],
            "capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

/// Starts a run whose first command schedules `stop-activity` with `options`,
/// leases the activity and requests the run's cancellation. Returns the run,
/// the leased activity task and the request id.
pub(super) async fn cancel_with_policy(app: &Router, workflow: &str, options: Value) -> (Value, Value, Value) {
    register_cooperative(app).await;
    let started = start(app, workflow).await;
    let task = cooperative_poll(app, "workflow").await;
    let mut command = json!({"type":"schedule_activity","activity_type":"stop-activity",
        "arguments":envelope(Payload::Array(vec![])),"start_to_close_timeout":300});
    for (field, value) in options.as_object().unwrap() {
        command[field] = value.clone();
    }
    // An explicit activity policy needs protocol 1.20 and a cooperative claim.
    let scheduled = request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(&task, json!([command])), "1.20").await;
    assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
    let activity = cooperative_poll(app, "activity").await;
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason":"stop","cleanup_timeout_seconds":60})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    assert_eq!(activity["run_id"], started["run_id"], "{workflow}: the activity runs: {activity}");
    (started, activity, requested.1["cancellation_request"]["request_id"].clone())
}

pub(super) async fn deliver(app: &Router, task: &Value, request_id: &Value) -> (StatusCode, Value) {
    request_protocol(app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":request_id,"sequence":1,"call_kind":"activity"}), "1.20").await
}

// `wait_cancellation_completed` holds a whole-run delivery until the live
// attempt's worker acknowledges the stop, as PHP Core's
// ActivityCancellationWait does (Server #958).
#[tokio::test]
async fn a_waiting_activity_holds_the_run_delivery_until_its_stop_is_acknowledged() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, activity, request_id) = cancel_with_policy(&app, "wait-for-stop",
        json!({"cancellation_policy":"wait_cancellation_completed"})).await;
    let first = cooperative_poll(&app, "workflow").await;
    let (status, held) = deliver(&app, &first, &request_id).await;
    assert_eq!(status, StatusCode::OK, "{held}");
    assert_eq!((&held["delivered"], &held["reason"], &held["claim_released"]),
        (&json!(false), &json!("cancellation_waiting_for_activity"), &json!(true)), "{held}");
    assert!(task_has_status(&database, &activity["task_id"], "cancelled").await, "the live attempt is cancelled");
    assert!(task_has_status(&database, &first["task_id"], "completed").await, "the claim is released");
    // Nothing resumes the run before the stop receipt.
    assert_eq!(cooperative_poll(&app, "workflow").await, Value::Null);

    let acknowledged = acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"], &activity["lease_owner"], &request_id).await;
    assert_eq!((acknowledged.0, acknowledged.1["acknowledged"].clone()), (StatusCode::OK, json!(true)), "{}", acknowledged.1);
    let repeated = acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"], &activity["lease_owner"], &request_id).await;
    assert_eq!(repeated.1["duplicate"], true, "{}", repeated.1);

    // One resumed task delivers; a duplicate receipt made no second one.
    let resumed = cooperative_poll(&app, "workflow").await;
    assert!(resumed.is_object(), "the stop receipt resumes the run");
    let (status, delivered) = deliver(&app, &resumed, &request_id).await;
    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
    // Payloads read as text on each engine (PostgreSQL stores json, which
    // has no LIKE), then counted here.
    let run = started["run_id"].as_str().unwrap();
    let payloads = text_rows(&database,
        &format!("SELECT id, payload FROM workflow_tasks WHERE workflow_run_id='{run}'"),
        &format!("SELECT id::text, payload::text FROM workflow_tasks WHERE workflow_run_id='{run}'"),
        &format!("SELECT CAST(id AS CHAR), CAST(payload AS CHAR) FROM workflow_tasks WHERE workflow_run_id='{run}'")).await;
    let resumes = payloads.iter().filter(|(_, payload)| payload.contains("activity_cancellation_acknowledged")).count();
    assert_eq!(resumes, 1, "{payloads:?}");
    runtime.close().await;
    database.remove().await;
}

/// Ends the running attempt by its time limit, and waits until the Server has
/// done so.
pub(super) async fn time_out_attempt(database: &TestDatabase) {
    database.execute("UPDATE activity_executions SET close_deadline_at='2020-01-02 03:04:05.000000' WHERE status='running'").await;
    for _ in 0..200 {
        if task_retry::rows(database, "SELECT COUNT(*) FROM activity_attempts WHERE status='running'").await == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the attempt still runs");
}

/// Server #2165: a run is cancelled while its activity waits for the next
/// attempt. Nobody is left to report a stop, so the delivery is final at
/// once, and the activity isn't tried again.
#[tokio::test]
async fn an_activity_between_two_attempts_has_no_stop_to_wait_for() {
    for timed_out in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register_cooperative(&app).await;
        start(&app, "between-attempts").await;
        let task = cooperative_poll(&app, "workflow").await;
        let scheduled = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
            completion(&task, json!([{"type":"schedule_activity","activity_type":"stop-activity",
                "arguments":envelope(Payload::Array(vec![])),"start_to_close_timeout":300,
                "cancellation_policy":"wait_cancellation_completed","retry_policy":{"max_attempts":5,"backoff_seconds":[60]}}])), "1.20").await;
        assert_eq!(scheduled.0, StatusCode::OK, "{}", scheduled.1);
        let activity = cooperative_poll(&app, "activity").await;
        if timed_out {
            time_out_attempt(&database).await;
        } else {
            let failed = request_protocol(&app, "POST",
                &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
                json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
                    "failure":{"message":"refused","type":"ConnectionError"}}), "1.20").await;
            assert_eq!(failed.0, StatusCode::OK, "{}", failed.1);
        }
        let requested = request(&app, "POST", "/api/workflows/between-attempts/cancel",
            json!({"reason":"stop","cleanup_timeout_seconds":60})).await;
        assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
        let claimed = cooperative_poll(&app, "workflow").await;
        let (status, delivered) = deliver(&app, &claimed, &requested.1["cancellation_request"]["request_id"]).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "timed out: {timed_out}: {delivered}");
        database.execute("UPDATE workflow_tasks SET available_at='2020-01-02 03:04:05.000000' WHERE task_type='activity' AND status='ready'").await;
        assert_eq!(cooperative_poll(&app, "activity").await, Value::Null, "a cancelled activity isn't tried again");
        runtime.close().await;
        database.remove().await;
    }
}

/// Server #2165: an activity that finishes before it observes the run's
/// cancellation reports a result, not an acknowledgement. The result is
/// refused, and it is also the stop: the run goes on to its cleanup.
#[tokio::test]
async fn a_refused_result_is_the_stop_that_a_run_cancellation_waits_for() {
    use super::scope_execution::{Outcome, report};
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (workflow, outcome, held_first) in [("completed-late", Outcome::Complete, true), ("failed-late", Outcome::Fail, true),
        ("completed-before-the-delivery", Outcome::Complete, false)]
    {
        let (run, activity, request_id) = cancel_with_policy(&app, workflow, json!({"cancellation_policy":"wait_cancellation_completed"})).await;
        let mut turn = cooperative_poll(&app, "workflow").await;
        if held_first {
            let (status, held) = deliver(&app, &turn, &request_id).await;
            assert_eq!((status, &held["reason"]), (StatusCode::OK, &json!("cancellation_waiting_for_activity")), "{workflow}: {held}");
            assert_eq!(cooperative_poll(&app, "workflow").await, Value::Null, "{workflow}: nothing wakes the run before the stop");
        }
        let (status, refused) = report(&app, &activity, outcome).await;
        if held_first {
            assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{workflow}: {refused}");
            let (status, repeated) = report(&app, &activity, outcome).await;
            assert_eq!((status, &repeated["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{workflow}: {repeated}");
            let (status, late) = acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"], &activity["lease_owner"], &request_id).await;
            assert_eq!((status, &late["duplicate"]), (StatusCode::OK, &json!(true)), "{workflow}: {late}");
            turn = cooperative_poll(&app, "workflow").await;
            assert_eq!((&turn["resume_source_kind"], &turn["workflow_command_id"]),
                (&json!("activity_cancellation_acknowledged"), &request_id), "{workflow}: {turn}");
        } else {
            // Nothing has cancelled the attempt yet, so its result counts.
            assert_eq!(status, StatusCode::OK, "{workflow}: {refused}");
        }
        let (status, delivered) = deliver(&app, &turn, &request_id).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {delivered}");
        // The cleanup ends the run, so the next worker registration doesn't get its task again.
        let (status, ended) = finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {ended}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let stops: Vec<&Value> = history.as_array().unwrap().iter()
            .filter(|event| event["event_type"] == "ActivityCancellationAcknowledged").map(|event| &event["payload"]).collect();
        assert_eq!(stops.len(), usize::from(held_first), "{workflow}: {history}");
        for stop in stops {
            assert_eq!((&stop["evidence_source"], &stop["callback_state"], &stop["request_id"], &stop["received_after_deadline"]),
                (&json!("activity_result"), &json!("stopped"), &request_id, &json!(false)), "{workflow}: {stop}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// An explicit `abandon` is admitted with a finite schedule_to_close_timeout
// (Server #971), and refused without one, as Core's normalizer refuses it.
// An explicit policy from a claim without the cooperative capability is
// refused before anything else.
#[tokio::test]
async fn an_explicit_abandon_needs_a_deadline_and_a_cooperative_claim() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_cooperative(&app).await;
    start(&app, "abandon-admitted").await;
    let task = cooperative_poll(&app, "workflow").await;
    let abandon = |schedule_to_close: Value| {
        let mut command = json!({"type":"schedule_activity","activity_type":"stop-activity",
            "arguments":envelope(Payload::Array(vec![])),"start_to_close_timeout":300,"cancellation_policy":"abandon"});
        if !schedule_to_close.is_null() {
            command["schedule_to_close_timeout"] = schedule_to_close;
        }
        json!([command])
    };
    let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
    let unbounded = published_schemas::refusing("abandon without schedule_to_close_timeout",
        request_protocol(&app, "POST", &path, completion(&task, abandon(Value::Null)), "1.20")).await;
    assert_eq!((unbounded.0, unbounded.1["reason"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("validation_failed")), "{}", unbounded.1);
    assert_eq!(unbounded.1["errors"]["commands.0.schedule_to_close_timeout"],
        json!(["An abandoned remote activity requires a finite schedule_to_close_timeout."]));
    let admitted = request_protocol(&app, "POST", &path, completion(&task, abandon(json!(600))), "1.20").await;
    assert_eq!(admitted.0, StatusCode::OK, "{}", admitted.1);
    assert_eq!(task_retry::rows(&database,
        "SELECT COUNT(*) FROM activity_executions WHERE status='pending' AND schedule_to_close_deadline_at IS NOT NULL").await, 1);

    // A worker without the capability claims on protocol 1.20.
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"plain-worker","task_queue":"test","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":["stop-activity"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    start(&app, "abandon-uncapable").await;
    let (status, claimed) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"plain-worker","task_queue":"test","timeout_seconds":0}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let task = &claimed["task"];
    let uncapable = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(task, abandon(json!(600))), "1.20").await;
    assert_eq!((uncapable.0, uncapable.1["unavailable"].clone()), (StatusCode::CONFLICT, json!(["worker_claim_capability"])), "{}", uncapable.1);
    runtime.close().await;
    database.remove().await;
}

/// Server #2095: a worker that is alive and still stopping keeps the wait
/// going with its heartbeats. Once they are missing, the wait ends.
#[tokio::test]
async fn heartbeats_of_a_stopping_activity_keep_the_cancellation_waiting() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, activity, request_id) = cancel_with_policy(&app, "still-stopping",
        json!({"cancellation_policy":"wait_cancellation_completed","heartbeat_timeout":3})).await;
    let (status, held) = deliver(&app, &cooperative_poll(&app, "workflow").await, &request_id).await;
    assert_eq!((status, &held["reason"]), (StatusCode::OK, &json!("cancellation_waiting_for_activity")), "{held}");
    let shown = request(&app, "GET", "/api/workflows/still-stopping/debug", Value::Null).await.1;
    let reason = shown["execution"]["liveness_reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("activity stop-activity (attempt 1) has stopped, at the latest until"), "{reason}");
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    for _ in 0..8 {
        let (status, beat) = request_protocol(&app, "POST", &format!("/api/worker/activity-tasks/{}/heartbeat", activity["task_id"].as_str().unwrap()),
            json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"]}), "1.20").await;
        assert_eq!((status, &beat["cancel_requested"], &beat["heartbeat_recorded"], &beat["lease_expires_at"]),
            (StatusCode::OK, &json!(true), &json!(false), &Value::Null), "{beat}");
        assert_eq!(cooperative_poll(&app, "workflow").await, Value::Null, "the activity is still stopping");
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    assert_eq!(run_history(&app, &started["workflow_id"], &started["run_id"]).await, before, "a heartbeat records nothing");
    let mut turn = Value::Null;
    for _ in 0..200 {
        turn = cooperative_poll(&app, "workflow").await;
        if turn.is_object() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(turn["resume_source_kind"], "activity_cancellation_acknowledged", "{turn}");
    let (status, delivered) = deliver(&app, &turn, &request_id).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let stop = history.as_array().unwrap().iter().find(|event| event["event_type"] == "ActivityCancellationAcknowledged").unwrap();
    assert_eq!(stop["payload"]["evidence_source"], "heartbeat_timeout", "{stop}");
    runtime.close().await;
    database.remove().await;
}

/// Server #2095: the activity's worker has no cooperative cancellation, so it
/// can't acknowledge the stop. The run gets its cancellation after the
/// activity's own result, and also when the worker never answers.
#[tokio::test]
async fn a_worker_that_cannot_acknowledge_does_not_take_the_cleanup() {
    use super::scope_execution::{Outcome, report};
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let registered = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"plain-worker","task_queue":"plain","runtime":"php",
        "supported_workflow_types":[],"supported_activity_types":["stop-activity"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    register_cooperative(&app).await;
    for (workflow, outcome, evidence) in [("plain-returns", Some(Outcome::Complete), "activity_result"), ("plain-throws", Some(Outcome::Fail), "activity_result"),
        ("plain-silent", None, "start_to_close_timeout")]
    {
        let run = start(&app, workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"stop-activity","queue":"plain",
            "arguments":envelope(Payload::Array(vec![])),"start_to_close_timeout":if outcome.is_some() { 300 } else { 2 },
            "cancellation_policy":"wait_cancellation_completed"}])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        let (status, claimed) = request_protocol(&app, "POST", "/api/worker/activity-tasks/poll",
            json!({"worker_id":"plain-worker","task_queue":"plain","timeout_seconds":0}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {claimed}");
        let activity = &claimed["task"];
        let (status, requested) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"), json!({"cleanup_timeout_seconds":60})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{workflow}: {requested}");
        let request_id = &requested["cancellation_request"]["request_id"];
        let (status, held) = deliver(&app, &cooperative_poll(&app, "workflow").await, request_id).await;
        assert_eq!((status, &held["reason"]), (StatusCode::OK, &json!("cancellation_waiting_for_activity")), "{workflow}: {held}");
        let (status, refused) = acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"], &activity["lease_owner"], request_id).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("activity_cancellation_acknowledgement_not_supported")), "{workflow}: {refused}");
        if let Some(outcome) = outcome {
            let (status, refused) = report(&app, activity, outcome).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{workflow}: {refused}");
        }
        let mut turn = Value::Null;
        for _ in 0..200 {
            turn = cooperative_poll(&app, "workflow").await;
            if turn.is_object() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let (status, delivered) = deliver(&app, &turn, request_id).await;
        assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {delivered}");
        let (status, ended) = finish_task(&app, &turn, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {ended}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let stops: Vec<&Value> = history.as_array().unwrap().iter()
            .filter(|event| event["event_type"] == "ActivityCancellationAcknowledged").map(|event| &event["payload"]["evidence_source"]).collect();
        assert_eq!(stops, [evidence], "{workflow}: {history}");
    }
    runtime.close().await;
    database.remove().await;
}
