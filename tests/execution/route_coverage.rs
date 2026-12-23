use super::*;

/// A named namespace serves every route that the default namespace serves.
/// Unknown paths and methods get the same answer in both.
#[tokio::test]
async fn unknown_routes_and_methods_are_refused_alike_in_every_namespace() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/namespaces", json!({"name":"billing","description":"Billing","retention_days":7})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for namespace in ["default", "billing"] {
        for (method, path, status, reason) in [
            ("GET", "/api/worker/nothing-here", StatusCode::NOT_FOUND, "not_found"),
            ("POST", "/api/deployments/v1/nothing", StatusCode::NOT_FOUND, "not_found"),
            ("GET", "/api/worker/workflow-tasks/poll", StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
        ] {
            let request = Request::builder().method(method).uri(path)
                .header("authorization", "Bearer test-token")
                .header("x-namespace", namespace)
                .header("x-durable-workflow-control-plane-version", "2")
                .header("x-durable-workflow-protocol-version", "1.20")
                .header(super::published_schemas::UNCHECKED_REQUEST_HEADER, "unknown deployment action")
                .body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{method} {path} in {namespace}");
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
            assert_eq!(body["reason"], reason, "{method} {path} in {namespace}: {body}");
        }
    }
}

// Server #1006: an empty workflow ID (`/api/workflows/`) is not found; the list route without the slash still lists.
#[tokio::test]
async fn an_empty_trailing_segment_is_not_found() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "GET", "/api/workflows/", Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = request(&app, "GET", "/api/workflows", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
