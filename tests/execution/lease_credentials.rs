//! A lease owner and attempt are readable by other workers, so a worker that
//! declares `lease_registration_token` proves each lease request with its
//! current registration token.
use super::*;

async fn register_with(app: &Router, worker: &str, capabilities: Value) -> String {
    let (status, body) = request(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Workers send the token only to a server that advertises it.
    assert_eq!(body["server_capabilities"]["lease_registration_token"]["supported"], true, "{body}");
    assert_eq!(body["server_capabilities"]["lease_registration_token"]["field"], "registration_token", "{body}");
    body["registration_token"].as_str().expect("registration token").to_owned()
}

fn with_token(mut body: Value, token: Option<&str>) -> Value {
    if let Some(token) = token {
        body["registration_token"] = json!(token);
    }
    body
}

async fn task_request(app: &Router, task: &Value, action: &str, token: Option<&str>) -> (StatusCode, Value) {
    let body = match action {
        "complete" => completion(task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])),
        _ => json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]}),
    };
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/{action}", task["task_id"].as_str().unwrap()),
        with_token(body, token)).await
}

#[tokio::test]
async fn a_declaring_worker_proves_each_workflow_lease_request_with_its_registration_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let token = register_with(&app, "keyed-worker", json!(["lease_registration_token"])).await;
    start(&app, "keyed-lease").await;
    let task = poll(&app, "keyed-worker", "workflow").await;
    assert_eq!(task["lease_owner"], "keyed-worker");

    // Everything another worker can learn (owner, attempt, task id) is not
    // enough without the token, and a wrong token is refused the same way.
    for action in ["heartbeat", "complete"] {
        for presented in [None, Some("0123456789abcdef0123456789abcdef")] {
            let (status, body) = task_request(&app, &task, action, presented).await;
            assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{action}: {body}");
            assert!(body.get("lease_owner").is_none() && body.get("registration_token").is_none(), "{body}");
        }
    }

    let (status, body) = task_request(&app, &task, "heartbeat", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = task_request(&app, &task, "complete", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_replaced_registration_token_no_longer_proves_the_lease() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let first = register_with(&app, "rekeyed-worker", json!(["lease_registration_token"])).await;
    start(&app, "rekeyed-lease").await;
    let second = register_with(&app, "rekeyed-worker", json!(["lease_registration_token"])).await;
    assert_ne!(first, second);
    let task = poll(&app, "rekeyed-worker", "workflow").await;
    let (status, body) = task_request(&app, &task, "heartbeat", Some(&first)).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{body}");
    let (status, body) = task_request(&app, &task, "heartbeat", Some(&second)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_worker_that_did_not_declare_the_capability_keeps_working_without_a_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_with(&app, "legacy-worker", json!([])).await;
    start(&app, "legacy-lease").await;
    let task = poll(&app, "legacy-worker", "workflow").await;
    let (status, body) = task_request(&app, &task, "complete", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_declaring_worker_is_released_only_through_the_fenced_deregistration() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_with(&app, "fenced-worker", json!(["lease_registration_token"])).await;
    let (status, body) = request(&app, "DELETE", "/api/worker/registrations/fenced-worker", Value::Null).await;
    assert_eq!((status, body["reason"].as_str()),
        (StatusCode::CONFLICT, Some("worker_deregistration_requires_registration_token")), "{body}");
    register_with(&app, "plain-worker", json!([])).await;
    let (status, body) = request(&app, "DELETE", "/api/worker/registrations/plain-worker", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[test]
fn the_lease_credential_setting_accepts_only_its_documented_values() {
    use durable_workflow_server::config_audit::{WorkerLeaseCredential, worker_lease_credential};
    let with = |value: Option<&'static str>| move |name: &str| {
        assert_eq!(name, "DW_WORKER_LEASE_CREDENTIAL");
        value.map(str::to_owned)
    };
    assert_eq!(worker_lease_credential(with(None)), Ok(WorkerLeaseCredential::Required));
    assert_eq!(worker_lease_credential(with(Some(""))), Ok(WorkerLeaseCredential::Required));
    assert_eq!(worker_lease_credential(with(Some("declared"))), Ok(WorkerLeaseCredential::Declared));
    assert_eq!(worker_lease_credential(with(Some(" required "))), Ok(WorkerLeaseCredential::Required));
    for typo in ["require", "Required", "REQUIRED", "true", "1", "strict", "optional", "declared,required"] {
        assert!(worker_lease_credential(with(Some(typo))).is_err(), "{typo} must be refused");
    }
}

/// Ordinary rotation: a worker that registers again (a restart) gets a new
/// token, its replaced lease is released, and the next claim settles with
/// the new token only. A worker without the capability rotates as before.
#[tokio::test]
async fn ordinary_registration_rotation_moves_the_lease_credential_to_the_new_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (worker, capabilities) in [("rotating-keyed", json!(["lease_registration_token"])), ("rotating-plain", json!([]))] {
        let first = register_with(&app, worker, capabilities.clone()).await;
        start(&app, &format!("{worker}-run")).await;
        let replaced = poll(&app, worker, "workflow").await;
        assert_eq!(replaced["workflow_task_attempt"], 1, "{worker}");
        let second = register_with(&app, worker, capabilities.clone()).await;
        assert_ne!(first, second, "{worker}");
        let current = poll(&app, worker, "workflow").await;
        assert_eq!((current["task_id"].clone(), current["workflow_task_attempt"].clone()),
            (replaced["task_id"].clone(), json!(2)), "{worker}");
        // The replaced attempt is fenced whatever token it carries.
        let (status, body) = task_request(&app, &replaced, "heartbeat", Some(&second)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{worker}: {body}");
        if capabilities.as_array().unwrap().is_empty() {
            let (status, body) = task_request(&app, &current, "complete", None).await;
            assert_eq!(status, StatusCode::OK, "{worker}: {body}");
            continue;
        }
        let (status, body) = task_request(&app, &current, "complete", Some(&first)).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{body}");
        let (status, body) = task_request(&app, &current, "complete", Some(&second)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

/// A declaring worker's fleet heartbeat carries its token too, so another
/// worker cannot keep a stopped worker listed as active.
#[tokio::test]
async fn a_declaring_worker_proves_its_heartbeat_with_its_registration_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let token = register_with(&app, "beating-keyed", json!(["lease_registration_token"])).await;
    for presented in [None, Some("0123456789abcdef0123456789abcdef")] {
        let (status, body) = request(&app, "POST", "/api/worker/heartbeat",
            with_token(json!({"worker_id":"beating-keyed"}), presented)).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{body}");
    }
    let (status, body) = request(&app, "POST", "/api/worker/heartbeat",
        with_token(json!({"worker_id":"beating-keyed"}), Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    register_with(&app, "beating-plain", json!([])).await;
    let (status, body) = request(&app, "POST", "/api/worker/heartbeat", json!({"worker_id":"beating-plain"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

async fn poll_with_token(app: &Router, worker: &str, kind: &str, token: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,"registration_token":token})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// Registers a declaring worker that runs workflows and activities, then
/// leases one activity task to it.
async fn declaring_activity_lease(app: &Router, worker: &str, workflow: &str) -> (String, Value) {
    let (status, body) = request(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":["activity"],"capabilities":["lease_registration_token"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["registration_token"].as_str().expect("registration token").to_owned();
    start(app, workflow).await;
    let task = poll_with_token(app, worker, "workflow", &token).await;
    let schedule = completion(&task, json!([{"type":"schedule_activity","activity_type":"activity","arguments":envelope(Payload::Array(vec![]))}]));
    let (status, body) = request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        with_token(schedule, Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let activity = poll_with_token(app, worker, "activity", &token).await;
    assert_eq!(activity["lease_owner"], worker, "{activity}");
    (token, activity)
}

#[tokio::test]
async fn a_declaring_worker_proves_activity_continuation_history_and_completion() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (token, activity) = declaring_activity_lease(&app, "continuing-worker", "keyed-continuation").await;
    let task_id = activity["task_id"].as_str().unwrap();
    let lease = json!({"lease_owner":"continuing-worker","activity_attempt_id":activity["activity_attempt_id"]});
    let history_path = format!("/api/worker/activity-tasks/{task_id}/continuation/history");

    // The run's history is not readable with the public lease identifiers alone.
    for presented in [None, Some("0123456789abcdef0123456789abcdef")] {
        let (status, body) = request(&app, "POST", &history_path, with_token(lease.clone(), presented)).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{body}");
        assert!(body.get("history_events").is_none(), "{body}");
    }
    let (status, history) = request(&app, "POST", &history_path, with_token(lease.clone(), Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{history}");

    // The continuation completes the workflow task inside the same request;
    // the token the activity request carries proves that nested lease too.
    let mut body = with_token(lease, Some(&token));
    body["result"] = envelope(Payload::Long(7));
    body["workflow_poll"] = json!({"worker_id":"continuing-worker","task_queue":"test","poll_request_id":"keyed-continuation-poll","timeout_seconds":0});
    body["continuation"] = json!({"version":1,"history_through_sequence":history["history_through_sequence"],
        "history_last_event_id":history["history_last_event_id"],
        "commands":[{"type":"complete_workflow","result":envelope(Payload::Long(7))}]});
    let (status, done) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/continuation/complete"), body).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    // The nested workflow-task completion ran: the continuation was accepted,
    // not declined before reaching it.
    assert_eq!(done["continuation"]["outcome"], "accepted", "{done}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn activity_lease_requests_refuse_a_missing_or_wrong_registration_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (token, activity) = declaring_activity_lease(&app, "exact-worker", "exact-token").await;
    let task_id = activity["task_id"].as_str().unwrap();
    let lease = json!({"lease_owner":"exact-worker","activity_attempt_id":activity["activity_attempt_id"]});
    let wrong = "0123456789abcdef0123456789abcdef";
    for (action, presented) in [("heartbeat", None), ("heartbeat", Some(wrong)), ("renew-lease", None), ("renew-lease", Some(wrong))] {
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/{action}"),
            with_token(lease.clone(), presented)).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{action}: {body}");
    }
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/heartbeat"),
        with_token(lease.clone(), Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut complete = with_token(lease, Some(&token));
    complete["result"] = envelope(Payload::Long(1));
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/complete"), complete).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_administrator_removes_a_declaring_worker_without_its_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_with(&app, "removed-worker", json!(["lease_registration_token"])).await;
    // The worker plane's unfenced route still refuses a declaring worker.
    let (status, body) = request(&app, "DELETE", "/api/worker/registrations/removed-worker", Value::Null).await;
    assert_eq!((status, body["reason"].as_str()),
        (StatusCode::CONFLICT, Some("worker_deregistration_requires_registration_token")), "{body}");
    let (status, body) = request(&app, "DELETE", "/api/workers/removed-worker", Value::Null).await;
    assert_eq!((status, body["outcome"].as_str()), (StatusCode::OK, Some("deregistered")), "{body}");
    let (status, body) = request(&app, "DELETE", "/api/workers/never-registered", Value::Null).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::NOT_FOUND, Some("worker_not_found")), "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_declaring_worker_proves_workflow_task_failure_and_history_reads() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let token = register_with(&app, "failing-worker", json!(["lease_registration_token"])).await;
    start(&app, "keyed-failure").await;
    let task = poll(&app, "failing-worker", "workflow").await;
    let task_id = task["task_id"].as_str().unwrap();
    let lease = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    let mut failure = lease.clone();
    failure["failure"] = json!({"message":"keyed failure","type":"RuntimeError"});
    for (action, body) in [("history", lease.clone()), ("fail", failure.clone())] {
        for presented in [None, Some("0123456789abcdef0123456789abcdef")] {
            let (status, answer) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{task_id}/{action}"),
                with_token(body.clone(), presented)).await;
            assert_eq!((status, answer["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{action}: {answer}");
        }
    }
    let (status, history) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{task_id}/history"),
        with_token(lease, Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let (status, failed) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{task_id}/fail"),
        with_token(failure, Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{failed}");
    runtime.close().await;
    database.remove().await;
}

/// Even after a run is cancelled, `heartbeat_activity` must still prove the
/// registration token before returning lease/run details.
#[tokio::test]
async fn activity_heartbeat_on_cancelled_run_still_requires_registration_token() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (token, activity) = declaring_activity_lease(&app, "cancelled-hb-worker", "keyed-cancelled-hb").await;
    let task_id = activity["task_id"].as_str().unwrap();
    let (cancel_status, cancel_body) = request(&app, "POST", "/api/workflows/keyed-cancelled-hb/terminate", json!({})).await;
    assert_eq!(cancel_status, StatusCode::OK, "{cancel_body}");

    let lease = json!({"lease_owner":"cancelled-hb-worker","activity_attempt_id":activity["activity_attempt_id"]});
    for presented in [None, Some("0123456789abcdef0123456789abcdef")] {
        let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/heartbeat"),
            with_token(lease.clone(), presented)).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{body}");
    }
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{task_id}/heartbeat"),
        with_token(lease, Some(&token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cancel_requested"], true, "{body}");
    runtime.close().await;
    database.remove().await;
}

/// Prepared local-activity routes (checkpoint, prepare, control, heartbeat and
/// outcome) all require the declaring worker's registration token.
#[tokio::test]
async fn a_declaring_worker_proves_prepared_local_activity_routes() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, registered) = request_protocol(
        &app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": "local-keyed-worker",
            "task_queue": "test",
            "runtime": "php",
            "supported_workflow_types": ["echo"],
            "supported_activity_types": [],
            "capabilities": ["lease_registration_token", "cooperative_cancellation", "prepared_local_activities"],
        }),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    let token = registered["registration_token"].as_str().expect("registration token").to_owned();
    start(&app, "keyed-local-activity").await;
    let (poll_status, polled) = request_protocol(
        &app,
        "POST",
        "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"local-keyed-worker","task_queue":"test","timeout_seconds":0,"registration_token":token}),
        "1.20",
    )
    .await;
    assert_eq!(poll_status, StatusCode::OK, "{polled}");
    let task = polled["task"].clone();
    let task_id = task["task_id"].as_str().unwrap();
    let wrong = "0123456789abcdef0123456789abcdef";

    let checkpoint_body = json!({
        "lease_owner": "local-keyed-worker",
        "workflow_task_attempt": task["workflow_task_attempt"],
        "checkpoint_id": "cp-1",
        "start_sequence": 1,
        "commands": [{"type":"record_side_effect","result":envelope(Payload::Long(1))}],
    });
    for presented in [None, Some(wrong)] {
        let (status, body) = request_protocol(&app, "POST",
            &format!("/api/worker/workflow-tasks/{task_id}/local-activities/checkpoint"),
            with_token(checkpoint_body.clone(), presented), "1.20").await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "checkpoint: {body}");
    }
    let (status, body) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{task_id}/local-activities/checkpoint"),
        with_token(checkpoint_body, Some(&token)), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let prepare_body = json!({
        "lease_owner": "local-keyed-worker",
        "workflow_task_attempt": task["workflow_task_attempt"],
        "sequence": 2,
        "worker_attempt_id": "wa-1",
        "descriptor": {"type":"record_local_activity","activity_type":"greet","arguments":envelope(Payload::Long(3))},
    });
    for presented in [None, Some(wrong)] {
        let (status, body) = request_protocol(&app, "POST",
            &format!("/api/worker/workflow-tasks/{task_id}/local-activities/prepare"),
            with_token(prepare_body.clone(), presented), "1.20").await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "prepare: {body}");
    }
    let (status, prepared) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{task_id}/local-activities/prepare"),
        with_token(prepare_body, Some(&token)), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let attempt_id = prepared["activity_attempt_id"].as_str().expect("attempt id");

    let control_body = json!({
        "lease_owner": "local-keyed-worker",
        "workflow_task_attempt": task["workflow_task_attempt"],
        "renew_lease": true,
    });
    let hb_body = json!({
        "lease_owner": "local-keyed-worker",
        "workflow_task_attempt": task["workflow_task_attempt"],
        "progress": {"message": "working"},
    });
    let outcome_body = json!({
        "lease_owner": "local-keyed-worker",
        "workflow_task_attempt": task["workflow_task_attempt"],
        "report": {"outcome": "completed", "result": envelope(Payload::Long(9))},
    });
    for (op, body) in [("control", control_body.clone()), ("heartbeat", hb_body.clone()), ("outcome", outcome_body.clone())] {
        for presented in [None, Some(wrong)] {
            let (status, answer) = request_protocol(&app, "POST",
                &format!("/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/{op}"),
                with_token(body.clone(), presented), "1.20").await;
            assert_eq!((status, answer["reason"].as_str()), (StatusCode::CONFLICT, Some("lease_credential_mismatch")), "{op}: {answer}");
        }
    }
    for (op, body) in [("control", control_body), ("heartbeat", hb_body), ("outcome", outcome_body)] {
        let (status, answer) = request_protocol(&app, "POST",
            &format!("/api/worker/workflow-tasks/{task_id}/local-activities/{attempt_id}/{op}"),
            with_token(body, Some(&token)), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
    }
    runtime.close().await;
    database.remove().await;
}

/// An empty configured token or empty bearer credential must never authenticate
/// any request (defense against GHSA-jxp2-f3xw-mgpf class failures).
#[tokio::test]
async fn empty_tokens_never_authenticate() {
    let database = TestDatabase::new().await;
    assert!(database.open_with_token("").await.is_err(), "empty primary token must be refused");
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_role_tokens(Some(String::new()), Some(String::new()), Some(String::new()))
        .with_viewer_token(Some(String::new()))
        .with_metrics_token(Some(String::new()));
    let app = router(runtime.clone());
    for auth_header in [None, Some(""), Some("Bearer "), Some("Bearer")] {
        let mut builder = Request::builder()
            .method("GET")
            .uri("/api/workflows")
            .header("x-durable-workflow-control-plane-version", "2");
        if let Some(value) = auth_header {
            builder = builder.header("authorization", value);
        }
        let response = app.clone().oneshot(builder.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "header={auth_header:?}");
    }
    // Empty role tokens do not block or degrade a valid primary credential.
    let ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/workflows")
                .header("authorization", "Bearer test-token")
                .header("x-durable-workflow-control-plane-version", "2")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}
