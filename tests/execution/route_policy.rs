//! Every route the router registers has a reviewed row in
//! `route-authorization.v1.json`, and `route_roles` admits exactly the roles
//! that row declares. A new route without a row fails here. The Waterline
//! routes under `DW_WATERLINE_PATH` (server#1691) have their own rows, which
//! are checked against a live router.
use durable_workflow_server::runtime::route_roles;
use axum::http::Method;
use serde_json::Value;
use std::collections::BTreeSet;

const INVENTORY: &str = include_str!("../../src/runtime/route-authorization.v1.json");
const ROUTER_SOURCE: &str = include_str!("../../src/runtime/http.rs");
const PUBLIC: &[&str] = &["/api/health", "/api/ready"];
const LEASE_PROOFS: &[&str] = &["none", "registration_token"];

/// (METHOD, path) for each `.route(...)` in `router()`, read from source
/// because axum cannot list a router's routes.
fn registered_routes() -> BTreeSet<(String, String)> {
    let start = ROUTER_SOURCE.find("pub fn router(").expect("router function");
    let end = start + ROUTER_SOURCE[start..].find("\n}\n").expect("router end");
    let body = ROUTER_SOURCE[start..end]
        .lines()
        .map(|line| line.find("//").map_or(line, |comment| &line[..comment]))
        .collect::<Vec<_>>()
        .join(" ");
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    // The inventory reads `.route(...)` calls only; a nested, merged or
    // service-mounted router would register routes this test cannot see.
    for unseen in [".nest(", ".nest_service(", ".merge(", ".route_service("] {
        assert!(!flat.contains(unseen), "router() uses {unseen}; extend registered_routes() before adding it");
    }
    let path = regex_lite::Regex::new(r#"^ ?"([^"]+)""#).unwrap();
    let method = regex_lite::Regex::new(r"(?:^|[.( ]|::)(get|post|put|patch|delete)\(").unwrap();
    let mut routes = BTreeSet::new();
    for segment in flat.split(".route(").skip(1) {
        let route = path.captures(segment).expect("route path literal")[1].to_owned();
        let chain = [" .layer(", ".layer(", ".fallback(", ".method_not_allowed_fallback(", ".with_state("]
            .iter()
            .filter_map(|stop| segment.find(stop))
            .min()
            .map_or(segment, |stop| &segment[..stop]);
        let mut found = false;
        for captures in method.captures_iter(chain) {
            found = true;
            routes.insert((captures[1].to_uppercase(), route.clone()));
        }
        assert!(found, "no method handler found for route {route}");
    }
    routes
}

fn inventory() -> Vec<Value> {
    let document: Value = serde_json::from_str(INVENTORY).expect("route inventory JSON");
    assert_eq!(document["schema"], "durable-workflow.server.route-authorization");
    document["routes"].as_array().expect("routes").clone()
}

fn concrete(path: &str) -> String {
    path.split('/')
        .map(|segment| if segment.starts_with('{') { "probe" } else { segment })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn every_registered_route_has_exactly_one_reviewed_row() {
    let registered = registered_routes();
    assert!(registered.len() > 150, "router parse found only {} routes", registered.len());
    let mut declared = BTreeSet::new();
    for row in inventory() {
        let key = (row["method"].as_str().unwrap().to_owned(), row["path"].as_str().unwrap().to_owned());
        assert!(declared.insert(key.clone()), "duplicate row {key:?}");
    }
    let unreviewed: Vec<_> = registered.difference(&declared).collect();
    let stale: Vec<_> = declared.difference(&registered).collect();
    assert!(unreviewed.is_empty(), "routes without a reviewed authorization row: {unreviewed:?}");
    assert!(stale.is_empty(), "rows for routes the router no longer registers: {stale:?}");
}

#[test]
fn each_row_matches_the_roles_the_guard_admits() {
    for row in inventory() {
        let path = row["path"].as_str().unwrap();
        let method = Method::from_bytes(row["method"].as_str().unwrap().as_bytes()).unwrap();
        let declared: Vec<&str> = row["roles"].as_array().unwrap().iter().map(|role| role.as_str().unwrap()).collect();
        if declared.is_empty() {
            assert!(PUBLIC.contains(&path), "{path} is declared public but is not a health or readiness route");
            continue;
        }
        assert_eq!(route_roles(&method, &concrete(path), false), declared.as_slice(), "{method} {path}");
    }
}

#[test]
fn lease_proofs_are_declared_only_on_worker_routes() {
    let mut proven = 0;
    for row in inventory() {
        let proof = row["lease_proof"].as_str().unwrap();
        assert!(LEASE_PROOFS.contains(&proof), "unknown lease proof {proof}");
        if proof != "none" {
            proven += 1;
            assert_eq!(row["roles"], serde_json::json!(["worker"]), "{}", row["path"]);
        }
    }
    assert_eq!(proven, 34, "reviewed lease-proof route count changed");
}

/// Every `/api/worker/*` route without `registration_token` proof must be in
/// this reviewed non-lease set (registration, polling/offers, read-only status,
/// unfenced legacy deregistration, or unimplemented refusal stubs). A newly
/// added worker lease route with `lease_proof: "none"` fails here.
#[test]
fn every_worker_route_without_lease_proof_is_explicitly_reviewed() {
    let allowed_unproven: BTreeSet<(&str, &str)> = BTreeSet::from([
        ("POST", "/api/worker/register"),
        ("DELETE", "/api/worker/registrations/{worker_id}"),
        ("POST", "/api/worker/workflow-tasks/poll"),
        ("POST", "/api/worker/workflow-tasks/offers"),
        ("POST", "/api/worker/activity-tasks/poll"),
        ("POST", "/api/worker/activity-tasks/offers"),
        ("POST", "/api/worker/activity-tasks/{task_id}/status"),
        ("POST", "/api/worker/query-tasks/poll"),
        ("POST", "/api/worker/query-tasks/offers"),
        ("GET", "/api/worker/query-tasks/{task_id}/status"),
        ("POST", "/api/worker/update-validation-tasks/poll"),
        ("POST", "/api/worker/update-validation-tasks/offers"),
        // Always refuses before reading any task row.
        ("POST", "/api/worker/workflow-tasks/{task_id}/local-activities/checkpoint-group"),
    ]);
    let rows = inventory();
    let observed_unproven: BTreeSet<(&str, &str)> = rows
        .iter()
        .filter(|row| {
            row["path"].as_str().unwrap().starts_with("/api/worker/")
                && row["lease_proof"].as_str().unwrap() == "none"
        })
        .map(|row| (row["method"].as_str().unwrap(), row["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        observed_unproven, allowed_unproven,
        "unproven /api/worker/* routes drifted; new lease routes must verify registration_token"
    );
}

/// A principal bound to a tenant keeps every `/api/system/*` read
/// admin-only: some of them (repair status, expired activity ids) span every
/// namespace. An unbound viewer reads them all (server#1691).
#[tokio::test]
async fn tenant_bound_principals_keep_system_reads_admin_only() {
    use axum::http::StatusCode;
    use serde_json::json;
    let database = super::TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = super::router(runtime.clone().with_auth_options(false, true).with_viewer_token(Some("viewer-token".into())));
    let call = |token: &'static str, method: &'static str, path: String, body: Value| {
        let app = app.clone();
        async move {
            let (status, _, body) = super::admission::admission_http(&app, method, &path, false, Some(token), Some("2"), Some("default"), body).await;
            (status, body)
        }
    };
    for (id, token, role) in [("tenant-viewer", "dwr_fixture_tenant_viewer_0123456789", "viewer"),
        ("tenant-operator", "dwr_fixture_tenant_operator_0123456789", "operator")] {
        let (status, body) = call("test-token", "PUT", format!("/api/runtime-credentials/{id}"),
            json!({"token": token, "subject": format!("tenant:{role}"), "roles": [role], "tenant": "default"})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let mut checked = 0;
    for row in inventory() {
        let path = row["path"].as_str().unwrap();
        if row["method"] != "GET" || !path.starts_with("/api/system/") {
            continue;
        }
        let path = concrete(path);
        for (token, role) in [("dwr_fixture_tenant_viewer_0123456789", "viewer"), ("dwr_fixture_tenant_operator_0123456789", "operator")] {
            let (status, body) = call(token, "GET", path.clone(), Value::Null).await;
            assert_eq!((status, &body["reason"], &body["role"], &body["allowed_roles"]),
                (StatusCode::FORBIDDEN, &json!("forbidden"), &json!(role), &json!(["admin"])), "tenant {role} GET {path}: {body}");
        }
        let (status, body) = call("viewer-token", "GET", path.clone(), Value::Null).await;
        assert_ne!((status, &body["reason"]), (StatusCode::FORBIDDEN, &json!("forbidden")), "viewer GET {path}: {body}");
        checked += 1;
    }
    assert!(checked >= 10, "only {checked} system reads inventoried");
    // The tenant's own reads outside /api/system are unchanged.
    let (status, body) = call("dwr_fixture_tenant_viewer_0123456789", "GET", "/api/workflows".into(), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    runtime.close().await;
    database.remove().await;
}

/// Each `waterline_routes` row answers as declared: how it authenticates,
/// whether it needs the session's CSRF token, and whose roles apply.
#[tokio::test]
async fn each_waterline_row_matches_how_the_front_answers() {
    use super::waterline_sessions::{VIEWER, configured, send, signed_in};
    use axum::http::StatusCode;
    let document: Value = serde_json::from_str(INVENTORY).unwrap();
    let rows = document["waterline_routes"].as_array().expect("waterline routes");
    let database = super::TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = super::router(configured(runtime.clone()));
    let session = signed_in(&app, VIEWER).await;
    let (mut cookie, mut csrf) = (session.session(), session.csrf());
    for row in rows {
        let declared = row["method"].as_str().unwrap();
        let path = row["path"].as_str().unwrap();
        let concrete = match (declared, path) {
            ("GET" | "HEAD" | "OPTIONS", "/api/{route}") => "/waterline/api/workflows".to_owned(),
            (_, "/api/{route}") => "/waterline/api/workflows/probe/cancel".to_owned(),
            (_, "/api/worker/{route}") => "/waterline/api/worker/workflow-tasks/poll".to_owned(),
            (_, "/{ui}") => "/waterline/workflows/probe".to_owned(),
            _ => format!("/waterline{path}"),
        };
        let methods = if declared == "*" { vec!["GET", "POST"] } else { vec![declared] };
        for method in methods {
            let body = (!matches!(method, "GET" | "HEAD" | "OPTIONS")).then(|| serde_json::json!({}));
            let anonymous = send(&app, method, &concrete, &[], body.clone()).await;
            let signed = send(&app, method, &concrete, &[("cookie", &cookie)], body.clone()).await;
            let with_csrf = send(&app, method, &concrete, &[("cookie", &cookie), ("x-dw-csrf-token", &csrf)], body.clone()).await;
            let context = format!("{method} {path}");
            match row["authentication"].as_str().unwrap() {
                "session" if path == "/session" && method == "DELETE" => {
                    // Signing out succeeds without a session, needs the CSRF
                    // token of a live one, and ends it.
                    assert_eq!(anonymous.status, StatusCode::NO_CONTENT, "{context}");
                    assert_eq!(signed.body["reason"], "csrf_token_mismatch", "{context}");
                    assert_eq!(with_csrf.status, StatusCode::NO_CONTENT, "{context}");
                    let ended = send(&app, "GET", &concrete, &[("cookie", &cookie)], None).await;
                    assert_eq!(ended.status, StatusCode::UNAUTHORIZED, "{context}");
                    let session = signed_in(&app, VIEWER).await;
                    (cookie, csrf) = (session.session(), session.csrf());
                }
                "session" => {
                    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{context}");
                    if method != "HEAD" {
                        assert_eq!(anonymous.body["reason"], "session_required", "{context}");
                    }
                    let csrf_refused = signed.body["reason"] == "csrf_token_mismatch";
                    assert_eq!(csrf_refused, row["csrf"].as_bool().unwrap(), "{context}: {}", signed.body);
                    assert_ne!(with_csrf.body["reason"], "csrf_token_mismatch", "{context}");
                    if let Some(source) = row["roles_from"].as_str() {
                        assert_eq!(source, "/api/{route}", "{context}");
                        // The viewer's own roles decide: reads pass, writes
                        // are refused exactly as on /api/*.
                        let api = concrete.strip_prefix("/waterline").unwrap();
                        let allowed = route_roles(&Method::from_bytes(method.as_bytes()).unwrap(), api, false);
                        if allowed.contains(&"viewer") {
                            assert_ne!(with_csrf.status, StatusCode::FORBIDDEN, "{context}: {}", with_csrf.body);
                        } else {
                            assert_eq!((with_csrf.status, &with_csrf.body["reason"]), (StatusCode::FORBIDDEN, &serde_json::json!("forbidden")),
                                "{context}: {}", with_csrf.body);
                        }
                    } else {
                        assert_eq!(row["roles"], serde_json::json!(["viewer", "operator", "admin"]), "{context}");
                        assert!(with_csrf.status.is_success(), "{context}: {}", with_csrf.body);
                    }
                }
                "token" => {
                    assert_eq!(row["roles"], serde_json::json!(["viewer", "operator", "admin"]), "{context}");
                    assert_eq!(anonymous.status, StatusCode::UNPROCESSABLE_ENTITY, "{context}: {}", anonymous.body);
                    let worker = send(&app, method, &concrete, &[], Some(serde_json::json!({"token": "worker-token"}))).await;
                    assert_eq!((worker.status, &worker.body["reason"]), (StatusCode::FORBIDDEN, &serde_json::json!("role_not_permitted_for_ui")),
                        "{context}");
                    let viewer = send(&app, method, &concrete, &[], Some(serde_json::json!({"token": VIEWER}))).await;
                    assert_eq!(viewer.status, StatusCode::CREATED, "{context}");
                }
                "not_served" => {
                    for reply in [&anonymous, &signed, &with_csrf] {
                        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{context}");
                    }
                }
                "none" => {
                    for reply in [&anonymous, &signed] {
                        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{context}");
                    }
                }
                other => panic!("unknown Waterline authentication {other}"),
            }
        }
    }
    assert_eq!(rows.len(), 14, "reviewed Waterline route count changed");
    runtime.close().await;
    database.remove().await;
}

/// Sends a single live HTTP request through `router()` without assuming the
/// response body is JSON (for example, `GET /metrics` returns Prometheus text).
async fn live_http(
    app: &axum::Router,
    method: &str,
    uri: &str,
    worker: bool,
    token: Option<&str>,
    namespace: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
) -> (axum::http::StatusCode, Value) {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;
    let mut request = Request::builder().method(method).uri(uri).header(
        if worker {
            "x-durable-workflow-protocol-version"
        } else {
            "x-durable-workflow-control-plane-version"
        },
        if worker { "1.20" } else { "2" },
    );
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(namespace) = namespace {
        request = request.header("x-namespace", namespace);
    }
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    for (name, value) in extra_headers {
        request = request.header(*name, *value);
    }
    // Probes send placeholder bodies to reach each route's authorization;
    // the answers are still checked against the published specs.
    request = request.header(super::published_schemas::UNCHECKED_REQUEST_HEADER, "route authorization probe");
    let payload = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let response = app
        .clone()
        .oneshot(request.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, parsed)
}

/// Table-driven live HTTP matrix over every served route in both the default
/// namespace and a named namespace, across every role, no token, a bad token,
/// and tenant-bound runtime credentials (including cross-namespace isolation).
#[tokio::test]
async fn every_served_route_enforces_roles_across_default_and_named_namespaces() {
    use axum::http::StatusCode;
    use serde_json::json;
    let database = super::TestDatabase::new().await;
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_workflow_turn_negotiation()
        .with_role_tokens(
            Some("worker-token".into()),
            Some("operator-token".into()),
            Some("admin-token".into()),
        )
        .with_viewer_token(Some("viewer-token".into()))
        .with_metrics_token(Some("metrics-token".into()))
        .with_auth_options(false, true);
    let app = super::router(runtime.clone());

    // Create a named namespace and tenant-bound credentials for each non-admin role.
    let (status, body) = live_http(
        &app,
        "POST",
        "/api/namespaces",
        false,
        Some("admin-token"),
        Some("default"),
        &[],
        Some(json!({"name": "tenant-a"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create tenant-a: {body}");

    let tenant_credentials = [
        ("worker", "dwr_matrix_tenant_a_worker_0123456789"),
        ("viewer", "dwr_matrix_tenant_a_viewer_0123456789"),
        ("operator", "dwr_matrix_tenant_a_operator_0123456789"),
        ("metrics", "dwr_matrix_tenant_a_metrics_0123456789"),
    ];
    for (role, token) in tenant_credentials {
        let (status, body) = live_http(
            &app,
            "PUT",
            &format!("/api/runtime-credentials/matrix-tenant-a-{role}"),
            false,
            Some("admin-token"),
            Some("default"),
            &[],
            Some(json!({
                "token": token,
                "subject": format!("tenant-a:{role}"),
                "roles": [role],
                "tenant": "tenant-a",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create tenant-a {role}: {body}");
    }

    let unbound_roles = [
        ("worker", "worker-token"),
        ("viewer", "viewer-token"),
        ("operator", "operator-token"),
        ("admin", "admin-token"),
        ("metrics", "metrics-token"),
    ];
    let rows = inventory();
    assert!(rows.len() > 150, "expected full route inventory, got {}", rows.len());

    for row in &rows {
        let method = row["method"].as_str().unwrap();
        let template = row["path"].as_str().unwrap();
        let path = if method == "POST" && template == "/api/deployments/{*name}" {
            "/api/deployments/probe/retire".to_owned()
        } else {
            concrete(template)
        };
        let worker = path == "/api/worker" || path.starts_with("/api/worker/");
        let payload = path == "/api/external-payloads/v1" || path.starts_with("/api/external-payloads/v1/");
        // PHP's `RequireRole` refuses the payload transport in its typed error.
        let forbidden = if payload { "external_payload_unauthorized" } else { "forbidden" };
        let declared: Vec<&str> = row["roles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|role| role.as_str().unwrap())
            .collect();
        let body = (!matches!(method, "GET" | "HEAD")).then(|| json!({}));

        // 1. Default and named namespace with no token, bad token, and every unbound role.
        for namespace in ["default", "tenant-a"] {
            if declared.is_empty() {
                for token in [None, Some("bad-token"), Some("viewer-token")] {
                    let (status, reply) =
                        live_http(&app, method, &path, worker, token, Some(namespace), &[], body.clone()).await;
                    assert!(
                        matches!(status, StatusCode::OK | StatusCode::SERVICE_UNAVAILABLE),
                        "public {method} {path} ({namespace}) token={token:?}: {status} {reply}"
                    );
                }
                continue;
            }

            let expected_unauth_reason = if payload {
                "external_payload_unauthorized"
            } else {
                "unauthorized"
            };
            for (label, token) in [("no-token", None), ("bad-token", Some("not-a-valid-token"))] {
                let (status, reply) =
                    live_http(&app, method, &path, worker, token, Some(namespace), &[], body.clone()).await;
                assert_eq!(
                    (status, reply["reason"].as_str()),
                    (StatusCode::UNAUTHORIZED, Some(expected_unauth_reason)),
                    "{label} {method} {path} ({namespace}): {reply}"
                );
            }

            for (role, token) in unbound_roles {
                let (status, reply) =
                    live_http(&app, method, &path, worker, Some(token), Some(namespace), &[], body.clone()).await;
                if declared.contains(&role) {
                    assert_ne!(status, StatusCode::UNAUTHORIZED, "admitted {role} {method} {path} ({namespace}): {reply}");
                    assert_ne!(
                        (status, reply["reason"].as_str()),
                        (StatusCode::FORBIDDEN, Some(forbidden)),
                        "admitted {role} {method} {path} ({namespace}): {reply}"
                    );
                    assert_ne!(
                        reply["reason"].as_str(),
                        Some("route_not_found"),
                        "route {method} {path} not registered for {role}: {reply}"
                    );
                    assert_ne!(
                        status,
                        StatusCode::METHOD_NOT_ALLOWED,
                        "method {method} {path} not allowed for {role}: {reply}"
                    );
                } else {
                    assert_eq!(
                        (status, reply["reason"].as_str(), reply["role"].as_str()),
                        (StatusCode::FORBIDDEN, Some(forbidden), (!payload).then_some(role)),
                        "refused {role} {method} {path} ({namespace}): {reply}"
                    );
                }
            }
        }

        if declared.is_empty() {
            continue;
        }

        // 2. Tenant-bound credentials in their own namespace (`tenant-a`) and cross-namespace (`default`).
        let namespace_family = path == "/api/namespaces" || path.starts_with("/api/namespaces/");
        let system_family = path.starts_with("/api/system/");
        for (role, token) in tenant_credentials {
            let (own_status, own_reply) =
                live_http(&app, method, &path, worker, Some(token), Some("tenant-a"), &[], body.clone()).await;
            let allowed_in_own = declared.contains(&role) && !system_family && !namespace_family;
            if allowed_in_own {
                assert_ne!(own_status, StatusCode::UNAUTHORIZED, "tenant-a {role} {method} {path}: {own_reply}");
                assert_ne!(
                    (own_status, own_reply["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some(forbidden)),
                    "tenant-a {role} {method} {path}: {own_reply}"
                );
            } else {
                assert_eq!(
                    (own_status, own_reply["reason"].as_str(), own_reply["role"].as_str()),
                    (StatusCode::FORBIDDEN, Some(forbidden), (!payload).then_some(role)),
                    "tenant-a {role} {method} {path} should be forbidden: {own_reply}"
                );
            }

            // Cross-tenant requests targeting `default` must always be forbidden.
            let (cross_status, cross_reply) =
                live_http(&app, method, &path, worker, Some(token), Some("default"), &[], body.clone()).await;
            assert_eq!(
                (cross_status, cross_reply["reason"].as_str(), cross_reply["role"].as_str()),
                (StatusCode::FORBIDDEN, Some(forbidden), (!payload).then_some(role)),
                "cross-tenant tenant-a {role} -> default {method} {path}: {cross_reply}"
            );
        }
    }

    // 3. Payload-completion header narrows POST /api/external-payloads/v1 to worker-only.
    let completion_header = [("x-durable-workflow-payload-completion", "1")];
    for namespace in ["default", "tenant-a"] {
        for (label, token) in [("no-token", None), ("bad-token", Some("bad-token"))] {
            let (status, reply) = live_http(
                &app,
                "POST",
                "/api/external-payloads/v1",
                false,
                token,
                Some(namespace),
                &completion_header,
                Some(json!({})),
            )
            .await;
            assert_eq!(
                (status, reply["reason"].as_str()),
                (StatusCode::UNAUTHORIZED, Some("external_payload_unauthorized")),
                "payload completion {label} ({namespace}): {reply}"
            );
        }
        for (role, token) in unbound_roles {
            let (status, reply) = live_http(
                &app,
                "POST",
                "/api/external-payloads/v1",
                false,
                Some(token),
                Some(namespace),
                &completion_header,
                Some(json!({})),
            )
            .await;
            if role == "worker" {
                assert_ne!(
                    (status, reply["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some("external_payload_unauthorized")),
                    "payload completion worker ({namespace}): {reply}"
                );
            } else {
                assert_eq!(
                    (status, reply["reason"].as_str(), reply["role"].as_str()),
                    (StatusCode::FORBIDDEN, Some("external_payload_unauthorized"), None),
                    "payload completion {role} ({namespace}): {reply}"
                );
            }
        }
    }

    // 4. Tenant-bound namespace-path operations on the tenant's own namespace.
    for (role, token) in tenant_credentials {
        let (status, reply) = live_http(
            &app,
            "GET",
            "/api/namespaces/tenant-a",
            false,
            Some(token),
            Some("tenant-a"),
            &[],
            None,
        )
        .await;
        if matches!(role, "viewer" | "operator") {
            assert_eq!(status, StatusCode::OK, "tenant-a {role} describe own namespace: {reply}");
        } else {
            assert_eq!(
                (status, reply["reason"].as_str()),
                (StatusCode::FORBIDDEN, Some("forbidden")),
                "tenant-a {role} describe own namespace: {reply}"
            );
        }
        for (method, path) in [
            ("PUT", "/api/namespaces/tenant-a"),
            ("DELETE", "/api/namespaces/tenant-a"),
            ("PUT", "/api/namespaces/tenant-a/external-storage"),
            ("POST", "/api/namespaces/tenant-a/retention-plan"),
            ("POST", "/api/namespaces/tenant-a/retention-plan/apply"),
        ] {
            let (status, reply) = live_http(
                &app,
                method,
                path,
                false,
                Some(token),
                Some("tenant-a"),
                &[],
                Some(json!({})),
            )
            .await;
            assert_eq!(
                (status, reply["reason"].as_str()),
                (StatusCode::FORBIDDEN, Some("forbidden")),
                "tenant-a {role} {method} {path}: {reply}"
            );
        }
    }

    runtime.close().await;
    database.remove().await;
}

/// Live HTTP role, session, CSRF and named-namespace enforcement matrix across
/// the Waterline front, including UI serving, invalid cookies, bearer-token
/// rejection, role enforcement and tenant isolation.
#[tokio::test]
async fn waterline_route_matrix_enforces_roles_sessions_and_namespaces() {
    use super::waterline_sessions::{VIEWER, configured, send, signed_in};
    use axum::http::StatusCode;
    use durable_workflow_server::runtime::WaterlineUi;
    use serde_json::json;
    use std::collections::HashMap;

    let ui = WaterlineUi::from_files(HashMap::from([(
        "index.html".to_owned(),
        b"<!doctype html><html><head><meta name=\"dw-waterline-base\" content=\"./\"></head><body>waterline</body></html>".to_vec(),
    )]))
    .unwrap();
    let database = super::TestDatabase::new().await;
    let runtime = configured(database.open().await.unwrap())
        .with_auth_options(false, true)
        .with_waterline_ui(Some(ui));
    let app = super::router(runtime.clone());

    // Create named namespace `tenant-a` and tenant-bound credentials.
    let (status, body) = live_http(
        &app,
        "POST",
        "/api/namespaces",
        false,
        Some("admin-token"),
        Some("default"),
        &[],
        Some(json!({"name": "tenant-a"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create tenant-a: {body}");

    let tenant_viewer = "dwr_wl_matrix_tenant_a_viewer_0123456789";
    let tenant_operator = "dwr_wl_matrix_tenant_a_operator_0123456789";
    let tenant_worker = "dwr_wl_matrix_tenant_a_worker_0123456789";
    let tenant_metrics = "dwr_wl_matrix_tenant_a_metrics_0123456789";
    for (role, token) in [
        ("viewer", tenant_viewer),
        ("operator", tenant_operator),
        ("worker", tenant_worker),
        ("metrics", tenant_metrics),
    ] {
        let (status, body) = live_http(
            &app,
            "PUT",
            &format!("/api/runtime-credentials/wl-tenant-a-{role}"),
            false,
            Some("admin-token"),
            Some("default"),
            &[],
            Some(json!({
                "token": token,
                "subject": format!("wl-tenant-a:{role}"),
                "roles": [role],
                "tenant": "tenant-a",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create wl tenant-a {role}: {body}");
    }

    // Sign-in role gating: worker/metrics refused, bad token 401, UI roles allowed.
    let bad = send(&app, "POST", "/waterline/session", &[], Some(json!({"token": "bad-token"}))).await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED, "bad sign-in: {}", bad.body);
    for refused in ["worker-token", "metrics-token", tenant_worker, tenant_metrics] {
        let reply = send(&app, "POST", "/waterline/session", &[], Some(json!({"token": refused}))).await;
        assert_eq!(
            (reply.status, reply.body["reason"].as_str()),
            (StatusCode::FORBIDDEN, Some("role_not_permitted_for_ui")),
            "waterline sign-in refused {refused}: {}",
            reply.body
        );
    }

    let viewer = signed_in(&app, VIEWER).await;
    let operator = signed_in(&app, "operator-token").await;
    let admin = signed_in(&app, "admin-token").await;
    let t_viewer = signed_in(&app, tenant_viewer).await;
    let t_operator = signed_in(&app, tenant_operator).await;
    let sessions = [
        ("viewer", viewer.session(), viewer.csrf(), false),
        ("operator", operator.session(), operator.csrf(), false),
        ("admin", admin.session(), admin.csrf(), false),
        ("tenant-viewer", t_viewer.session(), t_viewer.csrf(), true),
        ("tenant-operator", t_operator.session(), t_operator.csrf(), true),
    ];

    // UI routes serve index.html without a session.
    for method in ["GET", "HEAD"] {
        let reply = send(&app, method, "/waterline/workflows/probe", &[], None).await;
        assert_eq!(reply.status, StatusCode::OK, "UI {method}: {}", reply.body);
    }

    // Worker plane is never served under Waterline, regardless of credentials
    // (Bearer headers on `/waterline/api/*` are explicitly rejected with 400).
    for method in ["GET", "POST"] {
        let body = (method == "POST").then(|| json!({}));
        for headers in [
            vec![],
            vec![("cookie", admin.session().as_str()), ("x-dw-csrf-token", admin.csrf().as_str())],
        ] {
            let reply = send(&app, method, "/waterline/api/worker/workflow-tasks/poll", &headers, body.clone()).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "waterline worker {method}: {}", reply.body);
        }
        let bearer = send(
            &app,
            method,
            "/waterline/api/worker/workflow-tasks/poll",
            &[("authorization", "Bearer worker-token")],
            body,
        )
        .await;
        assert_eq!(
            (bearer.status, bearer.body["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("authorization_header_not_accepted")),
            "waterline worker bearer {method}: {}",
            bearer.body
        );
    }

    // Waterline API routes across every role, no cookie, bad cookie, bearer-only,
    // missing CSRF, and cross-tenant header.
    let cases: &[(&str, &str, bool, &[&str])] = &[
        ("GET", "/waterline/api/workflows", false, &["viewer", "operator", "admin", "tenant-viewer", "tenant-operator"]),
        ("POST", "/waterline/api/workflows/probe/query/probe", true, &["viewer", "operator", "admin", "tenant-viewer", "tenant-operator"]),
        ("POST", "/waterline/api/workflows/probe/cancel", true, &["operator", "admin", "tenant-operator"]),
        ("GET", "/waterline/api/system/health", false, &["viewer", "operator", "admin"]),
        ("POST", "/waterline/api/system/repair/pass", true, &["admin"]),
        ("GET", "/waterline/api/namespaces/tenant-a", false, &["viewer", "operator", "admin", "tenant-viewer", "tenant-operator"]),
        ("PUT", "/waterline/api/namespaces/tenant-a", true, &["admin"]),
    ];

    for (method, path, needs_csrf, allowed) in cases {
        let body = (*method != "GET").then(|| json!({}));
        // No cookie and bad cookie must fail with 401 session_required;
        // Bearer headers on the cookie mount are explicitly rejected with 400.
        for (label, headers) in [
            ("no-cookie", vec![]),
            ("bad-cookie", vec![("cookie", "dw_waterline_session=invalid-session-token")]),
        ] {
            let reply = send(&app, method, path, &headers, body.clone()).await;
            assert_eq!(
                (reply.status, reply.body["reason"].as_str()),
                (StatusCode::UNAUTHORIZED, Some("session_required")),
                "{label} {method} {path}: {}",
                reply.body
            );
        }
        let bearer = send(&app, method, path, &[("authorization", "Bearer admin-token")], body.clone()).await;
        assert_eq!(
            (bearer.status, bearer.body["reason"].as_str()),
            (StatusCode::BAD_REQUEST, Some("authorization_header_not_accepted")),
            "bearer-only {method} {path}: {}",
            bearer.body
        );

        for (label, cookie, csrf, is_tenant) in &sessions {
            let mut base_headers = vec![("cookie", cookie.as_str())];
            if *is_tenant {
                base_headers.push(("x-namespace", "tenant-a"));
            }
            if *needs_csrf {
                let no_csrf = send(&app, method, path, &base_headers, body.clone()).await;
                assert_eq!(
                    (no_csrf.status, no_csrf.body["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some("csrf_token_mismatch")),
                    "{label} missing CSRF {method} {path}: {}",
                    no_csrf.body
                );
            }
            let mut with_csrf = base_headers.clone();
            with_csrf.push(("x-dw-csrf-token", csrf.as_str()));
            let reply = send(&app, method, path, &with_csrf, body.clone()).await;
            if allowed.contains(label) {
                assert_ne!(reply.status, StatusCode::UNAUTHORIZED, "{label} {method} {path}: {}", reply.body);
                assert_ne!(
                    (reply.status, reply.body["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some("forbidden")),
                    "{label} {method} {path}: {}",
                    reply.body
                );
            } else {
                assert_eq!(
                    (reply.status, reply.body["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some("forbidden")),
                    "{label} refused {method} {path}: {}",
                    reply.body
                );
            }

            // Cross-tenant requests from a tenant-bound session to `default` must be forbidden.
            if *is_tenant {
                let cross = send(
                    &app,
                    method,
                    path,
                    &[
                        ("cookie", cookie.as_str()),
                        ("x-dw-csrf-token", csrf.as_str()),
                        ("x-namespace", "default"),
                    ],
                    body.clone(),
                )
                .await;
                assert_eq!(
                    (cross.status, cross.body["reason"].as_str()),
                    (StatusCode::FORBIDDEN, Some("forbidden")),
                    "cross-tenant {label} -> default {method} {path}: {}",
                    cross.body
                );
            }
        }
    }

    runtime.close().await;
    database.remove().await;
}
