//! What ends a worker session, and what an activity gets that needs one that
//! has ended: a new session, or a failure that its workflow can catch. It never
//! waits for a session that can't come back (Server #2415).
use super::*;
use super::worker_sessions::{bound, close, session_state};

async fn register(app: &Router, worker: &str, sessions: i64) {
    let no = json!({"supported":false,"minimum_protocol_version":"1.18"});
    let (status, answer) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act","stop-activity"],"capabilities":["worker_sessions","cooperative_cancellation"],
        "max_concurrent_worker_sessions":sessions,"capability_manifest":{"local_activities":no,"sticky_execution":no,
            "worker_sessions":{"supported":true,"minimum_protocol_version":"1.18"}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
}

/// The workflow's next step is an activity in the session.
async fn step(app: &Router, worker: &str, session: &Value) {
    let task = poll(app, worker, "workflow").await;
    let (status, body) = finish_task(app, &task, json!([bound(session.clone())])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn complete(app: &Router, activity: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":activity["lease_owner"],"activity_attempt_id":activity["activity_attempt_id"],"result":envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Starts a workflow and runs one activity of it in the session.
async fn use_once(app: &Router, worker: &str, workflow: &str, session: &Value) -> Value {
    let run = start(app, workflow).await;
    step(app, worker, session).await;
    let activity = poll(app, worker, "activity").await;
    assert_eq!(activity["worker_session"]["lease_owner"], worker, "{workflow}: {activity}");
    complete(app, &activity).await;
    run
}

async fn end(app: &Router, worker: &str) {
    let task = poll(app, worker, "workflow").await;
    let (status, body) = finish_task(app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn renew(app: &Router, worker: &str, session: &str) -> (StatusCode, Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/sessions/{session}/heartbeat"), json!({"worker_id":worker})).await;
    (status, body["reason"].clone())
}

/// The failure of the activity, once the workflow's next task brings it.
async fn failure(app: &Router, worker: &str) -> Value {
    let task = poll(app, worker, "workflow").await;
    let events = task["history_events"].as_array().unwrap_or_else(|| panic!("the workflow hears nothing: {task}"));
    let failed: Vec<_> = events.iter().filter(|event| event["event_type"] == "ActivityFailed").collect();
    assert_eq!(failed.len(), 1, "{events:?}");
    let (status, body) = finish_task(app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "a workflow can catch it: {body}");
    failed[0]["payload"].clone()
}

fn assert_gone(failed: &Value, session: &str, reason: &str) {
    assert_eq!([&failed["exception_type"], &failed["worker_session_id"], &failed["worker_session_reason"], &failed["non_retryable"]],
        [&json!("worker_session_ended"), &json!(session), &json!(reason), &json!(true)], "{failed}");
    assert!(failed["message"].as_str().unwrap().contains(session) && failed.get("timeout_kind").is_none(), "{failed}");
    assert!(failed.get("failure_reason").is_none(), "no worker was lost: {failed}");
}

/// Ends the session's lease or TTL, as if the time had passed.
async fn run_out(database: &TestDatabase, column: &str, session: &str) {
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_worker_sessions SET {column}='2020-01-01 00:00:00' WHERE session_id='{session}'"))).await;
}

#[tokio::test]
async fn after_its_ttl_the_next_activity_gets_a_new_session_under_the_same_id() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    register(&app, "other", 10).await;
    let session = json!({"session_id":"gpu-model","ttl_seconds":3600});
    use_once(&app, "worker", "long", &session).await;
    run_out(&database, "ttl_expires_at", "gpu-model").await;
    assert_eq!(session_state(&app, "gpu-model").await.1, "ttl_expired");

    // The same workflow goes on, on any worker, with a whole TTL.
    step(&app, "worker", &session).await;
    let activity = poll(&app, "other", "activity").await;
    assert_eq!(activity["worker_session"]["lease_owner"], "other", "{activity}");
    complete(&app, &activity).await;
    let (_, shown) = request(&app, "GET", "/api/worker-sessions/gpu-model", Value::Null).await;
    let ttl = chrono::DateTime::parse_from_rfc3339(shown["session"]["ttl_expires_at"].as_str().unwrap()).unwrap();
    assert!(ttl.timestamp() - chrono::Utc::now().timestamp() > 3500, "{shown}");
    run_out(&database, "ttl_expires_at", "gpu-model").await;

    // So does the next workflow with the same ID.
    end(&app, "worker").await;
    use_once(&app, "worker", "next", &session).await;
}

#[tokio::test]
async fn without_reacquisition_only_a_workflow_that_used_the_session_fails() {
    for (column, reason) in [("ttl_expires_at", "ttl_expired"), ("lease_expires_at", "lease_expired")] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "worker", 10).await;
        let session = json!({"session_id":"mine","allow_reacquire_after_failure":false});
        // Both activities are there already when the session ends.
        start(&app, "used").await;
        let task = poll(&app, "worker", "workflow").await;
        let (status, body) = finish_task(&app, &task, json!([bound(session.clone()), bound(session.clone())])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        complete(&app, &poll(&app, "worker", "activity").await).await;
        run_out(&database, column, "mine").await;
        assert!(poll(&app, "worker", "activity").await.is_null(), "no worker gets it");
        assert_gone(&failure(&app, "worker").await, "mine", reason);

        // For another workflow it's the first use, also while the earlier user
        // is still open. That one can't slip into the new session.
        use_once(&app, "worker", "user", &session).await;
        run_out(&database, column, "mine").await;
        let held = poll(&app, "worker", "workflow").await;
        use_once(&app, "worker", "first-use", &session).await;
        let (status, body) = finish_task(&app, &held, json!([bound(session.clone())])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        end(&app, "worker").await;
        assert!(poll(&app, "worker", "activity").await.is_null());
        assert_eq!(failure(&app, "worker").await["worker_session_reason"], "ended");
    }
}

#[tokio::test]
async fn an_activity_whose_session_was_closed_fails_at_once_and_is_not_tried_again() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    let session = json!({"session_id":"closed"});
    start(&app, "waiting").await;
    let task = poll(&app, "worker", "workflow").await;
    let mut second = bound(session.clone());
    second["retry_policy"] = json!({"max_attempts":5,"backoff_seconds":[0]});
    let (status, body) = finish_task(&app, &task, json!([bound(session), second])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    complete(&app, &poll(&app, "worker", "activity").await).await;
    assert_eq!(close(&app, "worker", "closed", Value::Null).await.0, StatusCode::OK);
    assert!(poll(&app, "worker", "activity").await.is_null());
    assert_gone(&failure(&app, "worker").await, "closed", "closed");
}

/// A workflow with a fixed session ID closes its session at its end. The next
/// one works just as well, and so does one that began before the close, as soon
/// as no workflow that used the closed session is open.
#[tokio::test]
async fn a_closed_session_frees_its_id_when_its_workflows_have_ended() {
    for reacquire in [true, false] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "worker", 10).await;
        let create = |worker: &'static str| request(&app, "POST", "/api/worker/sessions",
            json!({"worker_id":worker,"session_id":"fixed","allow_reacquire_after_failure":reacquire}));
        let session = json!({"session_id":"fixed","allow_reacquire_after_failure":reacquire});
        use_once(&app, "worker", "first", &session).await;
        assert_eq!(close(&app, "worker", "fixed", Value::Null).await.0, StatusCode::OK);

        // Its workflow is open: closed for everyone, and for good to the workflow.
        let (status, refused) = create("worker").await;
        assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("session_closed")), "{refused}");
        step(&app, "worker", &session).await;
        assert!(poll(&app, "worker", "activity").await.is_null());
        assert_gone(&failure(&app, "worker").await, "fixed", "closed");

        // A second workflow does all of it again.
        use_once(&app, "worker", "second", &session).await;
        assert_eq!(session_state(&app, "fixed").await, (json!("active"), Value::Null, json!("worker")));
        assert_eq!(close(&app, "worker", "fixed", Value::Null).await.0, StatusCode::OK);
        end(&app, "worker").await;
        assert_eq!(session_state(&app, "fixed").await.0, "closed");
        let (status, anew) = create("worker").await;
        assert_eq!((status, &anew["outcome"]), (StatusCode::CREATED, &json!("created")), "{anew}");
    }
}

/// A stopping worker closes its sessions. To the workflows that used one that
/// nobody may take over, its holder is gone; the others start anew.
#[tokio::test]
async fn a_stopped_worker_does_not_block_the_id_of_its_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    register(&app, "next", 10).await;
    let session = json!({"session_id":"shared","allow_reacquire_after_failure":false});
    use_once(&app, "worker", "before", &session).await;
    assert_eq!(close(&app, "worker", "shared", json!("worker_shutdown")).await.0, StatusCode::OK);
    step(&app, "worker", &session).await;
    assert!(poll(&app, "next", "activity").await.is_null());
    assert_gone(&failure(&app, "next").await, "shared", "worker_shutdown");
    use_once(&app, "next", "after", &session).await;
}

/// The session ends with the last workflow that has used it, and gives its
/// place to the next one at once, before the holder renews it again.
#[tokio::test]
async fn a_session_ends_with_its_workflows() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 2).await;
    let (status, own) = request(&app, "POST", "/api/worker/sessions", json!({"worker_id":"worker","session_id":"own"})).await;
    assert_eq!(status, StatusCode::CREATED, "{own}");
    for number in 0..4 {
        let session = json!({"session_id":format!("run-{number}")});
        use_once(&app, "worker", &format!("run-{number}"), &session).await;
        end(&app, "worker").await;
    }
    assert_eq!(session_state(&app, "run-0").await.0, "expired");
    assert_eq!(session_state(&app, "run-0").await.1, "workflows_ended");
    assert_eq!(renew(&app, "worker", "run-3").await, (StatusCode::CONFLICT, json!("session_not_active")));
    // No workflow has used this one, so it stays until its TTL.
    assert_eq!(renew(&app, "worker", "own").await.0, StatusCode::OK);

    // Two workflows share a session: it lives until both have ended.
    let shared = json!({"session_id":"shared"});
    use_once(&app, "worker", "one", &shared).await;
    let one = poll(&app, "worker", "workflow").await;
    use_once(&app, "worker", "two", &shared).await;
    end(&app, "worker").await;
    assert_eq!(renew(&app, "worker", "shared").await.0, StatusCode::OK, "the other one is open");
    let (status, body) = finish_task(&app, &one, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(renew(&app, "worker", "shared").await, (StatusCode::CONFLICT, json!("session_not_active")));
    // And the ID is free for the next one.
    use_once(&app, "worker", "three", &shared).await;
    assert_eq!(renew(&app, "worker", "shared").await.0, StatusCode::OK);
}

/// Continue-as-new and an activity's pause before its next attempt keep the
/// session.
#[tokio::test]
async fn a_workflow_keeps_its_session_until_it_ends() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    let session = json!({"session_id":"kept","allow_reacquire_after_failure":false});
    use_once(&app, "worker", "chain", &session).await;
    let task = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(renew(&app, "worker", "kept").await.0, StatusCode::OK, "the next run may need it");

    let task = poll(&app, "worker", "workflow").await;
    let mut retried = bound(session.clone());
    retried["retry_policy"] = json!({"max_attempts":2,"backoff_seconds":[1]});
    let (status, body) = finish_task(&app, &task, json!([retried])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = poll(&app, "worker", "activity").await;
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":"worker","activity_attempt_id":activity["activity_attempt_id"],"failure":{"message":"again","type":"Boom"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(renew(&app, "worker", "kept").await.0, StatusCode::OK, "an attempt is still to come");
    let activity = poll_with_timeout(&app, "worker", "activity", 5).await;
    assert_eq!(activity["worker_session"]["session_id"], "kept", "{activity}");
    complete(&app, &activity).await;

    end(&app, "worker").await;
    assert_eq!(renew(&app, "worker", "kept").await, (StatusCode::CONFLICT, json!("session_not_active")));
}

/// A worker can still create it.
#[tokio::test]
async fn an_activity_waits_for_a_session_that_nobody_has_created() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    start(&app, "patient").await;
    step(&app, "worker", &json!({"session_id":"later","create_if_missing":false})).await;
    assert!(poll(&app, "worker", "activity").await.is_null());
    assert!(poll(&app, "worker", "workflow").await.is_null(), "it has no failure");
    let (status, body) = request(&app, "POST", "/api/worker/sessions", json!({"worker_id":"worker","session_id":"later"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(poll(&app, "worker", "activity").await["worker_session"]["session_id"], "later");
}

/// Two Servers look at the same activities at the same moment.
#[tokio::test]
async fn two_servers_agree_on_a_session() {
    let database = TestDatabase::new().await;
    let (one, two) = (router(database.open().await.unwrap()), router(database.open().await.unwrap()));
    register(&one, "a", 2).await;
    register(&one, "b", 2).await;
    for round in 0..5 {
        // An activity that can never run fails once.
        let session = json!({"session_id":format!("gone-{round}"),"allow_reacquire_after_failure":false});
        let run = use_once(&one, "a", &format!("gone-{round}"), &session).await;
        run_out(&database, "ttl_expires_at", session["session_id"].as_str().unwrap()).await;
        step(&one, "a", &session).await;
        let (left, right) = tokio::join!(poll_with_timeout(&one, "a", "activity", 1), poll_with_timeout(&two, "b", "activity", 1));
        assert!(left.is_null() && right.is_null(), "{left} {right}");
        failure(&one, "a").await;
        assert!(poll(&two, "b", "workflow").await.is_null(), "one failure wakes the workflow once");
        let events = run_history(&one, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(events.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityFailed").count(), 1, "{events}");

        // One place is free, and two activities want it.
        use_once(&one, "a", &format!("holds-{round}"), &json!({"session_id":format!("holds-{round}")})).await;
        let held = poll(&one, "a", "workflow").await;
        for name in ["x", "y"] {
            start(&one, &format!("{name}-{round}")).await;
            step(&one, "a", &json!({"session_id":format!("{name}-{round}")})).await;
        }
        let (left, right) = tokio::join!(poll(&one, "a", "activity"), poll(&two, "a", "activity"));
        let (got, other) = if left.is_null() { (right, left) } else { (left, right) };
        assert!(!got.is_null() && other.is_null(), "the limit of two holds: {got} {other}");
        complete(&one, &got).await;
        let (status, body) = finish_task(&one, &held, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        complete(&one, &poll(&two, "a", "activity").await).await;
        end(&one, "a").await;
        end(&one, "a").await;
    }
}

/// With a session ID of its own for every run, its rows would pile up.
#[tokio::test]
async fn retention_deletes_the_sessions_of_a_deleted_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    let shared = json!({"session_id":"both"});
    let gone = use_once(&app, "worker", "gone", &shared).await;
    step(&app, "worker", &json!({"session_id":"only-here"})).await;
    complete(&app, &poll(&app, "worker", "activity").await).await;
    let task = poll(&app, "worker", "workflow").await;
    use_once(&app, "worker", "stays", &shared).await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, report) = request(&app, "POST", "/api/system/retention/pass", json!({"run_ids":[gone["run_id"]]})).await;
    assert_eq!((status, &report["pruned"]), (StatusCode::OK, &json!(1)), "{report}");
    let shown = request(&app, "GET", "/api/worker-sessions/only-here", Value::Null).await;
    assert_eq!(shown.0, StatusCode::NOT_FOUND, "{}", shown.1);
    assert_eq!(session_state(&app, "both").await.0, "active");
    for count in ["SELECT COUNT(*) FROM dw_worker_session_runs", "SELECT COUNT(*) FROM workflow_worker_sessions",
        "SELECT COUNT(*) FROM dw_worker_session_holders"] {
        assert_eq!(task_retry::rows(&database, count).await, 1, "{count}");
    }
}

/// A failed child's next run may go on with what the failed one has in it.
#[tokio::test]
async fn a_retried_child_keeps_its_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", 10).await;
    start(&app, "parent").await;
    let task = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_child_workflow","workflow_type":"echo",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":2,"backoff_seconds":[0]}}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let session = json!({"session_id":"files","allow_reacquire_after_failure":false});
    step(&app, "worker", &session).await;
    complete(&app, &poll(&app, "worker", "activity").await).await;
    let task = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"fail_workflow","message":"again","exception_type":"Boom","exception_class":"Boom"}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("failed")), "{body}");

    assert_eq!(renew(&app, "worker", "files").await.0, StatusCode::OK, "the next run may need it");
    step(&app, "worker", &session).await;
    complete(&app, &poll(&app, "worker", "activity").await).await;
    end(&app, "worker").await;
    assert_eq!(renew(&app, "worker", "files").await.1, "session_not_active", "the parent has never used it");
}

/// An abandoned activity runs on when its workflow has been cancelled. Its
/// session takes the worker's only place until it ends.
#[tokio::test]
async fn a_running_activity_keeps_its_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let worker = "cleanup-worker";
    register(&app, worker, 1).await;
    let session = json!({"worker_session":{"session_id":"busy"}});
    let cancelled = abandoned_activities::abandon_then_cancel(&app, "abandons", session, false, true).await;
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_runs WHERE status='cancelled'").await, 1);
    assert_eq!(renew(&app, worker, "busy").await.0, StatusCode::OK);
    start(&app, "next").await;
    step(&app, worker, &json!({"session_id":"next"})).await;
    assert!(poll(&app, worker, "activity").await.is_null(), "the worker has one place");
    complete(&app, &cancelled.abandoned).await;
    assert_eq!(poll(&app, worker, "activity").await["worker_session"]["session_id"], "next");
    assert_eq!(renew(&app, worker, "busy").await.1, "session_not_active");
}

/// An abandoned activity outlasts its workflow. A closed session's ID isn't
/// free before it has ended, so it never meets the next session of that ID.
#[tokio::test]
async fn a_running_activity_keeps_the_id_of_its_closed_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let worker = "cleanup-worker";
    register(&app, worker, 1).await;
    let session = json!({"session_id":"busy"});
    let cancelled = abandoned_activities::abandon_then_cancel(&app, "abandons", json!({"worker_session":session}), false, true).await;
    assert_eq!(close(&app, worker, "busy", Value::Null).await.0, StatusCode::OK);
    let create = || request(&app, "POST", "/api/worker/sessions", json!({"worker_id":worker,"session_id":"busy"}));
    assert_eq!(create().await.1["reason"], "session_closed", "its activity still runs");
    complete(&app, &cancelled.abandoned).await;

    // The next session has all its places, and nothing of the old activity reaches it.
    use_once(&app, worker, "next", &session).await;
    let before = request(&app, "GET", "/api/worker-sessions/busy", Value::Null).await.1;
    let (status, late) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/heartbeat", cancelled.abandoned["task_id"].as_str().unwrap()),
        json!({"lease_owner":cancelled.abandoned["lease_owner"],"activity_attempt_id":cancelled.abandoned["activity_attempt_id"]})).await;
    assert_ne!((status, &late["heartbeat_recorded"]), (StatusCode::OK, &json!(true)), "{late}");
    assert_eq!(request(&app, "GET", "/api/worker-sessions/busy", Value::Null).await.1, before);
    step(&app, worker, &session).await;
    assert_eq!(poll(&app, worker, "activity").await["worker_session"]["status"], "active");
}

/// A worker that stops sends no heartbeat any more, but it finishes its
/// activity. As long as it renews the session, nobody else gets that one.
#[tokio::test]
async fn a_worker_that_only_renews_its_session_keeps_it() {
    if !server_windows("worker_session_ends::a_worker_that_only_renews_its_session_keeps_it") {
        return;
    }
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "stops", 1).await;
    register(&app, "other", 1).await;
    let session = json!({"session_id":"mine","lease_seconds":20});
    start(&app, "long").await;
    let task = poll(&app, "stops", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([bound(session.clone()), bound(session)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let running = poll(&app, "stops", "activity").await;
    assert_eq!(running["worker_session"]["lease_owner"], "stops", "{running}");
    let mut silence = 10;
    for _ in 0..5 {
        let heard = (chrono::Utc::now() - chrono::Duration::seconds(silence)).format("%Y-%m-%d %H:%M:%S").to_string();
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_worker_registrations SET last_heartbeat_at='{heard}' WHERE worker_id='stops'"))).await;
        assert!(poll(&app, "other", "activity").await.is_null(), "after {silence} seconds");
        assert_eq!(renew(&app, "stops", "mine").await, (StatusCode::OK, Value::Null), "after {silence} seconds");
        let sql = format!("SELECT worker_id,worker_id FROM workflow_worker_registrations WHERE worker_id='stops' AND last_heartbeat_at>'{heard}'");
        silence = if text_rows(&database, &sql, &sql, &sql).await.is_empty() { silence + 10 } else { 10 };
    }
    complete(&app, &running).await;
}
