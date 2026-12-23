//! Waterline sessions and the cookie-authenticated API mount (server#1691):
//! sign-in, the session document, CSRF on writes, sign-out, expiry, id
//! rotation, the failed sign-in limit and the role checks through
//! `{base}/api/*`.
use super::*;
use axum::http::HeaderMap;
use durable_workflow_server::runtime::{WaterlineEnvironment, WaterlineSettings};

pub(super) const VIEWER: &str = "viewer-token";
const OPERATOR_CREDENTIAL: &str = "dwr_fixture_operator_default_0123456789";

pub(super) fn settings(base: &str) -> WaterlineSettings {
    WaterlineSettings::new(base).unwrap()
}

pub(super) fn configured(runtime: Runtime) -> Runtime {
    runtime
        .with_role_tokens(Some("worker-token".into()), Some("operator-token".into()), Some("admin-token".into()))
        .with_viewer_token(Some(VIEWER.into()))
        .with_metrics_token(Some("metrics-token".into()))
        .with_waterline(Some(settings("/waterline")))
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Value,
}

impl Reply {
    fn cookie(&self) -> String {
        self.headers.get("set-cookie").unwrap().to_str().unwrap().to_owned()
    }

    /// The `name=value` pair a browser sends back.
    pub(super) fn session(&self) -> String {
        self.cookie().split(';').next().unwrap().to_owned()
    }

    pub(super) fn csrf(&self) -> String {
        self.body["csrf_token"].as_str().unwrap().to_owned()
    }
}

pub(super) async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Option<Value>) -> Reply {
    // Like the UI, send the control-plane version. A request on the mount
    // without `X-Namespace` acts in the session's namespace.
    let mut request = Request::builder().method(method).uri(uri).header("x-durable-workflow-control-plane-version", "2");
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Reply { status, headers, body }
}

async fn sign_in(app: &Router, body: Value) -> Reply {
    send(app, "POST", "/waterline/session", &[], Some(body)).await
}

pub(super) async fn signed_in(app: &Router, token: &str) -> Reply {
    let reply = sign_in(app, json!({"token": token})).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{token}: {}", reply.body);
    reply
}

async fn session_rows(database: &TestDatabase) -> i64 {
    task_retry::rows(database, "SELECT COUNT(*) FROM dw_waterline_sessions").await
}

#[tokio::test]
async fn waterline_routes_do_not_exist_while_it_is_disabled() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()).with_waterline(None));
    let reply = send(&app, "POST", "/waterline/session", &[("authorization", "Bearer operator-token")],
        Some(json!({"token": "operator-token"}))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert!(reply.headers.get("set-cookie").is_none());
    for path in ["/waterline", "/waterline/", "/waterline/api/workflows", "/waterline/session"] {
        let reply = send(&app, "GET", path, &[("authorization", "Bearer operator-token")], None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}: {}", reply.body);
        // It says why, and which setting turns it on (Server #2105).
        assert_eq!(reply.body["reason"], "waterline_disabled", "{path}: {}", reply.body);
        assert!(reply.body["message"].as_str().unwrap().contains("DW_WATERLINE_ENABLED=true"), "{path}: {}", reply.body);
    }
    assert_eq!(session_rows(&database).await, 0);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_session_signs_in_reads_writes_with_csrf_and_signs_out() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));

    let operator = signed_in(&app, "operator-token").await;
    let cookie = operator.cookie();
    let id = operator.session();
    // A Secure cookie carries the __Secure- prefix, so a sibling origin
    // cannot plant one over plain HTTP.
    assert!(id.starts_with("__Secure-dw_waterline_session=") && id.len() == "__Secure-dw_waterline_session=".len() + 43, "{cookie}");
    // A request with two session cookies is refused, not guessed between.
    let doubled = format!("{id}; {id}");
    for (method, path) in [("GET", "/waterline/session"), ("GET", "/waterline/api/workflows"), ("DELETE", "/waterline/session")] {
        let reply = send(&app, method, path, &[("cookie", &doubled)], None).await;
        assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::BAD_REQUEST, &json!("multiple_session_cookies")), "{method} {path}");
    }
    let reply = send(&app, "POST", "/waterline/session", &[("cookie", &doubled)], Some(json!({"token": "operator-token"}))).await;
    assert_eq!(reply.body["reason"], "multiple_session_cookies");
    // The unprefixed name is not this Server's cookie while Secure is on.
    let plain = id.replacen("__Secure-", "", 1);
    assert_eq!(send(&app, "GET", "/waterline/session", &[("cookie", &plain)], None).await.status, StatusCode::UNAUTHORIZED);
    let attributes: Vec<&str> = cookie.split("; ").skip(1).collect();
    assert_eq!(attributes, ["Path=/waterline", "Max-Age=28800", "HttpOnly", "SameSite=Strict", "Secure"], "{cookie}");
    assert_eq!(operator.headers["cache-control"], "no-store");
    assert_eq!(operator.body["principal"]["roles"], json!(["operator"]), "{}", operator.body);
    assert_eq!(operator.body["session"]["access"], "write");
    assert_eq!(operator.body["session"]["idle_timeout_seconds"], 1800);
    assert_eq!(operator.body["namespace"], json!({"current": "default", "fixed": false}));
    assert_eq!(operator.body["ui"], json!({"base_path": "/waterline", "api_base_path": "/waterline/api", "csrf_header": "X-DW-CSRF-Token",
        "environment": null}));
    assert!(operator.body["server"]["version"].is_string() && operator.body["server"]["build"].is_string(), "{}", operator.body);
    // The token is never echoed back.
    assert!(!operator.body.to_string().contains("operator-token"));
    let csrf = operator.csrf();

    // The database holds a hash of the id, never the id or the token.
    assert_eq!(session_rows(&database).await, 1);
    let raw = id.split_once('=').unwrap().1.to_owned();
    let leaked = format!("SELECT COUNT(*) FROM dw_waterline_sessions WHERE id_hash='{raw}' OR token_fingerprint='operator-token' \
        OR principal LIKE '%operator-token%' OR LENGTH(id_hash)<>64");
    assert_eq!(task_retry::rows(&database, Box::leak(leaked.into_boxed_str())).await, 0);

    let me = send(&app, "GET", "/waterline/session", &[("cookie", &id)], None).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!((me.body["principal"]["roles"].clone(), me.csrf()), (json!(["operator"]), csrf.clone()));

    // Reads through the mount need only the cookie.
    let reply = send(&app, "GET", "/waterline/api/workflows", &[("cookie", &id)], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // A write needs the session's CSRF token, from the session's own origin.
    let start = json!({"workflow_id": "waterline-run", "workflow_type": "echo", "task_queue": "test",
        "input": envelope(Payload::Array(vec![]))});
    let reply = send(&app, "POST", "/waterline/api/workflows", &[("cookie", &id)], Some(start.clone())).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("csrf_token_mismatch")), "{}", reply.body);
    let reply = send(&app, "POST", "/waterline/api/workflows", &[("cookie", &id), ("x-dw-csrf-token", "wrong")], Some(start.clone())).await;
    assert_eq!(reply.body["reason"], "csrf_token_mismatch", "{}", reply.body);
    let reply = send(&app, "POST", "/waterline/api/workflows",
        &[("cookie", &id), ("x-dw-csrf-token", &csrf), ("sec-fetch-site", "cross-site")], Some(start.clone())).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("cross_site_request")), "{}", reply.body);
    let reply = send(&app, "POST", "/waterline/api/workflows",
        &[("cookie", &id), ("x-dw-csrf-token", &csrf), ("sec-fetch-site", "same-origin")], Some(start)).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let reply = send(&app, "GET", "/waterline/api/workflows/waterline-run?probe=1", &[("cookie", &id)], None).await;
    assert_eq!((reply.status, &reply.body["workflow_id"]), (StatusCode::OK, &json!("waterline-run")), "{}", reply.body);

    // One credential per request: a bearer header on the mount is refused,
    // even a valid one, and /api/* never reads the cookie.
    let reply = send(&app, "GET", "/waterline/api/workflows", &[("cookie", &id), ("authorization", "Bearer admin-token")], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::BAD_REQUEST, &json!("authorization_header_not_accepted")));
    let reply = send(&app, "GET", "/api/workflows", &[("cookie", &id)], None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    // The mount does not serve the worker protocol.
    let reply = send(&app, "POST", "/waterline/api/worker/workflow-tasks/poll", &[("cookie", &id), ("x-dw-csrf-token", &csrf)],
        Some(json!({}))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    // Without a session the mount asks to sign in and clears the cookie.
    let reply = send(&app, "GET", "/waterline/api/workflows", &[], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::UNAUTHORIZED, &json!("session_required")));
    assert!(reply.cookie().contains("Max-Age=0"), "{}", reply.cookie());

    // The UI itself is not in this build.
    let reply = send(&app, "GET", "/waterline/", &[], None).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(send(&app, "GET", "/waterline/workflows/x", &[], None).await.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(send(&app, "POST", "/waterline/other", &[], Some(json!({}))).await.status, StatusCode::NOT_FOUND);
    let reply = send(&app, "PUT", "/waterline/session", &[], Some(json!({}))).await;
    assert_eq!((reply.status, &reply.headers["allow"]), (StatusCode::METHOD_NOT_ALLOWED, &"GET, HEAD, POST, DELETE".parse().unwrap()));

    // Signing in again from the same browser rotates the id and ends the
    // old one; the CSRF token changes with it.
    let again = send(&app, "POST", "/waterline/session", &[("cookie", &id)], Some(json!({"token": "operator-token"}))).await;
    assert_eq!(again.status, StatusCode::CREATED, "{}", again.body);
    let rotated = again.session();
    assert_ne!(rotated, id);
    assert_ne!(again.csrf(), csrf);
    assert_eq!(send(&app, "GET", "/waterline/session", &[("cookie", &id)], None).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(session_rows(&database).await, 1);

    // Sign-out needs the CSRF token of a live session, then always succeeds.
    let reply = send(&app, "DELETE", "/waterline/session", &[("cookie", &rotated)], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("csrf_token_mismatch")));
    let reply = send(&app, "DELETE", "/waterline/session", &[("cookie", &rotated), ("x-dw-csrf-token", &again.csrf())], None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert!(reply.cookie().contains("Max-Age=0"));
    assert_eq!(session_rows(&database).await, 0);
    let reply = send(&app, "GET", "/waterline/session", &[("cookie", &rotated)], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::UNAUTHORIZED, &json!("session_required")));
    assert_eq!(send(&app, "DELETE", "/waterline/session", &[("cookie", &rotated)], None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(send(&app, "DELETE", "/waterline/session", &[], None).await.status, StatusCode::NO_CONTENT);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_mount_honors_each_role_and_the_session_document_says_what_it_may_do() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    let capabilities = |reply: &Reply| {
        let all = &reply.body["capabilities"];
        // The names the UI reads (server#1693), and nothing else.
        let names = ["read_workflows", "query", "write_workflows", "read_system_health", "read_dashboard", "read_workers",
            "manage_schedules", "pause_activity_dispatch", "read_service_catalog", "read_version_usage", "admin"];
        assert_eq!(all.as_object().unwrap().len(), names.len(), "{all}");
        names.map(|name| all[name].as_bool().unwrap())
    };
    let read_only = [true, true, false, true, true, true, false, false, true, true, false];
    let viewer = signed_in(&app, VIEWER).await;
    assert_eq!(capabilities(&viewer), read_only, "{}", viewer.body);
    let operator = signed_in(&app, "operator-token").await;
    assert_eq!(capabilities(&operator), [true, true, true, true, true, true, true, true, true, true, false], "{}", operator.body);
    let admin = signed_in(&app, "admin-token").await;
    assert_eq!(capabilities(&admin), [true; 11], "{}", admin.body);
    // A read-only sign-in acts as a viewer whatever its token may do.
    let read = sign_in(&app, json!({"token": "admin-token", "access": "read"})).await;
    assert_eq!((read.status, &read.body["principal"]["roles"]), (StatusCode::CREATED, &json!(["viewer"])), "{}", read.body);
    assert_eq!(capabilities(&read), read_only);
    assert_eq!(read.body["session"]["access"], "read");

    for (session, write) in [(&viewer, false), (&read, false), (&operator, true), (&admin, true)] {
        let id = session.session();
        let csrf = session.csrf();
        for path in ["/waterline/api/workflows", "/waterline/api/system/health", "/waterline/api/task-queues", "/waterline/api/workers"] {
            let reply = send(&app, "GET", path, &[("cookie", &id)], None).await;
            assert!(reply.status.is_success(), "{path}: {} {}", reply.status, reply.body);
        }
        let reply = send(&app, "POST", "/waterline/api/workflows/missing/query/status", &[("cookie", &id), ("x-dw-csrf-token", &csrf)],
            Some(json!({}))).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
        let reply = send(&app, "POST", "/waterline/api/workflows/missing/cancel", &[("cookie", &id), ("x-dw-csrf-token", &csrf)],
            Some(json!({}))).await;
        if write {
            assert_ne!(reply.body["reason"], "forbidden", "{}", reply.body);
        } else {
            assert_eq!((reply.status, &reply.body["role"]), (StatusCode::FORBIDDEN, &json!("viewer")), "{}", reply.body);
        }
    }
    // Admin-only routes stay admin-only through the mount.
    let reply = send(&app, "POST", "/waterline/api/system/repair/pass", &[("cookie", &operator.session()), ("x-dw-csrf-token", &operator.csrf())],
        Some(json!({}))).await;
    assert_eq!((reply.status, &reply.body["allowed_roles"]), (StatusCode::FORBIDDEN, &json!(["admin"])), "{}", reply.body);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn failed_sign_ins_are_uniform_and_bounded() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    let wrong = sign_in(&app, json!({"token": "not-a-token"})).await;
    assert_eq!((wrong.status, &wrong.body["reason"]), (StatusCode::UNAUTHORIZED, &json!("unauthorized")), "{}", wrong.body);
    assert!(wrong.headers.get("set-cookie").is_none());
    // Worker and metrics tokens are real, but their roles cannot sign in.
    // That counts as a failed attempt too.
    for token in ["worker-token", "metrics-token"] {
        let reply = sign_in(&app, json!({"token": token})).await;
        assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("role_not_permitted_for_ui")), "{token}");
        assert!(reply.headers.get("set-cookie").is_none());
    }
    // Malformed requests are refused before they count.
    let reply = send(&app, "POST", "/waterline/session", &[("content-type", "text/plain")], None).await;
    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", reply.body);
    assert_eq!(sign_in(&app, json!({})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(sign_in(&app, json!({"token": VIEWER, "access": "all"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let reply = send(&app, "POST", "/waterline/session", &[("sec-fetch-site", "cross-site")], Some(json!({"token": VIEWER}))).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("cross_site_request")));
    // A success between failures does not reset their count.
    for _ in 3..9 {
        assert_eq!(sign_in(&app, json!({"token": "not-a-token"})).await.status, StatusCode::UNAUTHORIZED);
    }
    signed_in(&app, VIEWER).await;
    assert_eq!(sign_in(&app, json!({"token": "not-a-token"})).await.status, StatusCode::UNAUTHORIZED);
    // Ten failures in the window: further failed attempts wait and get 429.
    let started = std::time::Instant::now();
    let reply = sign_in(&app, json!({"token": "not-a-token"})).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::TOO_MANY_REQUESTS, &json!("too_many_sign_in_attempts")), "{}", reply.body);
    assert!(started.elapsed() >= std::time::Duration::from_millis(900));
    let retry: u64 = reply.headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=300).contains(&retry), "{retry}");
    assert_eq!(sign_in(&app, json!({"token": "worker-token"})).await.status, StatusCode::TOO_MANY_REQUESTS);
    // Clients behind one proxy address share the limit, so a valid token
    // still signs in while it lasts.
    signed_in(&app, "operator-token").await;
    assert_eq!(session_rows(&database).await, 2);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn successful_sign_ins_are_bounded_per_client() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    // Twenty in the window; the next waits, so a loop cannot keep pushing a
    // shared token's other sessions out of its cap.
    for _ in 0..20 {
        signed_in(&app, VIEWER).await;
    }
    let reply = sign_in(&app, json!({"token": VIEWER})).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::TOO_MANY_REQUESTS, &json!("too_many_sign_ins")), "{}", reply.body);
    assert!(reply.headers.get("retry-after").is_some() && reply.headers.get("set-cookie").is_none());
    assert_eq!(session_rows(&database).await, 20);
    // Each token keeps at most 50 sessions; past that the oldest end first.
    // (Other nodes, or other clients, keep signing in.)
    let first = {
        let other = router(configured(runtime.clone()));
        database.execute(sqlx::AssertSqlSafe("UPDATE dw_waterline_sessions SET created_at=created_at-60000".to_owned())).await;
        let mut first = None;
        for round in 0..2 {
            let node = if round == 0 { other.clone() } else { router(configured(runtime.clone())) };
            for _ in 0..20 {
                let session = signed_in(&node, VIEWER).await;
                first.get_or_insert(session.session());
            }
        }
        first.unwrap()
    };
    assert_eq!(session_rows(&database).await, 50);
    // The forty newest sessions all live; ten of the twenty oldest ended.
    let old = task_retry::rows(&database, "SELECT COUNT(*) FROM dw_waterline_sessions WHERE created_at < (SELECT MAX(created_at) FROM dw_waterline_sessions) - 30000").await;
    assert_eq!(old, 10);
    assert_eq!(send(&router(configured(runtime.clone())), "GET", "/waterline/session", &[("cookie", &first)], None).await.status, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn sessions_end_at_expiry_idle_timeout_and_the_sweep() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    let lifetime = signed_in(&app, "operator-token").await;
    let idle = signed_in(&app, "admin-token").await;
    let live = signed_in(&app, VIEWER).await;
    let expires = |reply: &Reply, field: &str| {
        chrono::DateTime::parse_from_rfc3339(reply.body["session"][field].as_str().unwrap()).unwrap().timestamp()
    };
    let created = expires(&live, "created_at");
    assert_eq!((expires(&live, "expires_at") - created, expires(&live, "idle_expires_at") - created), (28_800, 1_800));
    assert_eq!(session_rows(&database).await, 3);
    database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE dw_waterline_sessions SET expires_at=1 WHERE principal LIKE '%\"operator\"%'"))).await;
    database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE dw_waterline_sessions SET idle_expires_at=1 WHERE principal LIKE '%\"admin\"%'"))).await;
    for ended in [&lifetime, &idle] {
        let reply = send(&app, "GET", "/waterline/api/workflows", &[("cookie", &ended.session())], None).await;
        assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::UNAUTHORIZED, &json!("session_required")), "{}", reply.body);
    }
    assert_eq!(runtime.sweep_waterline_sessions().await.unwrap(), 2);
    assert_eq!(session_rows(&database).await, 1);
    let reply = send(&app, "GET", "/waterline/session", &[("cookie", &live.session())], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_changed_or_revoked_credential_ends_its_sessions() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_auth_options(false, true);
    let app = router(configured(runtime.clone()));
    let operator = signed_in(&app, "operator-token").await;
    let viewer = signed_in(&app, VIEWER).await;
    // Another node, or this one restarted, with a new operator token: the
    // operator's session ends, the viewer's does not.
    let rotated = router(configured(runtime.clone())
        .with_role_tokens(Some("worker-token".into()), Some("operator-token-2".into()), Some("admin-token".into())));
    let reply = send(&rotated, "GET", "/waterline/session", &[("cookie", &operator.session())], None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    let reply = send(&rotated, "GET", "/waterline/session", &[("cookie", &viewer.session())], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // A new DW_AUTH_TOKEN ends every session.
    let rekeyed_runtime = database.open_with_token("another-auth-token").await.unwrap();
    let rekeyed = router(configured(rekeyed_runtime.clone()));
    let reply = send(&rekeyed, "GET", "/waterline/session", &[("cookie", &viewer.session())], None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    rekeyed_runtime.close().await;

    // A runtime credential's session lasts as long as the credential.
    let legacy = router(runtime.clone().with_waterline(Some(settings("/waterline"))));
    let reply = send(&legacy, "PUT", "/api/runtime-credentials/waterline-operator", &[("authorization", "Bearer test-token")],
        Some(json!({"token": OPERATOR_CREDENTIAL, "subject": "ui:operator", "roles": ["operator"], "tenant": "default"}))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let session = signed_in(&legacy, OPERATOR_CREDENTIAL).await;
    assert_eq!(session.body["principal"]["subject"], "ui:operator");
    assert_eq!(session.body["namespace"], json!({"current": "default", "fixed": true}));
    // A tenant-bound credential signs in to its own namespace only, and
    // acts in no other through the mount.
    let reply = sign_in(&legacy, json!({"token": OPERATOR_CREDENTIAL, "namespace": "other"})).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("namespace_not_permitted")), "{}", reply.body);
    let reply = send(&legacy, "GET", "/waterline/api/workflows", &[("cookie", &session.session()), ("x-namespace", "other")], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "{}", reply.body);
    let reply = send(&legacy, "GET", "/waterline/api/workflows", &[("cookie", &session.session())], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let reply = send(&legacy, "DELETE", "/api/runtime-credentials/waterline-operator", &[("authorization", "Bearer test-token")], None).await;
    assert!(reply.status.is_success(), "{}", reply.body);
    let reply = send(&legacy, "GET", "/waterline/api/workflows", &[("cookie", &session.session())], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::UNAUTHORIZED, &json!("session_required")), "{}", reply.body);
    // The legacy token signs in with full access when no role token is set.
    let full = signed_in(&legacy, "test-token").await;
    assert_eq!(full.body["capabilities"]["admin"], true, "{}", full.body);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_base_path_and_cookie_settings_shape_the_cookie() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let mut custom = settings("/ops/ui");
    custom.cookie_secure = Some(false);
    custom.session_ttl_seconds = 600;
    custom.session_idle_seconds = 120;
    custom.environment = Some(WaterlineEnvironment { name: "staging".into(), color: "orange".into() });
    let app = router(configured(runtime.clone()).with_waterline(Some(custom)));
    let reply = send(&app, "POST", "/ops/ui/session", &[], Some(json!({"token": VIEWER}))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let attributes: Vec<String> = reply.cookie().split("; ").skip(1).map(str::to_owned).collect();
    assert_eq!(attributes, ["Path=/ops/ui", "Max-Age=600", "HttpOnly", "SameSite=Strict"]);
    // Without Secure the cookie cannot take the __Secure- prefix.
    assert!(reply.cookie().starts_with("dw_waterline_session="), "{}", reply.cookie());
    assert_eq!(reply.body["session"]["idle_timeout_seconds"], 120);
    assert_eq!(reply.body["ui"]["environment"], json!({"name": "staging", "color": "orange"}));
    let reply = send(&app, "GET", "/ops/ui/api/workflows", &[("cookie", &reply.session())], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // The default path is not mounted, and neither is a lookalike prefix:
    // both are ordinary API routes, which need a bearer token.
    for path in ["/waterline/session", "/ops/uisession"] {
        let reply = send(&app, "POST", path, &[], Some(json!({"token": VIEWER}))).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}: {}", reply.body);
        assert!(reply.headers.get("set-cookie").is_none());
    }
    runtime.close().await;
    database.remove().await;
}

/// Server #2123: Safari doesn't keep a `Secure` cookie on `http://localhost`.
#[tokio::test]
async fn a_page_on_localhost_gets_a_cookie_without_secure_and_no_other_page_may_use_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    let names = |reply: &Reply| -> Vec<(String, bool, bool)> {
        reply.headers.get_all("set-cookie").iter().map(|cookie| {
            let cookie = cookie.to_str().unwrap();
            (cookie.split('=').next().unwrap().to_owned(), cookie.ends_with("; Secure"), cookie.contains("; Max-Age=0;"))
        }).collect()
    };
    let plain = |cleared| ("dw_waterline_session".to_owned(), false, cleared);
    let secure = |cleared| ("__Secure-dw_waterline_session".to_owned(), true, cleared);
    let body = json!({"token": "operator-token"});

    // On this machine: directly, and through a proxy that changes `Host`.
    let mut session = String::new();
    for page in [
        &[("host", "localhost:8080"), ("origin", "http://localhost:8080"), ("x-dw-page-origin", "http://localhost:8080")][..],
        &[("host", "server:8080"), ("origin", "null"), ("x-dw-page-origin", "http://127.0.0.1")],
        &[("host", "[::1]:8080")],
    ] {
        let reply = send(&app, "POST", "/waterline/session", page, Some(body.clone())).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{page:?}: {}", reply.body);
        assert_eq!(names(&reply), [plain(false), secure(true)], "{page:?}");
        session = reply.session();
        let mut headers = page.to_vec();
        headers.push(("cookie", &session));
        assert_eq!(send(&app, "GET", "/waterline/api/workflows", &headers, None).await.status, StatusCode::OK, "{page:?}");
    }

    // Behind HTTPS the cookie is `Secure`, whatever the proxy does to
    // `Host`, and a session planted under the other name is ignored.
    for page in [
        &[("host", "waterline.example.com"), ("x-dw-page-origin", "https://waterline.example.com")][..],
        &[("host", "localhost:8080"), ("x-dw-page-origin", "https://waterline.example.com")],
        &[("host", "localhost:8080"), ("origin", "https://waterline.example.com")],
        &[("host", "waterline.example.com")],
    ] {
        let mut planted = page.to_vec();
        planted.push(("cookie", &session));
        for path in ["/waterline/session", "/waterline/api/workflows"] {
            let reply = send(&app, "GET", path, &planted, None).await;
            assert_eq!((reply.status, names(&reply)), (StatusCode::UNAUTHORIZED, vec![secure(true)]), "{page:?}: {}", reply.body);
        }
        let reply = send(&app, "POST", "/waterline/session", page, Some(body.clone())).await;
        assert_eq!((reply.status, names(&reply)), (StatusCode::CREATED, vec![secure(false)]), "{page:?}: {}", reply.body);
        // The link to a history export names no page, only the `Host`.
        let own = reply.session();
        let reply = send(&app, "GET", "/waterline/session", &[page[0], ("cookie", &own)], None).await;
        assert_eq!(reply.status, StatusCode::OK, "{page:?}: {}", reply.body);
    }

    // Plain HTTP from another machine: the browser wouldn't keep the cookie,
    // so the sign-in says so.
    let remote = [("host", "10.0.0.5:8080"), ("origin", "http://10.0.0.5:8080")];
    let reply = send(&app, "POST", "/waterline/session", &remote, Some(body.clone())).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::BAD_REQUEST, &json!("https_required")), "{}", reply.body);
    assert_eq!(names(&reply), []);

    // Signing out on this machine clears both names.
    let local = [("host", "localhost:8080"), ("cookie", session.as_str())];
    let csrf = send(&app, "GET", "/waterline/session", &local, None).await.csrf();
    let reply = send(&app, "DELETE", "/waterline/session", &[local[0], local[1], ("x-dw-csrf-token", &csrf)], None).await;
    assert_eq!((reply.status, names(&reply)), (StatusCode::NO_CONTENT, vec![plain(true), secure(true)]));
    assert_eq!(send(&app, "GET", "/waterline/session", &local, None).await.status, StatusCode::UNAUTHORIZED);

    // The setting decides for every page.
    for (setting, page, status, cookie) in [
        (true, [("host", "localhost:8080"), ("origin", "http://localhost:8080")], StatusCode::CREATED, vec![secure(false)]),
        (false, remote, StatusCode::CREATED, vec![plain(false)]),
        (true, remote, StatusCode::BAD_REQUEST, vec![]),
    ] {
        let mut custom = settings("/waterline");
        custom.cookie_secure = Some(setting);
        let app = router(configured(runtime.clone()).with_waterline(Some(custom)));
        let reply = send(&app, "POST", "/waterline/session", &page, Some(body.clone())).await;
        assert_eq!((reply.status, names(&reply)), (status, cookie), "{setting}: {}", reply.body);
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_session_acts_in_the_namespace_it_signed_in_to() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    namespaces::create(&router(runtime.clone()), "team").await;
    let app = router(configured(runtime.clone()));
    let reply = sign_in(&app, json!({"token": "operator-token", "namespace": "missing"})).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::NOT_FOUND, &json!("namespace_not_found")), "{}", reply.body);
    assert_eq!(sign_in(&app, json!({"token": "operator-token", "namespace": 7})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let team = sign_in(&app, json!({"token": "operator-token", "namespace": "Team"})).await;
    assert_eq!((team.status, &team.body["namespace"]), (StatusCode::CREATED, &json!({"current": "team", "fixed": false})), "{}", team.body);
    let me = send(&app, "GET", "/waterline/session", &[("cookie", &team.session())], None).await;
    assert_eq!(me.body["namespace"]["current"], "team");
    // Without `X-Namespace` a request acts in the session's namespace; an
    // unbound credential may still name another.
    let path = "/waterline/api/system/operator-metrics";
    let reply = send(&app, "GET", path, &[("cookie", &team.session())], None).await;
    assert_eq!((reply.status, &reply.body["namespace"]), (StatusCode::OK, &json!("team")), "{}", reply.body);
    let reply = send(&app, "GET", path, &[("cookie", &team.session()), ("x-namespace", "default")], None).await;
    assert_eq!((reply.status, &reply.body["namespace"]), (StatusCode::OK, &json!("default")), "{}", reply.body);
    let reply = send(&app, "GET", &format!("{path}?namespace=default"), &[("cookie", &team.session())], None).await;
    assert_eq!((reply.status, &reply.body["namespace"]), (StatusCode::OK, &json!("default")), "{}", reply.body);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn the_history_export_link_works_without_the_control_plane_header() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()));
    let session = signed_in(&app, VIEWER).await.session();
    // A browser follows the UI's download link without custom headers.
    let bare = |uri: &str| {
        Request::builder().method("GET").uri(uri).header("cookie", session.as_str()).body(Body::empty()).unwrap()
    };
    let export = app.clone().oneshot(bare("/waterline/api/workflows/missing/runs/01ABC/history/export?download=1")).await.unwrap();
    let status = export.status();
    let body: Value = serde_json::from_slice(&to_bytes(export.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Every other request on the mount still sends the header.
    let list = app.clone().oneshot(bare("/waterline/api/workflows")).await.unwrap();
    let status = list.status();
    let body: Value = serde_json::from_slice(&to_bytes(list.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!((status, &body["reason"]), (StatusCode::BAD_REQUEST, &json!("missing_control_plane_version")), "{body}");
}
