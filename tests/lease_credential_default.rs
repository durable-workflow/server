use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use durable_workflow_server::runtime::{Runtime, router};
use serde_json::{Value, json};
use tower::ServiceExt;

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let plane = if path.starts_with("/api/worker/") {
        ("x-durable-workflow-protocol-version", "1.19")
    } else {
        ("x-durable-workflow-control-plane-version", "2")
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(plane.0, plane.1)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-namespace", "default")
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

    // An SDK that never sends the token hears so at once, not at its first task.
    for (runtime, version, expected) in [
        ("python", "2.41.0", StatusCode::CONFLICT),
        ("python", "2.63.0", StatusCode::CONFLICT),
        ("python", "2.64.0", StatusCode::CREATED),
        ("php", "3.48.1", StatusCode::CONFLICT),
        ("rust", "5.10.0", StatusCode::CONFLICT),
    ] {
        let sdk = format!("durable-workflow-{runtime}/{version}");
        let (status, body) = request(
            &app,
            "POST",
            "/api/worker/register",
            json!({
                "worker_id": format!("{runtime}-{version}"),
                "task_queue": "test",
                "runtime": runtime,
                "sdk_version": sdk,
                "capability_manifest": {
                    "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
                    "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
                    "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"}
                }
            }),
        )
        .await;
        assert_eq!(status, expected, "{sdk}: {body}");
        if expected == StatusCode::CONFLICT {
            assert_eq!(body["reason"], "worker_sdk_too_old", "{body}");
            assert_eq!(body["registered"], false, "{body}");
            let message = body["message"].as_str().unwrap();
            assert!(message.contains(&format!("SDK {version} can't complete tasks on this Server. Upgrade to ")), "{message}");
        }
    }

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

    // Worker sessions are leases too: the default requires the token there.
    let session = json!({"worker_id": "default-required-worker", "session_id": "default-required-session"});
    let (status, body) = request(&app, "POST", "/api/worker/sessions", session.clone()).await;
    assert_eq!(
        (status, body["reason"].as_str()),
        (StatusCode::CONFLICT, Some("stale_worker_registration")),
        "{body}"
    );
    let mut proven = session;
    proven["registration_token"] = json!(token);
    let (status, body) = request(&app, "POST", "/api/worker/sessions", proven).await;
    assert_ne!(body["reason"].as_str(), Some("stale_worker_registration"), "{body}");
    assert!(status.is_success() || status == StatusCode::CONFLICT || status == StatusCode::PRECONDITION_FAILED, "{status}: {body}");

    // An administrator removes a worker without the worker's token.
    let (status, body) = request(&app, "DELETE", "/api/workers/default-required-worker", Value::Null).await;
    assert_eq!((status, body["outcome"].as_str()), (StatusCode::OK, Some("deregistered")), "{body}");

    runtime.close().await;
}
