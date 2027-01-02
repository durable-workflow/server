//! Worker sessions as published 2.11.1 serves them (worker-sessions fixture):
//! create, reuse, heartbeat and close on the worker plane, lease expiry and a
//! holder's loss applied on read, and the namespace's list on the control
//! plane.
use super::*;
use std::time::Duration;

async fn worker(app: &Router, worker: &str, capabilities: Value, sessions: Option<i64>) {
    let mut body = json!({"worker_id":worker,"task_queue":"sessions","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":["act"],"capabilities":capabilities});
    if let Some(sessions) = sessions {
        body["max_concurrent_worker_sessions"] = json!(sessions);
    }
    let (status, answer) = request(app, "POST", "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
}

async fn create(app: &Router, body: Value) -> (StatusCode, Value) {
    request(app, "POST", "/api/worker/sessions", body).await
}

#[tokio::test]
async fn worker_sessions_lease_renew_expire_and_close_like_php() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app, "holder", json!(["gpu"]), Some(2)).await;
    worker(&app, "other", json!([]), None).await;

    // Create: the ID trimmed, requirements de-duplicated.
    let (status, created) = create(&app, json!({"worker_id":"holder","session_id":" s1 ","requirements":["gpu"," gpu "],
        "lease_seconds":60,"connection":"c1"})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let session = &created["session"];
    assert_eq!((created["outcome"].clone(), created["status"].clone()), (json!("created"), json!(201)));
    assert_eq!((session["session_id"].clone(), session["requirements"].clone(), session["lease_seconds"].clone()),
        (json!("s1"), json!(["gpu"]), json!(60)), "{session}");
    assert_eq!((session["create_if_missing"].clone(), session["allow_reacquire_after_failure"].clone()), (json!(true), json!(true)));
    assert!(session["created_at"].as_str().unwrap().ends_with(".000000Z"), "whole seconds: {session}");
    // Requirements are checked before the lookup.
    let (status, unmet) = create(&app, json!({"worker_id":"holder","session_id":"s1","requirements":["tpu"]})).await;
    assert_eq!((status, unmet["missing_requirements"].clone()), (StatusCode::CONFLICT, json!(["tpu"])), "{unmet}");

    // Reuse resets omitted options and keeps the TTL deadline.
    let (status, reused) = create(&app, json!({"worker_id":"holder","session_id":"s1","ttl_seconds":9999,"create_if_missing":false})).await;
    assert_eq!((status, reused["outcome"].clone()), (StatusCode::OK, json!("reused")), "{reused}");
    assert_eq!((reused["session"]["requirements"].clone(), reused["session"]["lease_seconds"].clone(), reused["session"]["create_if_missing"].clone(),
        reused["session"]["connection"].clone(), reused["session"]["ttl_expires_at"].clone()),
        (json!([]), json!(120), json!(false), json!("c1"), session["ttl_expires_at"].clone()));
    let (status, foreign) = create(&app, json!({"worker_id":"other","session_id":"s1"})).await;
    assert_eq!((status, foreign["reason"].clone()), (StatusCode::CONFLICT, json!("session_owned_by_another_worker")));

    // The per-worker limit counts live leases.
    let (status, _) = create(&app, json!({"worker_id":"holder","session_id":"s2","lease_seconds":2})).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, limited) = create(&app, json!({"worker_id":"holder","session_id":"s3"})).await;
    assert_eq!((status, limited["max_concurrent_worker_sessions"].clone()), (StatusCode::CONFLICT, json!(2)), "{limited}");

    // A lease expires on read; another worker reacquires with the failure
    // reason cleared (published PHP keeps it: Server #737).
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let (status, shown) = request(&app, "GET", "/api/worker-sessions/s2", Value::Null).await;
    assert_eq!((status, shown["session"]["status"].clone(), shown["session"]["failure_reason"].clone()),
        (StatusCode::OK, json!("expired"), json!("lease_expired")), "{shown}");
    let (status, reacquired) = create(&app, json!({"worker_id":"other","session_id":"s2"})).await;
    assert_eq!((status, reacquired["outcome"].clone(), reacquired["session"]["failure_reason"].clone()),
        (StatusCode::OK, json!("reacquired"), Value::Null), "{reacquired}");

    // Heartbeat renews from now without changing the stored lease.
    let (status, beat) = request(&app, "POST", "/api/worker/sessions/s1/heartbeat", json!({"worker_id":"holder","lease_seconds":5})).await;
    assert_eq!((status, beat["outcome"].clone(), beat["session"]["lease_seconds"].clone()), (StatusCode::OK, json!("heartbeat_recorded"), json!(120)));
    let (status, mismatch) = request(&app, "POST", "/api/worker/sessions/s1/heartbeat", json!({"worker_id":"other"})).await;
    assert_eq!((status, mismatch["reason"].clone()), (StatusCode::CONFLICT, json!("session_owner_mismatch")));

    // Close, and close again. No workflow has used the session, so a new one
    // can have its ID.
    let (status, closed) = request(&app, "DELETE", "/api/worker/sessions/s1", json!({"worker_id":"holder"})).await;
    assert_eq!((status, closed["outcome"].clone()), (StatusCode::OK, json!("closed")), "{closed}");
    let (status, again) = request(&app, "DELETE", "/api/worker/sessions/s1", json!({"worker_id":"holder"})).await;
    assert_eq!((status, again["outcome"].clone(), again["session"]["closed_at"].clone()), (StatusCode::OK, json!("already_closed"), closed["session"]["closed_at"].clone()));
    let (status, anew) = create(&app, json!({"worker_id":"holder","session_id":"s1"})).await;
    assert_eq!((status, anew["outcome"].clone(), anew["session"]["closed_at"].clone()), (StatusCode::CREATED, json!("created"), Value::Null), "{anew}");
    let (status, closed) = request(&app, "DELETE", "/api/worker/sessions/s1", json!({"worker_id":"holder"})).await;
    assert_eq!((status, closed["outcome"].clone()), (StatusCode::OK, json!("closed")), "{closed}");

    // A deregistered holder leaves its session orphaned on read.
    let (status, _) = request(&app, "DELETE", "/api/workers/other", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let (status, listed) = request(&app, "GET", "/api/worker-sessions", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["metrics"], json!({"total":2,"active":0,"closed":1,"expired":0,"failed":0,"orphaned":1}), "{listed}");
    let orphan = listed["sessions"].as_array().unwrap().iter().find(|session| session["session_id"] == "s2").unwrap();
    assert_eq!((orphan["status"].clone(), orphan["holder"]["task_queue"].clone(), orphan["holder"]["is_stale"].clone()),
        (json!("orphaned"), Value::Null, json!(true)), "{orphan}");
}

#[tokio::test]
async fn worker_sessions_refuse_bad_requests() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app, "gate", json!([]), None).await;
    let (status, invalid) = published_schemas::refusing("a session request without its required fields",
        request_protocol(&app, "POST", "/api/worker/sessions", json!({}), "1.20")).await;
    assert_eq!((status, invalid["errors"].as_object().unwrap().len()), (StatusCode::UNPROCESSABLE_ENTITY, 2), "{invalid}");
    let (status, unknown) = create(&app, json!({"worker_id":"nobody","session_id":"g"})).await;
    assert_eq!((status, unknown["reason"].clone()), (StatusCode::PRECONDITION_FAILED, json!("worker_not_registered")));
    let (status, missing) = request(&app, "GET", "/api/worker-sessions/none", Value::Null).await;
    assert_eq!((status, missing["reason"].clone()), (StatusCode::NOT_FOUND, json!("worker_session_not_found")));
}

async fn session_worker(app: &Router, worker: &str, capabilities: Value) {
    let manifest = json!({"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":capabilities.as_array().unwrap().iter().any(|item| item == "worker_sessions"),"minimum_protocol_version":"1.18"}});
    let (status, answer) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":capabilities,"capability_manifest":manifest})).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
}

pub(super) fn bound(session: Value) -> Value {
    json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"worker_session":session})
}

// Session-bound activities (worker-session-activities fixture): lazily
// created on the first admitted claim, held against other workers, bounded
// by the session's activity limit, and renewed by the activity heartbeat.
#[tokio::test]
async fn session_bound_activities_are_admitted_held_limited_and_renewed() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    session_worker(&app, "author", json!(["worker_sessions"])).await;
    session_worker(&app, "gpu-a", json!(["worker_sessions", "gpu"])).await;
    session_worker(&app, "gpu-b", json!(["worker_sessions", "gpu"])).await;
    start(&app, "session-run").await;
    let task = poll(&app, "author", "workflow").await;
    let session = json!({"session_id":"lazy","requirements":["gpu"],"lease_seconds":90,"max_concurrent_activities":1});
    let (status, done) = finish_task(&app, &task, json!([bound(session.clone()), bound(session)])).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let (status, _) = request(&app, "GET", "/api/worker-sessions/lazy", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no session before the first claim");

    let first = poll(&app, "gpu-a", "activity").await;
    assert_eq!((first["worker_session"]["session_id"].clone(), first["worker_session"]["lease_owner"].clone()),
        (json!("lazy"), json!("gpu-a")), "{first}");
    // The session holds one activity: neither worker gets the second.
    assert!(poll(&app, "gpu-a", "activity").await.is_null());
    assert!(poll(&app, "gpu-b", "activity").await.is_null());
    let (status, shown) = request(&app, "GET", "/api/worker-sessions/lazy", Value::Null).await;
    assert_eq!((status, shown["session"]["active_activity_count"].clone()), (StatusCode::OK, json!(1)), "{shown}");

    // The heartbeat renews the session by the command's lease.
    let own = json!({"activity_attempt_id":first["activity_attempt_id"],"lease_owner":"gpu-a"});
    let path = format!("/api/worker/activity-tasks/{}", first["task_id"].as_str().unwrap());
    let (status, beat) = request(&app, "POST", &format!("{path}/heartbeat"), own.clone()).await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    let lease = |value: &Value| chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap().timestamp();
    assert_eq!(lease(&beat["worker_session"]["lease_expires_at"]) - lease(&beat["worker_session"]["last_heartbeat_at"]), 90, "{beat}");

    // Once the holder closes the session, the heartbeat is refused and the
    // attempt still completes; the second activity is then claimable again.
    let (status, _) = request(&app, "DELETE", "/api/worker/sessions/lazy", json!({"worker_id":"gpu-a"})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, refused) = request(&app, "POST", &format!("{path}/heartbeat"), own.clone()).await;
    assert_eq!((status, refused["worker_session_renewal"]["reason"].clone()), (StatusCode::CONFLICT, json!("session_not_active")), "{refused}");
    let (status, observed) = request_protocol(&app, "POST", &format!("{path}/status"), own.clone(), "1.20").await;
    assert_eq!((status, observed["reason"].clone()), (StatusCode::OK, json!("worker_session_unavailable")), "{observed}");
    let mut completion = own.clone();
    completion["result"] = envelope(Payload::Null);
    assert_eq!(request(&app, "POST", &format!("{path}/complete"), completion).await.0, StatusCode::OK);
}

// A session activity's history records its routing, like PHP's
// `ActivitySnapshot::fromExecution`. SDK replay compares it with the authored
// call (sdk-rust#496), so a missing snapshot fails every cold replay. An
// activity outside a session records none.
#[tokio::test]
async fn session_activity_history_records_its_worker_session_routing() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    session_worker(&app, "author", json!(["worker_sessions"])).await;
    let run = start(&app, "session-history").await;
    let task = poll(&app, "author", "workflow").await;
    let session = json!({"session_id":"recorded","requirements":["gpu"],"lease_seconds":5,"ttl_seconds":60});
    let plain = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))});
    let (status, done) = finish_task(&app, &task, json!([bound(session), plain])).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let path = format!("/api/workflows/session-history/runs/{}/history", run["run_id"].as_str().unwrap());
    let (status, history) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let scheduled: Vec<&Value> = history["events"].as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ActivityScheduled").collect();
    assert_eq!(scheduled.len(), 2, "{history}");
    let recorded = &scheduled[0]["payload"]["activity"]["worker_session"];
    assert_eq!((recorded["session_id"].clone(), recorded["requirements"].clone(), recorded["lease_seconds"].clone(),
        recorded["ttl_seconds"].clone()), (json!("recorded"), json!(["gpu"]), json!(5), json!(60)), "{history}");
    assert!(scheduled[1]["payload"]["activity"].get("worker_session").is_none(), "{history}");
}

// Session numbers have portable maxima, the same in PHP (Server #740). One
// above a maximum, and i64::MAX, are refused with 422 before any arithmetic
// or write, on the create and heartbeat routes and in a schedule_activity
// command; the maxima themselves are accepted.
#[tokio::test]
async fn session_numbers_are_bounded_on_every_path() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    worker(&app, "bounded", json!(["gpu"]), None).await;
    let maxima = [("lease_seconds", 86_400_i64), ("ttl_seconds", 2_592_000), ("max_concurrent_activities", 1_000)];
    let message = |field: &str, maximum: i64| json!(format!("The {} field must not be greater than {maximum}.", field.replace('_', " ")));
    for (field, maximum) in maxima {
        for value in [maximum + 1, i64::MAX] {
            let mut body = json!({"worker_id":"bounded","session_id":format!("too-large-{field}")});
            body[field] = json!(value);
            let (status, refused) = published_schemas::refusing("session number above its maximum", create(&app, body)).await;
            assert_eq!((status, refused["errors"][field][0].clone()), (StatusCode::UNPROCESSABLE_ENTITY, message(field, maximum)), "{refused}");
        }
    }
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_worker_sessions").await, 0, "refused creates record nothing");

    let mut at_maxima = json!({"worker_id":"bounded","session_id":"at-maxima"});
    for (field, maximum) in maxima {
        at_maxima[field] = json!(maximum);
    }
    let (status, created) = create(&app, at_maxima).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!((created["session"]["lease_seconds"].clone(), created["session"]["ttl_seconds"].clone(),
        created["session"]["max_concurrent_activities"].clone()), (json!(86_400), json!(2_592_000), json!(1_000)), "{created}");
    let lease = || async {
        request(&app, "GET", "/api/worker-sessions/at-maxima", Value::Null).await.1["session"]["lease_expires_at"].clone()
    };
    let before = lease().await;
    for value in [86_401, i64::MAX] {
        let (status, refused) = request_refused(&app, "POST", "/api/worker/sessions/at-maxima/heartbeat",
            json!({"worker_id":"bounded","lease_seconds":value}), "lease seconds above the maximum").await;
        assert_eq!((status, refused["errors"]["lease_seconds"][0].clone()), (StatusCode::UNPROCESSABLE_ENTITY,
            message("lease_seconds", 86_400)), "{refused}");
    }
    assert_eq!(lease().await, before, "a refused heartbeat renews nothing");
    let (status, beat) = request(&app, "POST", "/api/worker/sessions/at-maxima/heartbeat",
        json!({"worker_id":"bounded","lease_seconds":86_400})).await;
    assert_eq!((status, beat["outcome"].clone()), (StatusCode::OK, json!("heartbeat_recorded")), "{beat}");

    session_worker(&app, "author", json!(["worker_sessions"])).await;
    start(&app, "bounded-run").await;
    let task = poll(&app, "author", "workflow").await;
    for (field, maximum) in maxima {
        let mut session = json!({"session_id":"command-maxima"});
        session[field] = json!(i64::MAX);
        let (status, refused) = finish_task(&app, &task, json!([bound(session)])).await;
        let key = format!("commands.0.worker_session.{field}");
        assert_eq!((status, refused["errors"][&key][0].clone()), (StatusCode::UNPROCESSABLE_ENTITY,
            json!(format!("The {key} field must not be greater than {maximum}."))), "{refused}");
    }
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM activity_executions").await, 0, "refused commands schedule nothing");
}

async fn register_holder(app: &Router, worker: &str, queue: &str) -> String {
    register_with(app, worker, queue, json!(["worker_sessions", "gpu"])).await
}

/// A holder that declares it sends its registration token on every
/// explicit session request, so the server requires it.
async fn register_token_holder(app: &Router, worker: &str, queue: &str) -> String {
    register_with(app, worker, queue, json!(["worker_sessions", "gpu", "worker_session_registration_token"])).await
}

async fn register_with(app: &Router, worker: &str, queue: &str, capabilities: Value) -> String {
    let manifest = json!({"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
        "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
        "worker_sessions":{"supported":true,"minimum_protocol_version":"1.18"}});
    let (status, answer) = request(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":queue,"runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],"capabilities":capabilities,
        "capability_manifest":manifest})).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    answer["registration_token"].as_str().expect("a registration token").to_owned()
}

// A same-ID re-registration orphans the sessions the previous registration
// held (Server #740): the replacement reacquires, never reuses, and a request
// from the replaced process, with its old token or with none, is refused
// without changing anything. A worker heartbeat keeps the registration, so
// its holder reuses. The worker declared that it sends its token.
#[tokio::test]
async fn a_same_id_replacement_reacquires_the_session_and_fences_the_old_process() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let with_token = |mut body: Value, token: Option<&str>| {
        body["registration_token"] = json!(token);
        body
    };
    let create = |token: Option<&str>, options: Value| {
        let mut body = json!({"worker_id":"gpu-worker","session_id":"gpu-state","requirements":["gpu"]});
        for (key, value) in options.as_object().into_iter().flatten() {
            body[key] = value.clone();
        }
        create(&app, with_token(body, token))
    };
    let heartbeat = |token: Option<&str>| request(&app, "POST", "/api/worker/sessions/gpu-state/heartbeat",
        with_token(json!({"worker_id":"gpu-worker","lease_seconds":900}), token));
    let close = |token: Option<&str>| request(&app, "DELETE", "/api/worker/sessions/gpu-state",
        with_token(json!({"worker_id":"gpu-worker"}), token));
    let shown = || request(&app, "GET", "/api/worker-sessions/gpu-state", Value::Null);

    let first = register_token_holder(&app, "gpu-worker", "sessions").await;
    let (status, created) = create(Some(&first), json!({})).await;
    assert_eq!((status, created["outcome"].clone()), (StatusCode::CREATED, json!("created")), "{created}");
    let (status, beat) = request(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"gpu-worker"})).await;
    assert_eq!(status, StatusCode::OK, "{beat}");
    let (status, reused) = create(Some(&first), json!({})).await;
    assert_eq!((status, reused["outcome"].clone()), (StatusCode::OK, json!("reused")), "{reused}");

    let second = register_token_holder(&app, "gpu-worker", "sessions").await;
    assert_ne!(first, second);
    let (status, orphaned) = heartbeat(Some(&second)).await;
    assert_eq!((status, orphaned["reason"].clone(), orphaned["session"]["status"].clone(), orphaned["session"]["failure_reason"].clone()),
        (StatusCode::CONFLICT, json!("session_not_active"), json!("orphaned"), json!("worker_registration_replaced")), "{orphaned}");
    for refused in [heartbeat(Some(&first)).await, create(Some(&first), json!({})).await] {
        assert_eq!((refused.0, refused.1["reason"].clone()), (StatusCode::CONFLICT, json!("stale_worker_registration")), "{}", refused.1);
    }
    let (status, reacquired) = create(Some(&second), json!({})).await;
    assert_eq!((status, reacquired["outcome"].clone(), reacquired["session"]["status"].clone()),
        (StatusCode::OK, json!("reacquired"), json!("active")), "{reacquired}");
    let (status, current) = heartbeat(Some(&second)).await;
    assert_eq!((status, current["outcome"].clone()), (StatusCode::OK, json!("heartbeat_recorded")), "{current}");

    // The replaced process can neither reuse, renew nor close the session,
    // with its old token or with none, and nothing changes.
    let before = shown().await;
    assert_eq!(before.0, StatusCode::OK, "{}", before.1);
    for stale in [Some(first.as_str()), None] {
        for refused in [create(stale, json!({"lease_seconds":5,"max_concurrent_activities":9})).await, heartbeat(stale).await, close(stale).await] {
            assert_eq!((refused.0, refused.1["reason"].clone()), (StatusCode::CONFLICT, json!("stale_worker_registration")), "{}", refused.1);
        }
        assert_eq!(shown().await, before, "a refused request changes nothing");
    }
    let (status, invalid) = published_schemas::refusing("a malformed registration token", close(Some("not-a-token"))).await;
    assert_eq!((status, invalid["errors"]["registration_token"][0].clone()),
        (StatusCode::UNPROCESSABLE_ENTITY, json!("The registration token field format is invalid.")), "{invalid}");
    let (status, closed) = close(Some(&second)).await;
    assert_eq!((status, closed["outcome"].clone()), (StatusCode::OK, json!("closed")), "{closed}");
}

// Deregistration deletes the registration and leaves the session for
// holder-loss handling. The former process, with its token or without, can
// neither renew nor close the session, and nothing changes: a token worker
// deregistered through the fenced route, a published one through the plain one.
#[tokio::test]
async fn a_deregistered_worker_can_neither_renew_nor_close_its_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for sends_token in [true, false] {
        let worker = if sends_token { "gpu-token-worker" } else { "gpu-published-worker" };
        let session = format!("{worker}-state");
        let token = if sends_token {
            register_token_holder(&app, worker, "sessions").await
        } else {
            register_holder(&app, worker, "sessions").await
        };
        let mut body = json!({"worker_id":worker,"session_id":session,"requirements":["gpu"]});
        if sends_token {
            body["registration_token"] = json!(token);
        }
        let (status, created) = create(&app, body).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let shown_path = format!("/api/worker-sessions/{session}");
        let shown = || request(&app, "GET", &shown_path, Value::Null);
        let (status, deregistered) = if sends_token {
            request(&app, "POST", &format!("/api/worker/registrations/{worker}/deregister"), json!({"registration_token":token})).await
        } else {
            request(&app, "DELETE", &format!("/api/workers/{worker}"), json!({})).await
        };
        assert_eq!(status, StatusCode::OK, "{deregistered}");
        // The session shows its holder lost on read, as PHP's does; that read
        // settles it before the refused requests are compared with it.
        let before = shown().await;
        assert_eq!((before.0, before.1["session"]["status"].clone()), (StatusCode::OK, json!("orphaned")), "{}", before.1);
        for sent in [None, Some(token.as_str())] {
            let with_token = |mut body: Value| {
                body["registration_token"] = json!(sent);
                body
            };
            let (status, renewed) = request(&app, "POST", &format!("/api/worker/sessions/{session}/heartbeat"),
                with_token(json!({"worker_id":worker,"lease_seconds":900}))).await;
            assert_eq!((status, renewed["reason"].clone(), renewed["error"].clone()), (StatusCode::PRECONDITION_FAILED,
                json!("worker_not_registered"), json!("Worker must be registered before renewing a worker session.")), "{renewed}");
            let (status, closed) = request(&app, "DELETE", &format!("/api/worker/sessions/{session}"),
                with_token(json!({"worker_id":worker}))).await;
            assert_eq!((status, closed["reason"].clone(), closed["error"].clone()), (StatusCode::PRECONDITION_FAILED,
                json!("worker_not_registered"), json!("Worker must be registered before closing a worker session.")), "{closed}");
            assert_eq!(shown().await, before, "a refused request changes nothing");
        }
    }
}

// A registration fenced as superseded (plain deregistration commits that
// before deleting the row, and lease recovery supersedes a stale holder) can
// neither create, renew nor close a session until the worker registers again.
#[tokio::test]
async fn a_superseded_registration_can_neither_create_renew_nor_close_its_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for sends_token in [true, false] {
        let worker = if sends_token { "gpu-token-worker" } else { "gpu-published-worker" };
        let session = format!("{worker}-state");
        let token = if sends_token {
            register_token_holder(&app, worker, "sessions").await
        } else {
            register_holder(&app, worker, "sessions").await
        };
        let sent = sends_token.then_some(token.as_str());
        let with_token = |mut body: Value| {
            if let Some(sent) = sent {
                body["registration_token"] = json!(sent);
            }
            body
        };
        let (status, created) = create(&app, with_token(json!({"worker_id":worker,"session_id":session,"requirements":["gpu"]}))).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        // Test-owned literal only.
        database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_worker_registrations SET status='superseded' WHERE worker_id='{worker}'"))).await;
        let shown_path = format!("/api/worker-sessions/{session}");
        let shown = || request(&app, "GET", &shown_path, Value::Null);
        let before = shown().await;
        assert_eq!(before.0, StatusCode::OK, "{}", before.1);
        for refused in [
            create(&app, with_token(json!({"worker_id":worker,"session_id":session,"requirements":["gpu"],"lease_seconds":5}))).await,
            request(&app, "POST", &format!("/api/worker/sessions/{session}/heartbeat"), with_token(json!({"worker_id":worker,"lease_seconds":900}))).await,
            request(&app, "DELETE", &format!("/api/worker/sessions/{session}"), with_token(json!({"worker_id":worker}))).await,
        ] {
            assert_eq!((refused.0, refused.1["reason"].clone(), refused.1["remediation"].clone()), (StatusCode::CONFLICT,
                json!("worker_registration_superseded"), json!("Restart and register the worker with a new worker_id.")), "{}", refused.1);
        }
        assert_eq!(shown().await, before, "a refused request changes nothing");
    }
}

// A session-bound activity claim by the replacement takes the orphaned
// session through reacquisition, so the claim names the replacement's
// registration as the holder.
#[tokio::test]
async fn a_same_id_replacement_reacquires_a_session_through_an_activity_claim() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_holder(&app, "gpu-worker", "test").await;
    let (status, created) = create(&app, json!({"worker_id":"gpu-worker","session_id":"gpu-claim","requirements":["gpu"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    start(&app, "replacement-run").await;
    let task = poll(&app, "gpu-worker", "workflow").await;
    let (status, done) = finish_task(&app, &task, json!([bound(json!({"session_id":"gpu-claim","requirements":["gpu"]}))])).await;
    assert_eq!(status, StatusCode::OK, "{done}");

    register_holder(&app, "gpu-worker", "test").await;
    let (status, shown) = request(&app, "GET", "/api/worker-sessions/gpu-claim", Value::Null).await;
    assert_eq!((status, shown["session"]["status"].clone(), shown["session"]["failure_reason"].clone()),
        (StatusCode::OK, json!("orphaned"), json!("worker_registration_replaced")), "{shown}");
    let claimed = poll(&app, "gpu-worker", "activity").await;
    assert_eq!((claimed["worker_session"]["session_id"].clone(), claimed["worker_session"]["lease_owner"].clone()),
        (json!("gpu-claim"), json!("gpu-worker")), "{claimed}");
    let (status, shown) = request(&app, "GET", "/api/worker-sessions/gpu-claim", Value::Null).await;
    assert_eq!((status, shown["session"]["status"].clone(), shown["session"]["failure_reason"].clone()),
        (StatusCode::OK, json!("active"), Value::Null), "{shown}");
}

// Only a worker that registered `worker_sessions` can hold a session
// (Server #1880). A protocol 1.8+ worker without the opt-in never renews or
// closes a session, so it doesn't see a session activity, even one with no
// requirements, and no session is created for it; it still takes the run's
// ordinary activity. The opted-in worker claims the session activity and
// becomes its holder.
#[tokio::test]
async fn only_an_opted_in_worker_claims_a_session_activity_and_holds_the_session() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    session_worker(&app, "plain", json!([])).await;
    session_worker(&app, "opted", json!(["worker_sessions"])).await;
    start(&app, "opt-in-run").await;
    let task = poll(&app, "opted", "workflow").await;
    let ordinary = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))});
    let (status, done) = finish_task(&app, &task, json!([bound(json!({"session_id":"opt-in"})), ordinary])).await;
    assert_eq!(status, StatusCode::OK, "{done}");

    let taken = poll(&app, "plain", "activity").await;
    assert!(taken["task_id"].is_string(), "the ordinary activity is unaffected: {taken}");
    assert!(taken.get("worker_session").is_none_or(Value::is_null), "{taken}");
    assert!(poll(&app, "plain", "activity").await.is_null(), "a worker without the opt-in doesn't see the session activity");
    let (status, _) = request(&app, "GET", "/api/worker-sessions/opt-in", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no session for a worker that didn't opt in");

    let held = poll(&app, "opted", "activity").await;
    assert_eq!((held["worker_session"]["session_id"].clone(), held["worker_session"]["lease_owner"].clone()),
        (json!("opt-in"), json!("opted")), "{held}");
    let (status, shown) = request(&app, "GET", "/api/worker-sessions/opt-in", Value::Null).await;
    assert_eq!((status, shown["session"]["status"].clone(), shown["session"]["lease_owner"].clone()),
        (StatusCode::OK, json!("active"), json!("opted")), "{shown}");
}

pub(super) async fn close(app: &Router, worker: &str, session: &str, reason: Value) -> (StatusCode, Value) {
    request(app, "DELETE", &format!("/api/worker/sessions/{session}"), json!({"worker_id":worker,"reason":reason})).await
}

pub(super) async fn session_state(app: &Router, session: &str) -> (Value, Value, Value) {
    let (status, shown) = request(app, "GET", &format!("/api/worker-sessions/{session}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let session = &shown["session"];
    (session["status"].clone(), session["failure_reason"].clone(), session["lease_owner"].clone())
}

/// Completes the session's activity that `worker` holds, and schedules the next one.
async fn next_step(app: &Router, worker: &str, activity: &Value, session: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"lease_owner":worker,"activity_attempt_id":activity["activity_attempt_id"],"result":envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = poll(app, worker, "workflow").await;
    let (status, body) = finish_task(app, &task, json!([bound(session.clone())])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// A worker that stops in the ordinary way closes its sessions with the reason
// `worker_shutdown`. Another worker takes them over at once, also one that
// already waits in a poll, and again after the next restart (Server #2196).
#[tokio::test]
async fn a_worker_that_stops_leaves_its_sessions_to_the_next_one() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    for name in ["first", "second", "third"] {
        session_worker(&app, name, json!(["worker_sessions"])).await;
    }
    start(&app, "restarted").await;
    let session = json!({"session_id":"files","lease_seconds":3600});
    let task = poll(&app, "first", "workflow").await;
    let (status, done) = finish_task(&app, &task, json!([bound(session.clone())])).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    let mut activity = poll(&app, "first", "activity").await;

    for (stopping, next) in [("first", "second"), ("second", "third")] {
        assert_eq!(activity["worker_session"]["lease_owner"], stopping, "{activity}");
        next_step(&app, stopping, &activity, &session).await;
        assert!(poll(&app, next, "activity").await.is_null(), "{stopping} still holds the session");
        let began = std::time::Instant::now();
        let waiting = tokio::spawn({
            let app = app.clone();
            async move { poll_with_timeout(&app, next, "activity", 20).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The answer can get lost, and the worker closes the session again.
        let (status, closed) = close(&app, stopping, "files", json!("worker_shutdown")).await;
        assert_eq!((status, &closed["outcome"], &closed["admitted"], &closed["session"]["status"]),
            (StatusCode::OK, &json!("closed"), &json!(true), &json!("orphaned")), "{closed}");
        activity = waiting.await.unwrap();
        assert!(began.elapsed() < Duration::from_secs(10), "the waiting poll takes the session at once: {:?}", began.elapsed());
        assert_eq!(session_state(&app, "files").await, (json!("active"), Value::Null, json!(next)));
        let (status, late) = close(&app, stopping, "files", json!("worker_shutdown")).await;
        assert_eq!((status, &late["reason"]), (StatusCode::CONFLICT, &json!("session_owner_mismatch")), "{late}");
    }
}

// Only a stopping worker leaves a session open. One that was closed for any
// other reason stays closed when its worker stops. Nobody takes it over, but a
// new one can start under its ID, and under that of one that has expired, or
// that no other worker may take over.
#[tokio::test]
async fn a_session_that_was_closed_on_purpose_stays_closed_when_its_worker_stops() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    session_worker(&app, "holder", json!(["worker_sessions"])).await;
    session_worker(&app, "other", json!(["worker_sessions"])).await;
    let reacquire = |session: &str| create(&app, json!({"worker_id":"other","session_id":session}));
    for (session, reason) in [("without-a-reason", Value::Null), ("by-an-activity", json!("closed_by_activity"))] {
        let (status, created) = create(&app, json!({"worker_id":"holder","session_id":session})).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (status, closed) = close(&app, "holder", session, reason).await;
        assert_eq!((status, &closed["session"]["status"]), (StatusCode::OK, &json!("closed")), "{closed}");
        let (status, again) = close(&app, "holder", session, json!("worker_shutdown")).await;
        assert_eq!((status, &again["outcome"]), (StatusCode::OK, &json!("already_closed")), "{again}");
        let (status, anew) = reacquire(session).await;
        assert_eq!((status, &anew["outcome"]), (StatusCode::CREATED, &json!("created")), "{anew}");
    }

    let (status, created) = create(&app, json!({"worker_id":"holder","session_id":"mine","allow_reacquire_after_failure":false})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, closed) = close(&app, "holder", "mine", json!("worker_shutdown")).await;
    assert_eq!((status, &closed["session"]["status"]), (StatusCode::OK, &json!("orphaned")), "{closed}");
    let (status, anew) = reacquire("mine").await;
    assert_eq!((status, &anew["outcome"]), (StatusCode::CREATED, &json!("created")), "{anew}");

    let (status, created) = create(&app, json!({"worker_id":"holder","session_id":"short","ttl_seconds":1})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (status, closed) = close(&app, "holder", "short", json!("worker_shutdown")).await;
    assert_eq!((status, &closed["session"]["failure_reason"]), (StatusCode::OK, &json!("ttl_expired")), "{closed}");
    let (status, anew) = reacquire("short").await;
    assert_eq!((status, &anew["outcome"]), (StatusCode::CREATED, &json!("created")), "{anew}");
}
