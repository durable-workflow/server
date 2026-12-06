use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use durable_workflow_server::runtime::{Runtime, router};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
        .header("x-durable-workflow-protocol-version", "1.19")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn every_worker_proves_its_registration_by_default() {
    assert!(
        std::env::var_os("DW_WORKER_LEASE_CREDENTIAL").is_none(),
        "the default-policy test requires DW_WORKER_LEASE_CREDENTIAL to be unset"
    );
    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(
        directory.path().join("runtime.sqlite").to_str().unwrap(),
        "test-token".into(),
    )
    .await
    .unwrap();
    let app = router(runtime.clone());

    let (status, registered) = request(
        &app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": "default-required-worker",
            "task_queue": "test",
            "runtime": "php",
            "supported_workflow_types": [],
            "supported_activity_types": [],
            "capabilities": [],
            "capability_manifest": {
                "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
                "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
                "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"}
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");
    assert_eq!(
        registered["server_capabilities"]["lease_registration_token"]["required_for_every_worker"],
        true,
        "{registered}"
    );
    let token = registered["registration_token"].as_str().unwrap();

    let (status, body) = request(
        &app,
        "POST",
        "/api/worker/heartbeat",
        json!({"worker_id": "default-required-worker"}),
    )
    .await;
    assert_eq!(
        (status, body["reason"].as_str()),
        (StatusCode::CONFLICT, Some("lease_credential_mismatch")),
        "{body}"
    );

    let (status, body) = request(
        &app,
        "DELETE",
        "/api/worker/registrations/default-required-worker",
        Value::Null,
    )
    .await;
    assert_eq!(
        (status, body["reason"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("worker_deregistration_requires_registration_token")
        ),
        "{body}"
    );

    let (status, body) = request(
        &app,
        "POST",
        "/api/worker/heartbeat",
        json!({"worker_id": "default-required-worker", "registration_token": token}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    runtime.close().await;
}
