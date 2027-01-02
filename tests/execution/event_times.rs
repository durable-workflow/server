//! Several Servers can share a database, and their clocks differ. In a run's
//! history the times never go back all the same: the SDKs refuse a history in
//! which a cancellation is older than what it follows from. Here the last event
//! of each run lies two seconds ahead before every step, as a Server with a
//! faster clock would have written it.
use super::steps_before_cancellation::{cancel, claim, clean, closes_cancelled, completes, delivers, opens, worker};
use super::*;
use chrono::{DateTime, Duration, Utc};

/// The last event of each open run moves two seconds into the future.
async fn ahead(database: &TestDatabase) {
    ahead_by(database, 2).await;
}

async fn ahead_by(database: &TestDatabase, seconds: i64) {
    let at = (Utc::now() + Duration::seconds(seconds)).format("%Y-%m-%d %H:%M:%S%.6f");
    for sql in [
        format!("UPDATE workflow_history_events SET recorded_at='{at}' WHERE recorded_at<'{at}' AND EXISTS (SELECT 1 FROM workflow_runs r \
            WHERE r.id=workflow_history_events.workflow_run_id AND r.closed_at IS NULL AND r.last_history_sequence=workflow_history_events.sequence)"),
        format!("UPDATE workflow_runs SET last_event_at='{at}' WHERE closed_at IS NULL AND last_event_at<'{at}'"),
    ] {
        database.execute(sqlx::AssertSqlSafe(sql)).await;
    }
}

fn time(value: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value.as_str().unwrap_or_else(|| panic!("no time: {value}"))).unwrap().to_utc()
}

/// The comparisons that the SDKs make. Returns how many there were.
fn in_order(history: &Value) -> usize {
    let events = history.as_array().unwrap();
    for pair in events.windows(2) {
        assert!(time(&pair[1]["timestamp"]) >= time(&pair[0]["timestamp"]), "{} is older than {}", pair[1], pair[0]);
    }
    let mut compared = 0;
    let mut no_earlier = |later: &Value, earlier: &Value, event: &Value| {
        assert!(time(later) >= time(earlier), "{later} is before {earlier}: {event}\n{history}");
        compared += 1;
    };
    let last = |index: usize, kind: &str| events[..index].iter().rev().find(|event| event["event_type"] == kind);
    for (index, event) in events.iter().enumerate() {
        let payload = &event["payload"];
        for context in [&payload["cancellation"], &payload["cancellation"]["root_context"]] {
            if context["requested_at"].is_string() {
                no_earlier(&event["timestamp"], &context["requested_at"], event);
                assert!(time(&context["cleanup_deadline_at"]) > time(&context["requested_at"]), "no time for the cleanup: {event}");
            }
        }
        if event["event_type"] == "TimerScheduled" {
            no_earlier(&payload["fire_at"], &event["timestamp"], event);
        }
        if event["event_type"] == "ActivityCancellationAcknowledged" {
            no_earlier(&payload["acknowledged_at"], &last(index, "ActivityCancelled").unwrap()["timestamp"], event);
        }
        for cleanup in [&payload["cancellation_cleanup"], &payload["timeout_cleanup"]] {
            if cleanup["finished_at"].is_string() {
                no_earlier(&event["timestamp"], &cleanup["finished_at"], event);
            }
        }
    }
    compared
}

/// Each time in a payload that came into the run after `since`. These times come
/// from the event, whose run is an hour ahead. Only what is due goes by this
/// Server's own clock, and when a task went into its queue.
fn of_its_event(history: &Value, since: DateTime<Utc>) {
    fn visit(name: &str, value: &Value, event: &Value, since: DateTime<Utc>) {
        match value {
            Value::Object(fields) => fields.iter().for_each(|(name, value)| visit(name, value, event, since)),
            Value::Array(values) => values.iter().for_each(|value| visit(name, value, event, since)),
            Value::String(text) => {
                let Ok(at) = DateTime::parse_from_rfc3339(text) else { return };
                let own = name.ends_with("deadline_at") || ["lease_expires_at", "available_at", "retry_available_at", "last_dispatched_at", "last_dispatch_attempt_at"].contains(&name);
                assert!(own || at.to_utc() <= since || at.to_utc() > since + Duration::minutes(50), "{name} has this Server's time: {event}");
            }
            _ => {}
        }
    }
    for event in history.as_array().unwrap() {
        visit("payload", &event["payload"], event, since);
    }
}

/// The workflow's next task, whose timer may still have to fire.
async fn turn(app: &Router, run: &Value) -> Value {
    for _ in 0..200 {
        let task = cooperative_poll(app, "workflow").await;
        if task.is_object() {
            assert_eq!(&task["run_id"], run, "{task}");
            return task;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("no task in time")
}

#[tokio::test]
async fn every_step_comes_after_the_one_of_a_faster_clock() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "steps").await["run_id"].clone();
    let local = json!({"type":"record_local_activity","activity_type":"local","arguments":envelope(Payload::Array(vec![])),
        "outcome":"completed","result":envelope(Payload::Long(1)),
        "attempts":[{"attempt_id":"only","attempt_number":1,"outcome":"completed","duration_ms":5}]});
    ahead(&database).await;
    completes(&app, &claim(&app, &run).await, json!([local, clean()])).await;
    ahead(&database).await;
    let activity = cooperative_poll(&app, "activity").await;
    ahead(&database).await;
    redrive::complete_activity(&app, &activity).await;
    ahead(&database).await;
    let began = std::time::Instant::now();
    completes(&app, &claim(&app, &run).await, json!([{"type":"start_timer","delay_seconds":1}])).await;
    let task = turn(&app, &run).await;
    assert!(began.elapsed().as_secs() >= 2, "the timer starts with its event");
    ahead(&database).await;
    completes(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await;
    ahead(&database).await;
    let (status, body) = request(&app, "POST", "/api/workflows/steps/signal/go", json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    ahead(&database).await;
    completes(&app, &claim(&app, &run).await, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(in_order(&run_history(&app, &json!("steps"), &run).await), 1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cancellation_comes_after_the_steps_of_a_faster_clock() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "cancelled").await["run_id"].clone();
    let task = claim(&app, &run).await;
    ahead(&database).await;
    let scope = opens(&app, &task, 1, "root", false).await;
    completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600,"cancellation_scope_id":scope}])).await;
    ahead(&database).await;
    let request_id = cancel(&app, &database, "cancelled").await;
    let task = claim(&app, &run).await;
    let history = run_history(&app, &json!("cancelled"), &run).await;
    let requested = |kind: &str| history.as_array().unwrap().iter().find(|event| event["event_type"] == kind).unwrap()["payload"].clone();
    assert_eq!(task["cancellation_request"]["requested_at"], requested("CooperativeCancellationRequested")["cancellation"]["requested_at"]);
    let asked = requested("CancellationScopeRequested");
    for route in ["prepare", "deliver"] {
        ahead(&database).await;
        let (status, body) = steps_before_cancellation::call(&app, &task, &format!("cancellation-scopes/{route}"),
            json!({"scope_id":scope,"request_id":asked["request_id"],"sequence":2,"call_kind":"timer"})).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
    }
    ahead(&database).await;
    delivers(&app, &task, &request_id, 3).await;
    ahead(&database).await;
    completes(&app, &task, json!([{"type":"start_timer","delay_seconds":1}])).await;
    let task = turn(&app, &run).await;
    let claimed = &task["cancellation_request"];
    assert!(time(&claimed["delivered_at"]) >= time(&claimed["requested_at"]), "{claimed}");
    ahead(&database).await;
    closes_cancelled(&app, &task).await;
    let history = run_history(&app, &json!("cancelled"), &run).await;
    let delivered = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CooperativeCancellationDelivered").unwrap();
    assert!(time(&delivered["timestamp"]) >= time(&claimed["delivered_at"]), "{claimed}: {delivered}");
    assert!(in_order(&history) >= 8, "{history}");
    runtime.close().await;
    database.remove().await;
}

// The parent's history is ahead, not the child's. The child names the parent's
// request, so that one comes first.
#[tokio::test]
async fn a_childs_cancellation_comes_after_its_parents_request() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let parent = start(&app, "parent").await["run_id"].clone();
    completes(&app, &claim(&app, &parent).await, json!([{"type":"start_child_workflow","workflow_type":"echo","workflow_id":"child",
        "cancellation_policy":"wait_cancellation_completed","arguments":envelope(Payload::Array(vec![]))}])).await;
    let child = cooperative_poll(&app, "workflow").await;
    let run = child["run_id"].clone();
    completes(&app, &child, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    ahead(&database).await;
    database.execute("UPDATE workflow_runs SET last_event_at=NULL WHERE workflow_instance_id='child'").await;
    let request_id = cancel(&app, &database, "parent").await;
    let task = claim(&app, &parent).await;
    let (status, body) = steps_before_cancellation::call(&app, &task, "deliver-cancellation",
        json!({"request_id":request_id,"sequence":1,"call_kind":"child"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim(&app, &run).await;
    delivers(&app, &task, &task["cancellation_request"]["request_id"], 1).await;
    closes_cancelled(&app, &task).await;
    let history = run_history(&app, &json!("child"), &run).await;
    let requested = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CooperativeCancellationRequested").unwrap();
    assert!(time(&requested["timestamp"]) > Utc::now() + Duration::seconds(1), "the request has the parent's time: {requested}");
    in_order(&run_history(&app, &json!("parent"), &parent).await);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_activitys_stop_comes_after_its_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (run, activity, request_id) = activity_cancellation_ack::cancel_with_policy(&app, "stopped",
        json!({"cancellation_policy":"wait_cancellation_completed"})).await;
    let task = claim(&app, &run["run_id"]).await;
    ahead(&database).await;
    let (status, body) = activity_cancellation_ack::deliver(&app, &task, &request_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    ahead(&database).await;
    let (status, body) = activity_cancellation_ack::acknowledge(&app, &activity["task_id"], &activity["activity_attempt_id"],
        &activity["lease_owner"], &request_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &json!("stopped"), &run["run_id"]).await;
    assert!(history.as_array().unwrap().iter().any(|event| event["event_type"] == "ActivityCancellationAcknowledged"), "{history}");
    in_order(&history);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_timeouts_cleanup_comes_after_the_steps_of_a_faster_clock() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    timeout_cleanup::cleanup_worker(&app, "cleanup-worker", true).await;
    let run = timeout_cleanup::start_opted_in(&app, "timed-out").await["run_id"].clone();
    completes(&app, &claim(&app, &run).await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    ahead(&database).await;
    timeout_cleanup::wait_for(&app, "timed-out", &run, "WorkflowTimeoutCleanupStarted").await;
    let task = turn(&app, &run).await;
    ahead(&database).await;
    timeout_cleanup::deliver(&app, &task).await;
    ahead(&database).await;
    completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert!(in_order(&run_history(&app, &json!("timed-out"), &run).await) >= 3);
    runtime.close().await;
    database.remove().await;
}

// The run's last event is later than its time limit, which this Server's clock
// hasn't reached. So a request has less than no time left for a cleanup.
#[tokio::test]
async fn a_cleanups_deadline_comes_after_its_request() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    timeout_cleanup::cleanup_worker(&app, "cleanup-worker", true).await;
    for (workflow, requested) in [("limit", "WorkflowTimeoutCleanupStarted"), ("run", "CooperativeCancellationRequested"), ("scope", "CancellationScopeRequested")] {
        let run = timeout_cleanup::start_opted_in(&app, workflow).await["run_id"].clone();
        let task = claim(&app, &run).await;
        let scope = if workflow == "scope" { opens(&app, &task, 1, "root", false).await } else { String::new() };
        ahead_by(&database, 3600).await;
        match workflow {
            "limit" => {
                completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
                timeout_cleanup::wait_for(&app, workflow, &run, requested).await;
                let task = turn(&app, &run).await;
                timeout_cleanup::deliver(&app, &task).await;
                completes(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
            }
            "run" => {
                completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
                cancel(&app, &database, workflow).await;
            }
            _ => {
                completes(&app, &task, json!([{"type":"request_scope_cancellation","scope_id":scope,"reason":"stop","cleanup_timeout_seconds":300},
                    {"type":"start_timer","delay_seconds":3600}])).await;
            }
        }
        let history = timeout_cleanup::wait_for(&app, workflow, &run, requested).await;
        assert!(in_order(&history) >= 1, "{history}");
        // The next run's task is the only one.
        let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({})).await;
        assert!(status.is_success() || workflow == "limit", "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

// What happened to an activity, a timer or a wait has one time, in the event
// itself and in its payload. Go compares `cancelled_at` with what came before.
#[tokio::test]
async fn a_payload_has_the_time_of_its_event() {
    use prepared_local_activities::{descriptor, operate, prepare};
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
            "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation","prepared_local_activities","local_activities"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let retried = json!({"max_attempts":2,"backoff_seconds":[0]});
    let run = start(&app, "times").await["run_id"].clone();
    let task = claim(&app, &run).await;
    ahead_by(&database, 3600).await;
    let since = Utc::now();

    let local = || descriptor(json!({"retry_policy":retried}));
    let (status, first) = prepare(&app, &task, 1, "first", local()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, body) = operate(&app, &task, &first["activity_attempt_id"], "heartbeat", json!({"progress":{"message":"half"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = operate(&app, &task, &first["activity_attempt_id"], "outcome", json!({"report":{"outcome":"failed","message":"again"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim(&app, &run).await;
    let (status, second) = prepare(&app, &task, 1, "second", local()).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, body) = operate(&app, &task, &second["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"completed","result":envelope(Payload::Long(1))}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut scheduled = clean();
    scheduled["retry_policy"] = retried;
    completes(&app, &task, json!([scheduled])).await;
    let activity = cooperative_poll(&app, "activity").await;
    let attempt = |activity: &Value, extra: Value| {
        let mut body = json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    for (route, extra) in [("heartbeat", json!({"message":"half"})), ("fail", json!({"failure":{"type":"Boom","message":"again"}}))] {
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/{route}", activity["task_id"].as_str().unwrap()),
            attempt(&activity, extra)).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
    }
    redrive::complete_activity(&app, &cooperative_poll(&app, "activity").await).await;

    let task = claim(&app, &run).await;
    let scope = opens(&app, &task, 3, "root", false).await;
    completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600,"cancellation_scope_id":scope}])).await;
    let request_id = cancel(&app, &database, "times").await;
    let task = claim(&app, &run).await;
    let history = run_history(&app, &json!("times"), &run).await;
    let asked = steps_before_cancellation::payloads(&history, "CancellationScopeRequested")[0]["request_id"].clone();
    for route in ["prepare", "deliver"] {
        let (status, body) = steps_before_cancellation::call(&app, &task, &format!("cancellation-scopes/{route}"),
            json!({"scope_id":scope,"request_id":asked,"sequence":4,"call_kind":"timer"})).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
    }
    delivers(&app, &task, &request_id, 5).await;
    completes(&app, &task, json!([clean()])).await;
    let (status, body) = request(&app, "POST", "/api/workflows/times/terminate", json!({})).await;
    assert!(status.is_success(), "{body}");
    let history = run_history(&app, &json!("times"), &run).await;
    for kind in ["ActivityHeartbeatRecorded", "ActivityRetryScheduled", "ActivityCompleted", "TimerCancelled", "ActivityCancelled", "WorkflowTerminated"] {
        assert!(history.as_array().unwrap().iter().any(|event| event["event_type"] == kind), "{kind}: {history}");
    }
    of_its_event(&history, since);
    runtime.close().await;
    database.remove().await;
}
