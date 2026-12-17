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
