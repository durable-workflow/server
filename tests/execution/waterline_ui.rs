//! Serving the Waterline UI under its base path (server#1691), with the tiny
//! build in tests/Fixtures/waterline-ui-dist so no Node is needed: the
//! `index.html` fallback and its base rewrite, assets and their caching, 404s,
//! the security headers on every response, a non-default base path, and the
//! binary's refusal to enable Waterline without a UI.
use super::waterline_sessions::{configured, send, settings, signed_in};
use super::*;
use durable_workflow_server::runtime::WaterlineUi;
use std::{path::Path, process::Command};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; \
font-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";
const SCRIPT: &str = "assets/index-F1xture.js";

fn fixture() -> WaterlineUi {
    fn walk(root: &Path, directory: &Path, files: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, files);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_str().unwrap().replace('\\', "/");
                files.push((relative, std::fs::read(&path).unwrap()));
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/Fixtures/waterline-ui-dist");
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    WaterlineUi::from_files(files).unwrap()
}

/// A GET, HEAD or other request; returns the status, headers and raw body.
async fn raw(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap().to_vec();
    (status, headers, body)
}

fn header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> &'a str {
    headers.get(name).map_or("", |value| value.to_str().unwrap())
}

#[track_caller]
fn assert_secured(headers: &axum::http::HeaderMap) {
    assert_eq!(header(headers, "content-security-policy"), CSP);
    assert_eq!(header(headers, "x-content-type-options"), "nosniff");
    assert_eq!(header(headers, "referrer-policy"), "no-referrer");
    assert_eq!(header(headers, "cross-origin-opener-policy"), "same-origin");
}

#[tokio::test]
async fn every_page_route_answers_the_rewritten_index_without_caching() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()).with_waterline_ui(Some(fixture())));
    for path in ["/waterline/", "/waterline/index.html", "/waterline/workflows", "/waterline/sign-in",
        "/waterline/flows/instances/order.1/runs/01J0RUN", "/waterline/no/such/page", "/waterline/assets"] {
        let (status, headers, body) = raw(&app, "GET", path, &[]).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(header(&headers, "content-type"), "text/html; charset=utf-8", "{path}");
        assert_eq!(header(&headers, "cache-control"), "no-store", "{path}");
        assert_secured(&headers);
        let html = String::from_utf8(body).unwrap();
        assert!(html.contains(r#"<meta name="dw-waterline-base" content="/waterline/" />"#), "{html}");
        assert!(html.contains(r#"src="/waterline/assets/index-F1xture.js""#), "{html}");
        assert!(html.contains(r#"href="/waterline/assets/index-F1xture.css""#), "{html}");
        assert!(html.contains(r#"href="/waterline/favicon.svg""#), "{html}");
        assert!(!html.contains("=\"./"), "{html}");
    }
    // The bare base path moves to the directory form, keeping the query.
    let (status, headers, _) = raw(&app, "GET", "/waterline?from=bookmark", &[]).await;
    assert_eq!((status, header(&headers, "location")), (StatusCode::PERMANENT_REDIRECT, "/waterline/?from=bookmark"));
    assert_secured(&headers);
    // HEAD answers the same headers without a body.
    let (status, headers, body) = raw(&app, "HEAD", "/waterline/workflows", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.is_empty());
    assert!(header(&headers, "content-length").parse::<usize>().unwrap() > 0);
    assert_eq!(header(&headers, "cache-control"), "no-store");
    // Pages are read-only.
    let (status, headers, _) = raw(&app, "POST", "/waterline/workflows", &[]).await;
    assert_eq!((status, header(&headers, "allow")), (StatusCode::METHOD_NOT_ALLOWED, "GET, HEAD"));
    assert_secured(&headers);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn assets_are_immutable_typed_compressed_and_missing_ones_are_404() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()).with_waterline_ui(Some(fixture())));
    let script = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/Fixtures/waterline-ui-dist").join(SCRIPT)).unwrap();

    let (status, headers, body) = raw(&app, "GET", &format!("/waterline/{SCRIPT}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&headers, "content-type"), "text/javascript; charset=utf-8");
    assert_eq!(header(&headers, "cache-control"), "public, max-age=31536000, immutable");
    assert_eq!(header(&headers, "vary"), "Accept-Encoding");
    assert!(headers.get("content-encoding").is_none());
    assert_secured(&headers);
    assert_eq!(body, script);

    // A client that accepts gzip gets the copy compressed at startup.
    let (status, headers, body) = raw(&app, "GET", &format!("/waterline/{SCRIPT}"), &[("accept-encoding", "br, gzip;q=0.8")]).await;
    assert_eq!((status, header(&headers, "content-encoding")), (StatusCode::OK, "gzip"));
    assert!(body.len() < script.len());
    assert_eq!(&body[..2], &[0x1f, 0x8b]);
    assert_eq!(miniz_oxide::inflate::decompress_to_vec(&body[10..body.len() - 8]).unwrap(), script);
    let (_, headers, _) = raw(&app, "GET", &format!("/waterline/{SCRIPT}"), &[("accept-encoding", "gzip;q=0")]).await;
    assert!(headers.get("content-encoding").is_none());

    // A file too small to compress is sent as is, without Vary.
    let (status, headers, body) = raw(&app, "GET", "/waterline/assets/index-F1xture.css", &[("accept-encoding", "gzip")]).await;
    assert_eq!((status, header(&headers, "content-type")), (StatusCode::OK, "text/css; charset=utf-8"));
    assert!(headers.get("content-encoding").is_none() && headers.get("vary").is_none());
    assert_eq!(body, b"body{margin:0}\n");

    // A file outside assets/ keeps its name across builds, so it revalidates.
    let (status, headers, _) = raw(&app, "GET", "/waterline/favicon.svg", &[]).await;
    assert_eq!((status, header(&headers, "content-type"), header(&headers, "cache-control")),
        (StatusCode::OK, "image/svg+xml", "no-cache"));

    // A missing asset is 404, never index.html, and so is a lookalike.
    for path in ["/waterline/assets/index-0ld.js", "/waterline/assets/", "/waterline/assets/../index.html",
        "/waterline/assets/index-F1xture.js.map", "/waterline/assets/%69ndex-F1xture.js"] {
        let (status, headers, body) = raw(&app, "GET", path, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(header(&headers, "content-type"), "text/plain; charset=utf-8", "{path}");
        assert_eq!(header(&headers, "cache-control"), "no-store", "{path}");
        assert_secured(&headers);
        assert!(!String::from_utf8_lossy(&body).contains("<html"), "{path}");
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn session_and_api_answers_under_the_base_path_carry_the_same_headers() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()).with_waterline_ui(Some(fixture())));
    let (status, headers, _) = raw(&app, "GET", "/waterline/session", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(header(&headers, "cache-control"), "no-store");
    assert_secured(&headers);
    let session = signed_in(&app, "operator-token").await;
    assert_secured(&session.headers);
    let reply = send(&app, "GET", "/waterline/api/workflows", &[("cookie", &session.session())], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(header(&reply.headers, "cache-control"), "no-store");
    assert_secured(&reply.headers);
    // `{base}/api` itself is the API's, not a page.
    let reply = send(&app, "GET", "/waterline/api", &[], None).await;
    assert_eq!((reply.status, &reply.body["reason"]), (StatusCode::NOT_FOUND, &json!("not_found")));
    // `/api/*` is not under the base path and gets none of them.
    let (_, headers, _) = raw(&app, "GET", "/api/health", &[]).await;
    assert!(headers.get("content-security-policy").is_none());
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_base_path_behind_a_reverse_proxy_prefix_is_rewritten_into_the_page() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(configured(runtime.clone()).with_waterline(Some(settings("/ops/waterline"))).with_waterline_ui(Some(fixture())));
    let (status, headers, body) = raw(&app, "GET", "/ops/waterline/workflows", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_secured(&headers);
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains(r#"content="/ops/waterline/""#), "{html}");
    assert!(html.contains(r#"src="/ops/waterline/assets/index-F1xture.js""#), "{html}");
    assert!(!html.contains("=\"./") && !html.contains("=\"/waterline/"), "{html}");
    let (status, _, _) = raw(&app, "GET", &format!("/ops/waterline/{SCRIPT}"), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let (status, headers, _) = raw(&app, "GET", "/ops/waterline", &[]).await;
    assert_eq!((status, header(&headers, "location")), (StatusCode::PERMANENT_REDIRECT, "/ops/waterline/"));
    let reply = send(&app, "POST", "/ops/waterline/session", &[], Some(json!({"token": "operator-token"}))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["ui"]["base_path"], "/ops/waterline");
    // A proxy that strips the prefix would send these: nothing serves them.
    for path in ["/waterline/", "/workflows", "/", "/assets/index-F1xture.js"] {
        let (status, headers, body) = raw(&app, "GET", path, &[]).await;
        assert_ne!(status, StatusCode::OK, "{path}");
        assert!(headers.get("content-security-policy").is_none(), "{path}");
        assert!(!String::from_utf8_lossy(&body).contains("<html"), "{path}");
    }
    runtime.close().await;
    database.remove().await;
}

#[test]
fn the_binary_refuses_to_enable_waterline_without_a_ui() {
    if WaterlineUi::embedded().is_some() {
        // A build with DW_WATERLINE_UI_DIST serves its UI instead.
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_durable-workflow-server"))
        .env_clear()
        .env("DW_RUST_EXPERIMENTAL", "1")
        .env("DW_AUTH_TOKEN", "waterline-startup-token")
        .env("DW_WATERLINE_ENABLED", "true")
        .env("DW_BIND_ADDRESS", "127.0.0.1:0")
        .env("DB_CONNECTION", "sqlite")
        .env("DB_DATABASE", directory.path().join("never.sqlite"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("DW_WATERLINE_ENABLED is true, but this Server build has no Waterline UI."), "{stderr}");
    // It refuses before it opens storage.
    assert!(!directory.path().join("never.sqlite").exists());
}

/// The commands take the same defaults as the Server: without `DB_CONNECTION`,
/// SQLite.
#[test]
fn schema_upgrade_uses_sqlite_by_default() {
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_durable-workflow-server"))
        .arg("schema-upgrade")
        .env_clear()
        .env("DW_RUST_EXPERIMENTAL", "1")
        .env("DB_DATABASE", directory.path().join("missing.sqlite"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("native_schema_not_initialized\n"), "{stderr}");
}
