//! A lease owner and attempt are readable by other workers, so a worker that
//! declares `lease_registration_token` proves each lease request with its
//! current registration token.
use super::*;

async fn register_with(app: &Router, worker: &str, capabilities: Value) -> String {
    let (status, body) = request(app, "POST", "/api/worker/register",
        json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
            "supported_activity_types":[],"capabilities":capabilities})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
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
