//! Failed-auth throttling, trusted-proxy client IP handling, runtime-credential
//! negative caching, and auth-failure metrics/log observability (gaps 1 & 2).
use super::*;
use axum::extract::ConnectInfo;
use durable_workflow_server::runtime::{AuthGuardSettings, TrustedProxies};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

fn peer_request(
    method: &str,
    path: &str,
    peer: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("x-durable-workflow-control-plane-version", "2");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let payload = if body.is_null() {
        Body::empty()
    } else {
        builder = builder.header("content-type", "application/json");
        Body::from(body.to_string())
    };
    let mut request = builder.body(payload).unwrap();
    let addr: SocketAddr = peer.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(addr));
    request
}

async fn send_peer(
    app: &Router,
    method: &str,
    path: &str,
    peer: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let response = app
        .clone()
        .oneshot(peer_request(method, path, peer, headers, body))
        .await
        .unwrap();
    let status = response.status();
    let reply_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, reply_headers, json)
}

#[tokio::test]
async fn failed_auth_is_throttled_per_client_ip_without_blocking_valid_tokens_or_other_clients() {
    let database = TestDatabase::new().await;
    let settings = AuthGuardSettings {
        failure_limit: 3,
        failure_window: Duration::from_secs(60),
        negative_cache_ttl: Duration::from_secs(5),
        trusted_proxies: TrustedProxies::default(),
        log_client_ip: true,
    };
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_role_tokens(Some("worker-secret".into()), Some("operator-secret".into()), Some("admin-secret".into()))
        .with_auth_guard(settings);
    let app = router(runtime.clone());

    // First 3 bad attempts from 198.51.100.10 return 401.
    for _ in 0..3 {
        let (status, _, body) = send_peer(
            &app,
            "GET",
            "/api/workflows",
            "198.51.100.10:50000",
            &[("authorization", "Bearer wrong-token")],
            Value::Null,
        )
        .await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")), "{body}");
    }

    // 4th bad attempt from the same IP is throttled with 429 + Retry-After.
    let (status, headers, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.10:50001",
        &[("authorization", "Bearer wrong-token-2")],
        Value::Null,
    )
    .await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("auth_rate_limited")), "{body}");
    assert!(headers.get("retry-after").is_some(), "missing Retry-After header");

    // Untrusted peer cannot evade the limit by forging X-Forwarded-For.
    let (status, _, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.10:50002",
        &[("authorization", "Bearer wrong-token-3"), ("x-forwarded-for", "203.0.113.99")],
        Value::Null,
    )
    .await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("auth_rate_limited")), "{body}");

    // Valid static credentials from the same IP still work (long-poll / shared NAT safety).
    let (status, _, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.10:50003",
        &[("authorization", "Bearer operator-secret")],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Another client IP is unaffected.
    let (status, _, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.20:50004",
        &[("authorization", "Bearer wrong-token")],
        Value::Null,
    )
    .await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")), "{body}");

    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn trusted_proxy_extracts_rightmost_untrusted_client_ip_and_blocks_spoofing() {
    let database = TestDatabase::new().await;
    let settings = AuthGuardSettings {
        failure_limit: 2,
        failure_window: Duration::from_secs(60),
        negative_cache_ttl: Duration::from_secs(5),
        trusted_proxies: TrustedProxies::parse("10.0.0.0/8, 127.0.0.1").unwrap(),
        log_client_ip: true,
    };
    let runtime = database.open().await.unwrap().with_auth_guard(settings);
    let app = router(runtime.clone());

    // Attacker sends a forged leftmost XFF, real client is 203.0.113.5, proxy hops are 10.1.2.3 -> 127.0.0.1.
    for spoofed in ["1.1.1.1", "2.2.2.2"] {
        let xff = format!("{spoofed}, 203.0.113.5, 10.1.2.3");
        let (status, _, _) = send_peer(
            &app,
            "GET",
            "/api/workflows",
            "127.0.0.1:40000",
            &[("authorization", "Bearer bad"), ("x-forwarded-for", &xff)],
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // 3rd attempt with a new forged leftmost IP is STILL throttled because 203.0.113.5 is the rightmost untrusted hop.
    let (status, _, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "127.0.0.1:40001",
        &[("authorization", "Bearer bad"), ("x-forwarded-for", "3.3.3.3, 203.0.113.5, 10.9.9.9")],
        Value::Null,
    )
    .await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::TOO_MANY_REQUESTS, Some("auth_rate_limited")), "{body}");

    // A different real client behind the same trusted proxy is NOT throttled.
    let (status, _, _) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "127.0.0.1:40002",
        &[("authorization", "Bearer bad"), ("x-forwarded-for", "203.0.113.6")],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn unknown_runtime_credential_is_negatively_cached_and_invalidated_on_upsert() {
    let database = TestDatabase::new().await;
    let settings = AuthGuardSettings {
        failure_limit: 50,
        failure_window: Duration::from_secs(60),
        negative_cache_ttl: Duration::from_secs(30),
        trusted_proxies: TrustedProxies::default(),
        log_client_ip: true,
    };
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_auth_options(false, true)
        .with_auth_guard(settings);
    let app = router(runtime.clone());
    let minted_token = "dwr_fixture_negative_cache_token_0123456789";

    // First failed lookup queries DB and populates the negative cache.
    let (status, _, _) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.50:40000",
        &[("authorization", &format!("Bearer {minted_token}"))],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(runtime.auth_guard_negative_cache_contains(minted_token));

    // Minting the credential via admin API immediately invalidates its negative cache entry.
    let (status, _, body) = send_peer(
        &app,
        "PUT",
        "/api/runtime-credentials/neg-cache-test",
        "198.51.100.50:40001",
        &[("authorization", "Bearer test-token")],
        json!({"token": minted_token, "subject": "svc:neg", "roles": ["viewer"], "tenant": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(!runtime.auth_guard_negative_cache_contains(minted_token));

    // Subsequent call with the newly minted token succeeds immediately without waiting for TTL.
    let (status, _, body) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.50:40002",
        &[("authorization", &format!("Bearer {minted_token}"))],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn auth_failures_are_counted_in_prometheus_metrics_for_unbound_default_scrapes_only() {
    let database = TestDatabase::new().await;
    let settings = AuthGuardSettings {
        failure_limit: 2,
        failure_window: Duration::from_secs(60),
        negative_cache_ttl: Duration::from_secs(5),
        trusted_proxies: TrustedProxies::default(),
        log_client_ip: true,
    };
    let runtime = database
        .open()
        .await
        .unwrap()
        .with_auth_options(false, true)
        .with_role_tokens(Some("worker-secret".into()), Some("operator-secret".into()), Some("admin-secret".into()))
        .with_metrics_token(Some("metrics-secret".into()))
        .with_auth_guard(settings);
    let app = router(runtime.clone());

    // Simulate "401 burst -> 429 throttle -> valid token -> admin route sweep (403)".
    for _ in 0..2 {
        let (status, _, _) = send_peer(
            &app,
            "GET",
            "/api/workflows",
            "198.51.100.77:51000",
            &[("authorization", "Bearer guess")],
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, _) = send_peer(
        &app,
        "GET",
        "/api/workflows",
        "198.51.100.77:51001",
        &[("authorization", "Bearer guess")],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let (status, _, _) = send_peer(
        &app,
        "GET",
        "/api/runtime-credentials",
        "198.51.100.77:51002",
        &[("authorization", "Bearer operator-secret")],
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Scrape /metrics with unbound metrics token -> exposes dw_auth_failures_total.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .header("authorization", "Bearer metrics-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(to_bytes(response.into_body(), 2 * 1024 * 1024).await.unwrap().to_vec()).unwrap();
    assert!(text.contains("# TYPE dw_auth_failures_total counter"), "{text}");
    assert!(
        text.contains("dw_auth_failures_total{route_group=\"control_plane\",reason=\"unauthorized\"} 2\n"),
        "{text}"
    );
    assert!(
        text.contains("dw_auth_failures_total{route_group=\"control_plane\",reason=\"auth_rate_limited\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains("dw_auth_failures_total{route_group=\"admin\",reason=\"forbidden\"} 1\n"),
        "{text}"
    );

    // Tenant-bound metrics credential must NOT see process-wide dw_auth_failures_total.
    let (status, _, body) = send_peer(
        &app,
        "PUT",
        "/api/runtime-credentials/tenant-metrics",
        "198.51.100.77:51003",
        &[("authorization", "Bearer admin-secret")],
        json!({"token": "dwr_fixture_tenant_metrics_token_0123456", "subject": "svc:metrics", "roles": ["metrics"], "tenant": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let tenant_scrape = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .header("authorization", "Bearer dwr_fixture_tenant_metrics_token_0123456")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tenant_scrape.status(), StatusCode::OK);
    let tenant_text = String::from_utf8(to_bytes(tenant_scrape.into_body(), 2 * 1024 * 1024).await.unwrap().to_vec()).unwrap();
    assert!(!tenant_text.contains("dw_auth_failures_total"), "{tenant_text}");

    // Ensure IpAddr import is exercised.
    assert!("127.0.0.1".parse::<IpAddr>().is_ok());

    runtime.close().await;
    database.remove().await;
}
