use super::*;

#[tokio::test]
async fn discovery_and_registration_advertise_cooperative_turn_release() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_rollout();
    let app = router(runtime.clone());
    let (status, discovery) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{discovery}");
    let advertised = &discovery["worker_protocol"]["server_capabilities"];
    assert_eq!(advertised["cooperative_cancellation"], true);
    assert_eq!(advertised["workflow_cancellation_turn_release"], true);
    assert_eq!(advertised["activity_cancellation_acknowledgement"], true);
    assert_eq!(advertised["cancellation_awaited_steps"], true);

    let (status, registration) = request_protocol(&app, "POST", "/api/worker/register", json!({
        "worker_id":"cooperative-reader", "task_queue":"test", "runtime":"go",
        "supported_workflow_types":["echo"], "supported_activity_types":["stop-activity"],
        "capabilities":["cooperative_cancellation"],
    }), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{registration}");
    assert!(registration["capabilities"].as_array().is_some_and(|items| items.iter().any(|item| item == "cooperative_cancellation")));
    for key in ["cooperative_cancellation", "workflow_cancellation_turn_release", "activity_cancellation_acknowledgement"] {
        assert_eq!(registration["server_capabilities"][key], advertised[key], "{key}");
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}

async fn claim(app: &Router) -> Value {
    let response = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"wait-worker","task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    response.1["task"].clone()
}

fn event<'a>(history: &'a Value, kind: &str) -> &'a Value {
    let found = history.as_array().unwrap().iter().find(|event| event["event_type"] == kind);
    found.unwrap_or_else(|| panic!("no {kind} in {history}"))
}

// Published PHP admits a root cancellation request whatever the run waits
// on, and a worker parked in a signal or condition wait delivers it at that
// wait's sequence (CooperativeCancellationDelivery::validateCallBoundary).
// The Sample App's children clean up with a side effect. The delivery and
// the terminal event are recorded with the request's id only, so they carry
// no command snapshot or principal.
#[tokio::test]
async fn a_run_parked_in_a_signal_wait_takes_cancellation_there_and_cleans_up() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let registered = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"wait-worker","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
    let run = start(&app, "parked-wait").await;
    let task = claim(&app).await;
    let parked = finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"finish"}])).await;
    assert_eq!(parked.0, StatusCode::OK, "{}", parked.1);

    let response = request(&app, "POST", "/api/workflows/parked-wait/cancel",
        json!({"reason":"stop parked","cleanup_timeout_seconds":30})).await;
    assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
    let pending = response.1["cancellation_request"].clone();
    let root = claim(&app).await;
    assert!(root["task_id"].is_string(), "{root}");
    let wrong = super::cooperative_children::deliver(&app, &root, &pending, 1, "condition").await;
    assert_eq!(wrong.0, StatusCode::CONFLICT, "{}", wrong.1);
    assert_eq!(wrong.1["reason"], "cancellation_delivery_shape_mismatch");
    let delivered = super::cooperative_children::deliver(&app, &root, &pending, 1, "signal").await;
    assert_eq!(delivered.0, StatusCode::OK, "{}", delivered.1);
    assert_eq!(delivered.1["delivered"], true, "{}", delivered.1);

    // Published SDKs send the encoded result as a string, as the PHP SDK's
    // `$codec->encode()` does, optionally naming its codec. An envelope is
    // accepted too.
    let blob = envelope(Payload::Long(7))["blob"].clone();
    let cleanup = json!([{"type":"record_side_effect","result":blob,"payload_codec":"avro"},
        {"type":"record_side_effect","result":envelope(Payload::Long(7))},
        {"type":"complete_workflow","result":envelope(Payload::Null)}]);
    let finished = finish_task(&app, &root, cleanup).await;
    assert_eq!(finished.0, StatusCode::OK, "{}", finished.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let delivery = event(&history, "CooperativeCancellationDelivered");
    assert_eq!((delivery["payload"]["call_kind"].clone(), delivery["payload"]["sequence"].clone()), (json!("signal"), json!(1)));
    assert_eq!(delivery["principal"], Value::Null, "{delivery}");
    assert!(delivery["payload"].get("command").is_none(), "{delivery}");
    // History reads present the result as an envelope, as PHP does.
    let side_effects: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SideEffectRecorded").collect();
    assert_eq!(side_effects.len(), 2, "{history}");
    for (side_effect, sequence) in side_effects.iter().zip([2, 3]) {
        assert_eq!((side_effect["payload"]["sequence"].clone(), side_effect["payload"]["result"].clone()), (json!(sequence), json!({"codec":"avro","blob":blob})), "{side_effect}");
    }
    let cancelled = event(&history, "WorkflowCancelled");
    assert_eq!(cancelled["principal"], Value::Null, "{cancelled}");
    assert_eq!(cancelled["payload"]["cancellation_cleanup"]["outcome"], "completed", "{cancelled}");
}

async fn cooperative_worker(app: &Router) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

async fn request_root(app: &Router, workflow: &str) -> Value {
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason":"timer boundary","cleanup_timeout_seconds":60})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    requested.1["cancellation_request"]["request_id"].clone()
}

// A timed condition wait's timeout timer belongs to the wait
// (WorkflowStepHistory::isPureTimerEvent), so published PHP refuses a timer
// delivery there as a shape mismatch without touching the timer; the
// condition delivery then cancels it.
#[tokio::test]
async fn a_timer_delivery_at_a_timed_waits_timeout_is_a_shape_mismatch() {
    use super::activity_cancellation_ack::{deliver_at, refused_delivery};
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative_worker(&app).await;
    let run = start(&app, "timed-wait-timer").await;
    let task = cooperative_poll(&app, "workflow").await;
    let opened = finish_task(&app, &task, json!([{"type":"open_condition_wait","timeout_seconds":600}])).await;
    assert_eq!(opened.0, StatusCode::OK, "{}", opened.1);
    let request_id = request_root(&app, "timed-wait-timer").await;
    let root = cooperative_poll(&app, "workflow").await;
    let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let wrong = deliver_at(&app, &root, &request_id, 1, "timer").await;
    assert_eq!(wrong, (StatusCode::CONFLICT, refused_delivery(&root, &run["run_id"], "cancellation_delivery_shape_mismatch")));
    assert_eq!(run_history(&app, &run["workflow_id"], &run["run_id"]).await, before);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 1);
    let delivered = deliver_at(&app, &root, &request_id, 1, "condition").await;
    assert_eq!((delivered.0, delivered.1["delivered"].clone()), (StatusCode::OK, json!(true)), "{}", delivered.1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_run_timers WHERE status='pending'").await, 0);
    runtime.close().await;
    database.remove().await;
}

// Only a timer that resolved before the request is not eligible
// (resolvedBeforeRequest). One that fired after it still takes the delivery,
// as it is: published PHP's cancelOpenWaitAtSequence leaves a fired timer
// alone and records the delivery.
#[tokio::test]
async fn a_timer_that_fired_after_the_request_still_takes_the_delivery() {
    use super::activity_cancellation_ack::deliver_at;
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    cooperative_worker(&app).await;
    let run = start(&app, "fired-after-request").await;
    let task = cooperative_poll(&app, "workflow").await;
    let timer = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":1}])).await;
    assert_eq!(timer.0, StatusCode::OK, "{}", timer.1);
    let request_id = request_root(&app, "fired-after-request").await;
    let root = cooperative_poll(&app, "workflow").await;
    assert_eq!(root["cancellation_request"]["request_id"], request_id, "{root}");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let fired = loop {
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        if history.as_array().unwrap().iter().any(|event| event["event_type"] == "TimerFired") {
            break history;
        }
        assert!(tokio::time::Instant::now() < deadline, "timer never fired: {history}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let events = fired.as_array().unwrap();
    let position = |kind: &str| events.iter().position(|event| event["event_type"] == kind).unwrap();
    assert!(position("CooperativeCancellationRequested") < position("TimerFired"), "{fired}");
    let delivered = deliver_at(&app, &root, &request_id, 1, "timer").await;
    assert_eq!((delivered.0, delivered.1["delivered"].clone(), delivered.1["sequence"].clone()),
        (StatusCode::OK, json!(true), json!(1)), "{}", delivered.1);
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let kinds: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].clone()).collect();
    assert!(!kinds.contains(&json!("TimerCancelled")), "{history}");
    assert_eq!(kinds.last(), Some(&json!("CooperativeCancellationDelivered")), "{history}");
    runtime.close().await;
    database.remove().await;
}

async fn tracked_cancellation_worker(app: &Router, worker: &str, queue: &str, workflow_type: &str) {
    let (status, response) = request_protocol(app, "POST", "/api/worker/register", json!({
        "worker_id":worker, "task_queue":queue, "runtime":"php",
        "supported_workflow_types":[workflow_type], "supported_activity_types":["stop-activity"],
        "capabilities":["cooperative_cancellation"],
        "capability_manifest":{
            "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
            "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
            "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
        },
    }), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
}

async fn cancellation_poll(app: &Router, worker: &str, queue: &str, kind: &str) -> Value {
    let protocol = if kind == "workflow" { "1.24" } else { "1.20" };
    let (status, response) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"), json!({
        "worker_id":worker, "task_queue":queue, "timeout_seconds":0,
    }), protocol).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    response["task"].clone()
}

async fn tracked_cancellation_complete(app: &Router, task: &Value, commands: Value) {
    let id = task["task_id"].as_str().unwrap();
    let (status, response) = request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{id}/complete"),
        completion(task, commands), "1.24").await;
    assert_eq!(status, StatusCode::OK, "{response}");
}

#[tokio::test]
async fn released_tracked_cancellation_turns_allow_activity_and_child_successors() {
    use super::activity_cancellation_ack::deliver_at;

    for kind in ["activity", "child"] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap().with_workflow_turn_rollout();
        let app = router(runtime.clone());
        tracked_cancellation_worker(&app, "release-parent", "test", "echo").await;
        if kind == "child" {
            tracked_cancellation_worker(&app, "release-child", "child-queue", "child").await;
        }

        let run = start(&app, "tracked-cancellation-release").await;
        let initial = cancellation_poll(&app, "release-parent", "test", "workflow").await;
        assert_eq!(initial["workflow_task_turn"]["turn_sequence"], 1, "{initial}");
        let command = if kind == "activity" {
            json!({"type":"schedule_activity", "activity_type":"stop-activity",
                "arguments":envelope(Payload::Array(vec![])), "start_to_close_timeout":300,
                "cancellation_policy":"wait_cancellation_completed"})
        } else {
            let mut command = child_command(1);
            command["queue"] = json!("child-queue");
            command["parent_close_policy"] = json!("request_cancellation");
            command["cancellation_policy"] = json!("wait_cancellation_completed");
            command
        };
        tracked_cancellation_complete(&app, &initial, json!([command])).await;

        let activity = if kind == "activity" {
            let active = cancellation_poll(&app, "release-parent", "test", "activity").await;
            assert!(active["activity_attempt_id"].is_string(), "{active}");
            Some(active)
        } else {
            let child = cancellation_poll(&app, "release-child", "child-queue", "workflow").await;
            tracked_cancellation_complete(&app, &child, json!([{"type":"start_timer","delay_seconds":600}])).await;
            None
        };

        let request_id = request_root(&app, "tracked-cancellation-release").await;
        let releasing = cancellation_poll(&app, "release-parent", "test", "workflow").await;
        assert_eq!(releasing["workflow_task_turn"]["turn_sequence"], 2, "{releasing}");
        let (status, held) = deliver_at(&app, &releasing, &request_id, 1, kind).await;
        assert_eq!(status, StatusCode::OK, "{held}");
        assert_eq!(held["claim_released"], true, "{held}");
        assert_eq!(held["delivered"], false, "{held}");
        let reason = format!("cancellation_waiting_for_{kind}");
        assert_eq!(held["reason"], reason, "{held}");
        assert!(cancellation_poll(&app, "release-parent", "test", "workflow").await.is_null());
        let released_history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        let released_cut = released_history.as_array().unwrap().last().unwrap()["sequence"].clone();

        if let Some(activity) = &activity {
            let task_id = activity["task_id"].as_str().unwrap();
            let (status, ack) = request_protocol(&app, "POST",
                &format!("/api/worker/activity-tasks/{task_id}/acknowledge-cancellation"),
                json!({"lease_owner":activity["lease_owner"], "activity_attempt_id":activity["activity_attempt_id"],
                    "request_id":request_id}), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{ack}");
            assert_eq!(ack["acknowledged"], true, "{ack}");
        } else {
            let child = cancellation_poll(&app, "release-child", "child-queue", "workflow").await;
            let (status, delivered) = deliver_at(&app, &child, &child["cancellation_request"]["request_id"], 1, "timer").await;
            assert_eq!(status, StatusCode::OK, "{delivered}");
            assert_eq!(delivered["delivered"], true, "{delivered}");
            tracked_cancellation_complete(&app, &child,
                json!([{"type":"complete_workflow", "result":envelope(Payload::Null)}])).await;
        }

        let successor = cancellation_poll(&app, "release-parent", "test", "workflow").await;
        assert_eq!(successor["workflow_task_turn"]["turn_sequence"], 3, "{kind}: {successor}");
        assert_ne!(successor["task_id"], releasing["task_id"]);
        let (status, delivered) = deliver_at(&app, &successor, &request_id, 1, kind).await;
        assert_eq!(status, StatusCode::OK, "{delivered}");
        assert_eq!(delivered["delivered"], true, "{delivered}");
        tracked_cancellation_complete(&app, &successor,
            json!([{"type":"complete_workflow", "result":envelope(Payload::Null)}])).await;

        let run_id = run["run_id"].as_str().unwrap();
        let (status, exported) = request(&app, "GET",
            &format!("/api/workflows/tracked-cancellation-release/runs/{run_id}/history/export?schema_version=3"),
            Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{exported}");
        let turns = exported["workflow_task_turns"].as_array().unwrap();
        assert_eq!(turns.len(), 3, "{turns:?}");
        assert_eq!(turns[1]["history_end_sequence"], released_cut, "{turns:?}");
        let history = exported["history_events"].as_array().unwrap();
        let deliveries = history.iter().filter(|item| item["type"] == "CooperativeCancellationDelivered").count();
        assert_eq!(deliveries, 1, "{history:?}");
        let terminal = history.last().unwrap();
        assert_eq!(terminal["type"], "WorkflowCancelled", "{terminal}");
        assert_eq!(terminal["payload"]["cancellation_cleanup"]["outcome"], "completed", "{terminal}");
        runtime.close().await;
        database.remove().await;
    }
}
