//! The read-only `viewer` role (server#1691): `DW_VIEWER_TOKEN` or a viewer
//! runtime credential reads what an operator reads, the `/api/system/*`
//! diagnostics and cluster discovery, and may run workflow queries. Every
//! write stays operator or admin.
use super::*;
use admission::admission_http;

const VIEWER: &str = "viewer-token";
const VIEWER_CREDENTIAL: &str = "dwr_fixture_viewer_default_0123456789";

fn configured(runtime: Runtime) -> Runtime {
    runtime
        .with_role_tokens(Some("worker-token".into()), Some("operator-token".into()), Some("admin-token".into()))
        .with_viewer_token(Some(VIEWER.into()))
}

async fn call(app: &Router, token: &str, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let worker = path.starts_with("/api/worker/");
    let (status, _, body) = admission_http(
        app, method, path, worker, Some(token), Some(if worker { "1.20" } else { "2" }), Some("default"), body,
    )
    .await;
    (status, body)
}

#[tokio::test]
async fn the_viewer_reads_and_queries_but_every_write_is_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let legacy = router(runtime.clone());
    let started = start(&legacy, "viewer-run").await;
    let run = started["run_id"].as_str().unwrap();
    let app = router(configured(runtime.clone()));
    let reads = [
        "/api/cluster/info".to_owned(),
        "/api/namespaces".to_owned(),
        "/api/namespaces/default".to_owned(),
        "/api/workflows".to_owned(),
        "/api/workflows?status=running&page_size=5".to_owned(),
        "/api/workflows/viewer-run".to_owned(),
        format!("/api/workflows/viewer-run/runs/{run}"),
        format!("/api/workflows/viewer-run/runs/{run}/history"),
        format!("/api/workflows/viewer-run/runs/{run}/debug"),
        format!("/api/workflows/viewer-run/runs/{run}/activities"),
        "/api/workflows/viewer-run/runs".to_owned(),
        "/api/workflows/viewer-run/observation".to_owned(),
        "/api/schedules".to_owned(),
        "/api/task-queues".to_owned(),
        "/api/task-queues/test/activity-dispatch".to_owned(),
        "/api/workers".to_owned(),
        "/api/search-attributes".to_owned(),
        "/api/workflow-version-usage?workflow_type=echo&change_id=probe&min_version=1".to_owned(),
        "/api/system/health".to_owned(),
        "/api/system/operator-metrics".to_owned(),
        "/api/system/operator-dashboard".to_owned(),
        "/api/system/operator-dashboard/bounded".to_owned(),
        "/api/system/operator-dashboard/bounded/workflow-types?workflow_types=%5B%22echo%22%5D".to_owned(),
        "/api/system/repair".to_owned(),
        "/api/system/metrics".to_owned(),
    ];
    for path in &reads {
        let (status, body) = call(&app, VIEWER, "GET", path, Value::Null).await;
        assert!(status.is_success(), "viewer GET {path}: {status} {body}");
        // The system reads moved from admin-only to viewer and up, so an
        // operator reads them too (server#1691).
        let (status, body) = call(&app, "operator-token", "GET", path, Value::Null).await;
        assert!(status.is_success(), "operator GET {path}: {status} {body}");
    }
    // A query is a read by contract, so the role check admits it. A workflow
    // that does not exist answers at once, without waiting for a worker.
    for path in ["/api/workflows/missing-run/query/status", "/api/workflows/missing-run/runs/01missingrun/query/status"] {
        let (status, body) = call(&app, VIEWER, "POST", path, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    let writes = [
        ("POST", "/api/workflows".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/workflows/viewer-run/cancel".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/workflows/viewer-run/terminate".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/workflows/viewer-run/repair".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/workflows/viewer-run/signal/go".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/workflows/viewer-run/update/go".to_owned(), json!(["operator", "admin"])),
        ("POST", format!("/api/workflows/viewer-run/runs/{run}/cancel"), json!(["operator", "admin"])),
        ("POST", format!("/api/workflows/viewer-run/runs/{run}/redrive"), json!(["operator", "admin"])),
        ("POST", "/api/schedules".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/schedules/nightly/pause".to_owned(), json!(["operator", "admin"])),
        ("DELETE", "/api/schedules/nightly".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/task-queues/test/activity-dispatch/pause".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/search-attributes".to_owned(), json!(["operator", "admin"])),
        ("POST", "/api/system/repair/pass".to_owned(), json!(["admin"])),
        ("POST", "/api/system/metrics".to_owned(), json!(["admin"])),
        ("POST", "/api/namespaces".to_owned(), json!(["admin"])),
        ("DELETE", "/api/workers/some-worker".to_owned(), json!(["admin"])),
        ("GET", "/api/runtime-credentials".to_owned(), json!(["admin"])),
        ("GET", "/metrics".to_owned(), json!(["metrics", "admin"])),
        ("POST", "/api/worker/workflow-tasks/poll".to_owned(), json!(["worker"])),
    ];
    for (method, path, allowed) in &writes {
        // Reads and deletes declare no body.
        let body = if matches!(*method, "GET" | "DELETE") {
            Value::Null
        } else if path.starts_with("/api/worker/") {
            json!({"worker_id":"viewer-worker","task_queue":"test"})
        } else {
            json!({"reason":"refused"})
        };
        let (status, body) = call(&app, VIEWER, method, path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "viewer {method} {path}: {body}");
        assert_eq!((&body["reason"], &body["role"], &body["allowed_roles"]), (&json!("forbidden"), &json!("viewer"), allowed),
            "viewer {method} {path}");
    }
    // Nothing was written: the run is still open.
    let (status, run_view) = call(&app, VIEWER, "GET", "/api/workflows/viewer-run", Value::Null).await;
    assert_eq!((status, &run_view["status"]), (StatusCode::OK, &json!("pending")), "{run_view}");
    // The other mutating system routes stay admin-only for an operator.
    let (status, body) = call(&app, "operator-token", "POST", "/api/system/repair/pass", json!({})).await;
    assert_eq!((status, &body["allowed_roles"]), (StatusCode::FORBIDDEN, &json!(["admin"])), "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_viewer_token_alone_leaves_the_legacy_token_full_access() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone().with_viewer_token(Some(VIEWER.into())));
    // PHP's role tokens decide whether the legacy token keeps worker-plane
    // access; the native-only viewer credential does not.
    let (status, body) = call(&app, "test-token", "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":"legacy-worker","task_queue":"test","timeout_seconds":0})).await;
    assert_ne!(body["reason"], "forbidden", "{status} {body}");
    let (status, body) = call(&app, VIEWER, "GET", "/api/workflows", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&app, VIEWER, "POST", "/api/workflows/missing/cancel", json!({})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "{body}");
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_viewer_runtime_credential_reads_only_its_tenant() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone().with_auth_options(false, true));
    let (status, created) = call(&app, "test-token", "PUT", "/api/runtime-credentials/viewer-a",
        json!({"token":VIEWER_CREDENTIAL,"subject":"ui:reader","roles":["viewer"],"tenant":"default"})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["roles"], json!(["viewer"]));
    let (status, body) = call(&app, VIEWER_CREDENTIAL, "GET", "/api/workflows", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // System reads can span namespaces, so a tenant-bound credential keeps
    // them admin-only.
    let (status, body) = call(&app, VIEWER_CREDENTIAL, "GET", "/api/system/health", Value::Null).await;
    assert_eq!((status, &body["allowed_roles"]), (StatusCode::FORBIDDEN, &json!(["admin"])), "{body}");
    let (status, body) = call(&app, VIEWER_CREDENTIAL, "POST", "/api/workflows/missing/terminate", json!({})).await;
    assert_eq!((status, &body["role"]), (StatusCode::FORBIDDEN, &json!("viewer")), "{body}");
    // Bound to its tenant like every runtime credential.
    let (status, _, body) = admission_http(&app, "GET", "/api/workflows", false, Some(VIEWER_CREDENTIAL), Some("2"), Some("other"), Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    runtime.close().await;
    database.remove().await;
}
