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
