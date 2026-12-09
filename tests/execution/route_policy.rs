//! Every route the router registers has a reviewed row in
//! `route-authorization.v1.json`, and `route_roles` admits exactly the roles
//! that row declares. A new route without a row fails here.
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
    assert_eq!(proven, 27, "reviewed lease-proof route count changed");
}
