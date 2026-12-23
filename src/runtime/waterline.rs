//! Waterline in the Server (server#1691): sign-in sessions and the
//! cookie-authenticated API mount under `DW_WATERLINE_PATH`.
//!
//! With `DW_WATERLINE_ENABLED` off (the default) nothing here is mounted and
//! the default base path only answers that Waterline is off. With it on:
//!
//! - `POST {base}/session` exchanges a Server token for an `HttpOnly`,
//!   `SameSite=Strict` session cookie scoped to the base path. `GET` reads the
//!   session, and `DELETE` signs out.
//! - `{base}/api/*` reaches the same handlers as `/api/*`, authenticated by
//!   that cookie instead of a bearer token, with the same role, namespace,
//!   control-plane version and storage admission checks. A request that sends
//!   an `Authorization` header there is refused, so one request never carries
//!   two credentials. `/api/*` itself never reads the cookie.
//! - Every other request under the base path is answered by the UI
//!   (`waterline_ui.rs`): its pages, its assets and their 404s. A runtime
//!   without a UI answers those `503`; the binary refuses to start that way.
//! - Every answer under the base path carries the UI's Content-Security-Policy
//!   and the other headers `waterline_ui::secure` sets.
//!
//! A session never stores or logs the token. Each request through the mount
//! re-checks the credential behind the session: a changed role token, or a
//! rotated, revoked or expired runtime credential, ends it.
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{TimeZone, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use super::{
    Runtime,
    http::{Credential, authenticate, principal_route_roles},
    runtime_credentials::Principal,
    waterline_sessions::SessionRecord,
    waterline_ui::{MountedUi, secure},
};

/// The session cookie's name with `Secure`: the `__Secure-` prefix makes browsers refuse it unless it was set over HTTPS
/// with `Secure`, so a sibling origin cannot plant one.
pub const SECURE_COOKIE: &str = "__Secure-dw_waterline_session";
/// The session cookie's name without `Secure`, for plain HTTP.
pub const COOKIE: &str = "dw_waterline_session";
/// The header that carries the session's CSRF token on every mutating request.
pub const CSRF_HEADER: &str = "x-dw-csrf-token";
/// The UI's own origin, on every request it sends: browsers send `Origin`
/// only with some of them. No other site can set the header.
const PAGE_ORIGIN_HEADER: &str = "x-dw-page-origin";
pub const DEFAULT_PATH: &str = "/waterline";
pub const DEFAULT_SESSION_TTL_SECONDS: i64 = 28_800;
pub const MAX_SESSION_TTL_SECONDS: i64 = 86_400;
pub const MIN_SESSION_TTL_SECONDS: i64 = 300;
pub const DEFAULT_SESSION_IDLE_SECONDS: i64 = 1_800;
pub const MIN_SESSION_IDLE_SECONDS: i64 = 60;
/// Failed sign-ins one client may make in `SIGN_IN_WINDOW` before its
/// further failed attempts are answered `429`. A valid token always signs in.
/// attempt from it is refused until the window ends.
const SIGN_IN_FAILURES: u32 = 10;
/// Successful sign-ins one client may make in `SIGN_IN_WINDOW`, so a loop
/// cannot keep pushing a shared token's other sessions out of its cap.
const SIGN_INS: u32 = 20;
/// How long a limited client's failed attempt waits before its `429`.
const LIMITED_FAILURE_DELAY: Duration = Duration::from_secs(1);
const SIGN_IN_WINDOW: Duration = Duration::from_secs(300);
/// Clients the sign-in limiter tracks; past it, untracked clients share one
/// entry, which still bounds attempts.
const SIGN_IN_CLIENTS: usize = 10_000;
const SIGN_IN_BODY_BYTES: usize = 16 * 1024;
/// A session's idle expiry moves at most this often, so reads do not write
/// the session row on every request.
const TOUCH_INTERVAL_MS: i64 = 60_000;
/// How often the maintenance loop deletes ended sessions.
pub(super) const SESSION_SWEEP_INTERVAL_SECONDS: u64 = 60;
/// Roles that may sign in. Worker and metrics credentials cannot.
const UI_ROLES: [&str; 3] = ["viewer", "operator", "admin"];
/// `DW_WATERLINE_ENV_COLOR` values, the badge colors the UI draws.
pub const ENVIRONMENT_COLORS: [&str; 7] = ["blue", "green", "orange", "purple", "red", "yellow", "neutral"];
const ENVIRONMENT_NAME_CHARS: usize = 64;

/// `DW_WATERLINE_ENV_NAME` and `DW_WATERLINE_ENV_COLOR`: the environment
/// badge the UI shows, such as a red "production".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaterlineEnvironment {
    pub name: String,
    pub color: String,
}

/// `DW_WATERLINE_*`: whether the UI is served, where, and its sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaterlineSettings {
    /// `DW_WATERLINE_PATH`: an absolute path with no trailing slash.
    pub base_path: String,
    /// `DW_WATERLINE_COOKIE_SECURE`: whether the cookie carries `Secure`.
    /// Without the setting, only the cookie of a page on `http://localhost`
    /// goes without it (Server #2123).
    pub cookie_secure: Option<bool>,
    /// `DW_WATERLINE_SESSION_TTL_SECONDS`: a session's absolute lifetime.
    pub session_ttl_seconds: i64,
    /// `DW_WATERLINE_SESSION_IDLE_SECONDS`: how long a session may go unused.
    pub session_idle_seconds: i64,
    /// `DW_WATERLINE_ENV_NAME` / `DW_WATERLINE_ENV_COLOR`, or `None`.
    pub environment: Option<WaterlineEnvironment>,
}

impl WaterlineSettings {
    /// The defaults under `base_path`, which must be a valid base path.
    pub fn new(base_path: &str) -> Result<Self, String> {
        Ok(Self {
            base_path: base_path_setting(base_path)?,
            cookie_secure: None,
            session_ttl_seconds: DEFAULT_SESSION_TTL_SECONDS,
            session_idle_seconds: DEFAULT_SESSION_IDLE_SECONDS,
            environment: None,
        })
    }

    /// The settings from the environment, or `None` while
    /// `DW_WATERLINE_ENABLED` is off.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        if !flag(&lookup, "DW_WATERLINE_ENABLED", false)? {
            return Ok(None);
        }
        let mut settings = Self::new(lookup("DW_WATERLINE_PATH").as_deref().unwrap_or(DEFAULT_PATH))?;
        settings.cookie_secure = optional_flag(&lookup, "DW_WATERLINE_COOKIE_SECURE")?;
        settings.session_ttl_seconds = seconds(&lookup, "DW_WATERLINE_SESSION_TTL_SECONDS", DEFAULT_SESSION_TTL_SECONDS,
            MIN_SESSION_TTL_SECONDS, MAX_SESSION_TTL_SECONDS)?;
        settings.session_idle_seconds = seconds(&lookup, "DW_WATERLINE_SESSION_IDLE_SECONDS",
            DEFAULT_SESSION_IDLE_SECONDS.min(settings.session_ttl_seconds), MIN_SESSION_IDLE_SECONDS, settings.session_ttl_seconds)?;
        settings.environment = environment(&lookup)?;
        Ok(Some(settings))
    }
}

fn environment(lookup: &impl Fn(&str) -> Option<String>) -> Result<Option<WaterlineEnvironment>, String> {
    // Waterline's own `WATERLINE_ENV_*` names are honored, deprecated, when
    // the `DW_` name is unset; the environment audit warns about them.
    let read = |name: &str, legacy: &str| lookup(name).or_else(|| lookup(legacy));
    let name = read("DW_WATERLINE_ENV_NAME", "WATERLINE_ENV_NAME").map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
    let color = read("DW_WATERLINE_ENV_COLOR", "WATERLINE_ENV_COLOR").map(|color| color.trim().to_ascii_lowercase()).filter(|color| !color.is_empty());
    let Some(name) = name else {
        return match color {
            Some(_) => Err("DW_WATERLINE_ENV_COLOR needs DW_WATERLINE_ENV_NAME".to_owned()),
            None => Ok(None),
        };
    };
    if name.chars().count() > ENVIRONMENT_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(format!("DW_WATERLINE_ENV_NAME must be at most {ENVIRONMENT_NAME_CHARS} characters, without control characters"));
    }
    let color = color.unwrap_or_else(|| "neutral".to_owned());
    if !ENVIRONMENT_COLORS.contains(&color.as_str()) {
        return Err(format!("DW_WATERLINE_ENV_COLOR must be one of {}", ENVIRONMENT_COLORS.join(", ")));
    }
    Ok(Some(WaterlineEnvironment { name, color }))
}

fn flag(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: bool) -> Result<bool, String> {
    Ok(optional_flag(lookup, name)?.unwrap_or(default))
}

fn optional_flag(lookup: &impl Fn(&str) -> Option<String>, name: &str) -> Result<Option<bool>, String> {
    match lookup(name).as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("true" | "1") => Ok(Some(true)),
        Some("false" | "0") => Ok(Some(false)),
        Some(_) => Err(format!("{name} must be true, false, 1 or 0")),
    }
}

fn seconds(lookup: &impl Fn(&str) -> Option<String>, name: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    match lookup(name).as_deref().map(str::trim) {
        None | Some("") => Ok(default),
        Some(value) => value.parse::<i64>().ok().filter(|value| (min..=max).contains(value))
            .ok_or_else(|| format!("{name} must be a whole number of seconds from {min} to {max}")),
    }
}

/// A base path is absolute, has no trailing slash, and is made of URL-safe
/// segments. It may not shadow `/api` or `/metrics`.
fn base_path_setting(path: &str) -> Result<String, String> {
    let refused = |why: &str| Err(format!("DW_WATERLINE_PATH must be an absolute path such as {DEFAULT_PATH}: {why}"));
    let Some(rest) = path.strip_prefix('/') else {
        return refused("it must start with /");
    };
    if rest.is_empty() || path.len() > 128 {
        return refused("it must name 1 to 127 characters after the leading /");
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty() || *segment == "." || *segment == "..") {
        return refused("it may not have empty, '.' or '..' segments or a trailing /");
    }
    if !rest.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte)) {
        return refused("it may use only letters, digits, '-', '.', '_', '~' and '/'");
    }
    if matches!(segments[0].to_ascii_lowercase().as_str(), "api" | "metrics") {
        return refused("it may not start with /api or /metrics");
    }
    Ok(path.to_owned())
}

/// Sign-in attempts of one kind per client address, counted in fixed
/// windows of `SIGN_IN_WINDOW` from a client's first attempt; a success never
/// resets the failure count. Past `SIGN_IN_CLIENTS` tracked addresses, new
/// ones share one `overflow` entry, which they are also checked against, so
/// the count stays bounded in memory and in attempts.
struct SignInLimiter {
    limit: u32,
    clients: Mutex<HashMap<String, (Instant, u32)>>,
}

const OVERFLOW: &str = "overflow";

impl SignInLimiter {
    fn new(limit: u32) -> Self {
        Self { limit, clients: Mutex::default() }
    }

    /// Seconds until `client`'s window ends, while it has used its limit.
    fn retry_after(&self, client: &str) -> Option<u64> {
        let clients = self.clients.lock().unwrap();
        let (started, attempts) = clients.get(client).or_else(|| clients.get(OVERFLOW))?;
        let remaining = SIGN_IN_WINDOW.checked_sub(started.elapsed())?;
        (*attempts >= self.limit).then(|| remaining.as_secs().max(1))
    }

    fn record(&self, client: &str) {
        let mut clients = self.clients.lock().unwrap();
        if clients.len() >= SIGN_IN_CLIENTS && !clients.contains_key(client) {
            clients.retain(|_, (started, _)| started.elapsed() < SIGN_IN_WINDOW);
        }
        let key = if clients.len() >= SIGN_IN_CLIENTS && !clients.contains_key(client) { OVERFLOW } else { client };
        let entry = clients.entry(key.to_owned()).or_insert((Instant::now(), 0));
        if entry.0.elapsed() >= SIGN_IN_WINDOW {
            *entry = (Instant::now(), 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }
}

struct Front {
    runtime: Runtime,
    settings: WaterlineSettings,
    api: Router,
    /// Failed sign-ins per client.
    failures: SignInLimiter,
    /// Successful sign-ins per client.
    sign_ins: SignInLimiter,
    /// The UI with its `index.html` rewritten for the base path, or `None`.
    ui: Option<MountedUi>,
}

/// The API router behind the Waterline front when it is enabled. While it is
/// off, only its default address answers, and says so (Server #2105).
pub(super) fn mount(api: Router, runtime: Runtime) -> Router {
    let Some(settings) = runtime.waterline.clone() else {
        let off = axum::routing::any(waterline_off);
        return api.route(DEFAULT_PATH, off.clone())
            .route(&format!("{DEFAULT_PATH}/"), off.clone())
            .route(&format!("{DEFAULT_PATH}/{{*rest}}"), off);
    };
    // The base path goes into index.html once, here, when the Server starts.
    let ui = runtime.waterline_ui.clone().map(|ui| MountedUi::new(ui, &settings.base_path));
    let front = Arc::new(Front { runtime, settings: (*settings).clone(), api,
        failures: SignInLimiter::new(SIGN_IN_FAILURES), sign_ins: SignInLimiter::new(SIGN_INS), ui });
    Router::new().fallback(move |request: Request| {
        let front = front.clone();
        async move { front.serve(request).await }
    })
}

/// The principal a session authenticated, for `guard` (server#1691). Only
/// the Waterline front inserts it, after it has checked the session.
#[derive(Clone)]
pub(super) struct SessionPrincipal(pub(super) Principal);

impl Front {
    async fn serve(&self, request: Request) -> Response {
        let base = self.settings.base_path.as_str();
        let path = request.uri().path();
        let Some(rest) = path.strip_prefix(base).filter(|rest| rest.is_empty() || rest.starts_with('/')) else {
            return self.api.clone().oneshot(request).await.unwrap_or_else(|never| match never {});
        };
        let mut response = if rest == "/session" {
            match *request.method() {
                Method::POST => self.sign_in(request).await,
                Method::GET | Method::HEAD => self.show(request).await,
                Method::DELETE => self.sign_out(request).await,
                _ => {
                    let mut response = refusal(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "Use GET, POST or DELETE.");
                    response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD, POST, DELETE"));
                    response
                }
            }
        } else if rest.starts_with("/api/") {
            let suffix = rest.to_owned();
            self.through_mount(request, &suffix).await
        } else if rest == "/api" {
            refusal(StatusCode::NOT_FOUND, "not_found", "No Waterline API route matches this request.")
        } else if let Some(ui) = &self.ui {
            // UI files choose their own caching; secure() makes the rest no-store.
            let mut response = ui.respond(request.method(), rest, request.uri().query(), request.headers());
            secure(&mut response);
            return response;
        } else if matches!(*request.method(), Method::GET | Method::HEAD) {
            no_ui()
        } else {
            refusal(StatusCode::NOT_FOUND, "not_found", "No Waterline route matches this request.")
        };
        // Session and API answers are never cached, whatever the handler set.
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        secure(&mut response);
        response
    }

    fn client_ip(&self, request: &Request) -> Option<String> {
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| address.ip());
        self.runtime.auth_guard.client_ip(peer, request.headers())
    }

    /// `POST {base}/session`.
    async fn sign_in(&self, request: Request) -> Response {
        let client_ip = self.client_ip(&request);
        if !same_site(request.headers()) {
            self.runtime.auth_guard.record_failure(
                "waterline",
                "cross_site_request",
                StatusCode::FORBIDDEN,
                client_ip.as_deref(),
            );
            return cross_site();
        }
        if self.settings.cookie_secure != Some(false)
            && page_origins(request.headers()).any(|origin| origin.starts_with("http://") && !on_this_machine(origin))
        {
            return refusal(StatusCode::BAD_REQUEST, "https_required",
                "This page was opened over plain HTTP, so the browser would not keep the session. Open Waterline over HTTPS, \
                 or on the Server's own machine at http://localhost. DW_WATERLINE_COOKIE_SECURE=false allows plain HTTP, \
                 which lets others on the network read the token and the session.");
        }
        let json_body = request.headers().get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next().is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json")));
        if !json_body {
            return refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json_required", "Send the sign-in request as application/json.");
        }
        let client = client_ip.clone().unwrap_or_else(|| "unknown".to_owned());
        let previous = match self.session_id(request.headers()) {
            Ok(id) => id.map(|id| hash(&id)),
            Err(response) => return response,
        };
        let cookies = self.cookies(request.headers());
        let bytes = match read_sign_in_body(request.into_body(), super::payload_limits::body_read_timeout()).await {
            Ok(bytes) => bytes,
            Err(response) => return response,
        };
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let access = match body.get("access").map(Value::as_str) {
            None | Some(Some("write")) => "write",
            Some(Some("read")) => "read",
            Some(_) => return refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sign_in_request", "access must be \"read\" or \"write\"."),
        };
        let token = body.get("token").and_then(Value::as_str).filter(|token| !token.is_empty() && token.len() <= 4096);
        if token.is_none() && !self.runtime.auth.anonymous {
            return refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sign_in_request", "Send the Server token as a non-empty \"token\" string.");
        }
        let requested_namespace = match body.get("namespace") {
            None | Some(Value::Null) => None,
            Some(Value::String(namespace)) if !namespace.trim().is_empty() && namespace.len() <= 128 => Some(namespace.trim().to_lowercase()),
            Some(_) => return refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_sign_in_request", "namespace must be a namespace name."),
        };
        let authenticated = match authenticate(&self.runtime, token).await {
            Ok(authenticated) => authenticated,
            Err(error) => return storage_failure(error),
        };
        // Authentication comes first, so clients behind one proxy address
        // never lock each other out: a valid token always signs in, and only
        // failed attempts are limited.
        let Some((principal, credential)) = authenticated else {
            return self.failed_sign_in(&client, StatusCode::UNAUTHORIZED, "unauthorized", "The token is not valid.").await;
        };
        // A worker or metrics token is real, and /api/* already tells its
        // holder so; it still counts as a failed sign-in.
        if !may_sign_in(&principal) {
            return self.failed_sign_in(&client, StatusCode::FORBIDDEN, "role_not_permitted_for_ui",
                "This token's role cannot sign in to Waterline. Sign in with a viewer, operator or admin token.").await;
        }
        // The namespace the session acts in when a request names none: the
        // requested one, else the credential's tenant, else `default`.
        let namespace = requested_namespace.clone()
            .or_else(|| principal.visible_tenant())
            .unwrap_or_else(|| "default".to_owned());
        if !principal.allows(&UI_ROLES, &namespace, None, false) {
            return refusal(StatusCode::FORBIDDEN, "namespace_not_permitted", "This token cannot act in that namespace.");
        }
        if requested_namespace.is_some() {
            match self.runtime.namespace_exists(&namespace).await {
                Ok(true) => {}
                Ok(false) => return refusal(StatusCode::NOT_FOUND, "namespace_not_found", "That namespace is not registered."),
                Err(error) => return storage_failure(error),
            }
        }
        if let Some(seconds) = self.sign_ins.retry_after(&client) {
            return too_many(seconds, "too_many_sign_ins", "Too many sign-ins from this address. Wait, then sign in again.");
        }
        self.sign_ins.record(&client);
        let id = new_session_id();
        let now = Utc::now().timestamp_millis();
        let (credential_kind, credential_ref) = match credential {
            Credential::Role(role) => (format!("role:{role}"), None),
            Credential::Legacy => ("legacy".to_owned(), None),
            Credential::Runtime => ("runtime".to_owned(), token.map(super::runtime_credentials::token_hash)),
            Credential::Anonymous => ("anonymous".to_owned(), None),
            // `may_sign_in` refused the metrics role above.
            Credential::Metrics => unreachable!("metrics credentials cannot sign in"),
        };
        let record = SessionRecord {
            id_hash: hash(&id),
            credential_kind,
            credential_ref,
            token_fingerprint: self.fingerprint(token.unwrap_or("")),
            principal: json!({"subject":principal.subject,"roles":principal.roles,"method":principal.method,"tenant":principal.tenant}),
            access: access.to_owned(),
            namespace,
            created_at: now,
            last_seen_at: now,
            idle_expires_at: now + self.settings.session_idle_seconds * 1000,
            expires_at: now + self.settings.session_ttl_seconds * 1000,
        };
        if let Err(error) = self.runtime.create_waterline_session(&record, previous.as_deref()).await {
            return storage_failure(error);
        }
        let principal = scoped(principal, access);
        let mut response = (StatusCode::CREATED, Json(self.document(&id, &record, &principal))).into_response();
        // The cookie that this page gets, and none beside it.
        self.set_cookies(&mut response, cookies, Some(&id));
        response
    }

    /// A failed sign-in: counted, and answered `429` after a short delay
    /// while the client has used its failures for the window.
    async fn failed_sign_in(&self, client: &str, status: StatusCode, reason: &'static str, message: &str) -> Response {
        let logged_ip = (client != "unknown").then_some(client);
        if let Some(seconds) = self.failures.retry_after(client) {
            self.runtime.auth_guard.record_failure(
                "waterline",
                "too_many_sign_in_attempts",
                StatusCode::TOO_MANY_REQUESTS,
                logged_ip,
            );
            tokio::time::sleep(LIMITED_FAILURE_DELAY).await;
            return too_many(seconds, "too_many_sign_in_attempts", "Too many failed sign-in attempts. Wait, then try again.");
        }
        self.failures.record(client);
        self.runtime.auth_guard.record_failure("waterline", reason, status, logged_ip);
        refusal(status, reason, message)
    }

    /// The session id from the request's cookie, when it has the shape this
    /// Server issues. A request with more than one session cookie is
    /// refused, so a cookie planted beside the real one is never chosen.
    fn session_id(&self, headers: &HeaderMap) -> Result<Option<String>, Response> {
        for name in self.cookies(headers) {
            match session_cookie(headers, name) {
                Ok(None) => {}
                Ok(found) => return Ok(found),
                Err(()) => return Err(refusal(StatusCode::BAD_REQUEST, "multiple_session_cookies",
                    "The request carries more than one Waterline session cookie. Clear this site's cookies, then sign in again.")),
            }
        }
        Ok(None)
    }

    /// The names of the session cookies this request may carry. A sign-in
    /// sets the first. The one without `Secure` is accepted only from a page
    /// that would have been given it: anybody on the network can plant such a
    /// cookie for a site that uses HTTPS.
    fn cookies(&self, headers: &HeaderMap) -> &'static [&'static str] {
        match self.settings.cookie_secure {
            Some(true) => &[SECURE_COOKIE],
            Some(false) => &[COOKIE],
            None if local_page(headers) => &[COOKIE, SECURE_COOKIE],
            None => &[SECURE_COOKIE],
        }
    }

    /// `GET {base}/session`: who the session is and what it may do.
    async fn show(&self, request: Request) -> Response {
        let client_ip = self.client_ip(&request);
        match self.session(request.headers()).await {
            Ok(Some((id, record, principal))) => Json(self.document(&id, &record, &principal)).into_response(),
            Ok(None) => {
                self.runtime.auth_guard.record_failure(
                    "waterline",
                    "session_required",
                    StatusCode::UNAUTHORIZED,
                    client_ip.as_deref(),
                );
                self.session_required(request.headers())
            }
            Err(response) => response,
        }
    }

    /// `DELETE {base}/session`: signs out. Signing out of a session that has
    /// already ended succeeds too.
    async fn sign_out(&self, request: Request) -> Response {
        let client_ip = self.client_ip(&request);
        let id = match self.session_id(request.headers()) {
            Ok(Some(id)) => id,
            Ok(None) => return self.signed_out(request.headers()),
            Err(response) => return response,
        };
        let found = match self.runtime.waterline_session(&hash(&id), Utc::now().timestamp_millis()).await {
            Ok(found) => found,
            Err(error) => return storage_failure(error),
        };
        if found.is_some() {
            if let Some((reason, refused)) = csrf_refusal(request.headers(), &id) {
                self.runtime.auth_guard.record_failure(
                    "waterline",
                    reason,
                    StatusCode::FORBIDDEN,
                    client_ip.as_deref(),
                );
                return refused;
            }
            if let Err(error) = self.runtime.delete_waterline_session(&hash(&id)).await {
                return storage_failure(error);
            }
        }
        self.signed_out(request.headers())
    }

    /// `{base}/api/*`: the `/api/*` request, authenticated by the session.
    async fn through_mount(&self, mut request: Request, suffix: &str) -> Response {
        let client_ip = self.client_ip(&request);
        if request.headers().contains_key(header::AUTHORIZATION) {
            return refusal(StatusCode::BAD_REQUEST, "authorization_header_not_accepted",
                "The Waterline API authenticates with the session cookie. Send bearer tokens to /api/* instead.");
        }
        // The worker protocol is for SDK workers with bearer tokens; a
        // browser session never polls or completes tasks.
        if suffix.starts_with("/api/worker/") {
            return refusal(StatusCode::NOT_FOUND, "not_found", "The worker protocol is not served on the Waterline API.");
        }
        let (id, record, principal) = match self.session(request.headers()).await {
            Ok(Some(session)) => session,
            Ok(None) => {
                self.runtime.auth_guard.record_failure(
                    "waterline",
                    "session_required",
                    StatusCode::UNAUTHORIZED,
                    client_ip.as_deref(),
                );
                return self.session_required(request.headers());
            }
            Err(response) => return response,
        };
        if !matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS)
            && let Some((reason, refused)) = csrf_refusal(request.headers(), &id)
        {
            self.runtime.auth_guard.record_failure(
                "waterline",
                reason,
                StatusCode::FORBIDDEN,
                client_ip.as_deref(),
            );
            return refused;
        }
        let target = match request.uri().query() {
            Some(query) => format!("{suffix}?{query}"),
            None => suffix.to_owned(),
        };
        let Ok(uri) = target.parse::<Uri>() else {
            return refusal(StatusCode::BAD_REQUEST, "invalid_request_target", "The request target is not valid.");
        };
        *request.uri_mut() = uri;
        // The UI downloads a history export through a plain link, and a
        // browser navigation cannot send the control-plane header.
        if matches!(*request.method(), Method::GET | Method::HEAD)
            && is_history_export(request.uri().path())
            && !request.headers().contains_key(CONTROL_PLANE_VERSION_HEADER)
        {
            request.headers_mut().insert(CONTROL_PLANE_VERSION_HEADER, HeaderValue::from_static("2"));
        }
        // A request that names no namespace acts in the session's.
        let names_namespace = request.headers().contains_key("x-namespace")
            || request.uri().query().is_some_and(|query| query.split('&').any(|pair| pair.split('=').next() == Some("namespace")));
        if !names_namespace && let Ok(value) = HeaderValue::from_str(&record.namespace) {
            request.headers_mut().insert("x-namespace", value);
        }
        // Handlers see the session's principal, never its cookie.
        request.headers_mut().remove(header::COOKIE);
        request.extensions_mut().insert(SessionPrincipal(principal));
        self.api.clone().oneshot(request).await.unwrap_or_else(|never| match never {})
    }

    /// The live session the request's cookie names, with the principal it
    /// may act as now. `Ok(None)` when there is none.
    async fn session(&self, headers: &HeaderMap) -> Result<Option<(String, SessionRecord, Principal)>, Response> {
        let Some(id) = self.session_id(headers)? else {
            return Ok(None);
        };
        let now = Utc::now().timestamp_millis();
        let id_hash = hash(&id);
        let Some(record) = self.runtime.waterline_session(&id_hash, now).await.map_err(storage_failure)? else {
            return Ok(None);
        };
        let Some(principal) = self.current_principal(&record).await.map_err(storage_failure)? else {
            // The credential behind the session changed or ended.
            self.runtime.delete_waterline_session(&id_hash).await.map_err(storage_failure)?;
            return Ok(None);
        };
        let mut record = record;
        if now - record.last_seen_at >= TOUCH_INTERVAL_MS {
            let idle_expires_at = (now + self.settings.session_idle_seconds * 1000).min(record.expires_at);
            self.runtime.touch_waterline_session(&id_hash, now, idle_expires_at).await.map_err(storage_failure)?;
            record.last_seen_at = now;
            record.idle_expires_at = idle_expires_at;
        }
        Ok(Some((id, record.clone(), scoped(principal, &record.access))))
    }

    /// The principal the session's credential authenticates as now, or
    /// `None` when that credential changed, ended or may no longer sign in.
    async fn current_principal(&self, record: &SessionRecord) -> super::Result<Option<Principal>> {
        let runtime = &self.runtime;
        let matches = |token: Option<&str>| token.is_some_and(|token| {
            super::constant_time::eq_str(&self.fingerprint(token), &record.token_fingerprint)
        });
        let principal = match record.credential_kind.as_str() {
            "legacy" if !runtime.auth.anonymous && matches(Some(&runtime.token)) => {
                let mut principal = Principal::role("admin", "token", runtime.role_tokens.iter().all(Option::is_none));
                principal.subject = "legacy-token".into();
                principal.claims = json!({"legacy_credential": true});
                Some(principal)
            }
            "anonymous" if runtime.auth.anonymous => {
                let mut principal = Principal::role("admin", "none", true);
                principal.subject = "anonymous".into();
                Some(principal)
            }
            "runtime" if runtime.auth.runtime_credentials && !runtime.auth.anonymous => match &record.credential_ref {
                Some(token_hash) => runtime.runtime_credential_principal_for_hash(token_hash).await?,
                None => None,
            },
            kind if !runtime.auth.anonymous => {
                let role = kind.strip_prefix("role:").unwrap_or_default();
                let token = match role {
                    "worker" => runtime.role_tokens[0].as_deref(),
                    "operator" => runtime.role_tokens[1].as_deref(),
                    "admin" => runtime.role_tokens[2].as_deref(),
                    "viewer" => runtime.viewer_token.as_deref(),
                    _ => None,
                };
                matches(token).then(|| Principal::role(role, "token", false))
            }
            _ => None,
        };
        Ok(principal.filter(may_sign_in))
    }

    /// An HMAC of a token under a key derived from `DW_AUTH_TOKEN`, which
    /// every node of a cluster shares. Changing it ends every session.
    fn fingerprint(&self, token: &str) -> String {
        let key = Sha256::new().chain_update(b"durable-workflow/waterline-session-key/v1\0")
            .chain_update(self.runtime.token.as_bytes()).finalize();
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
        mac.update(token.as_bytes());
        hex(&mac.finalize().into_bytes())
    }

    /// The session document `POST` and `GET {base}/session` return.
    fn document(&self, id: &str, record: &SessionRecord, principal: &Principal) -> Value {
        let tenant = principal.visible_tenant();
        let namespace = record.namespace.as_str();
        let can = |method: Method, path: &str| {
            principal.allows(principal_route_roles(principal, &method, path, false), namespace, None, false)
        };
        let base = &self.settings.base_path;
        json!({
            "principal": {"subject": principal.subject, "roles": principal.roles, "tenant": tenant, "method": principal.method},
            "session": {
                "access": record.access,
                "created_at": iso(record.created_at),
                "expires_at": iso(record.expires_at),
                "idle_expires_at": iso(record.idle_expires_at),
                "idle_timeout_seconds": self.settings.session_idle_seconds,
            },
            "csrf_token": csrf_token(id),
            "namespace": {"current": namespace, "fixed": tenant.is_some()},
            // Named for what the UI shows or enables (server#1693).
            "capabilities": {
                "read_workflows": can(Method::GET, "/api/workflows"),
                "query": can(Method::POST, "/api/workflows/probe/query/probe"),
                "write_workflows": can(Method::POST, "/api/workflows/probe/cancel"),
                "read_system_health": can(Method::GET, "/api/system/health"),
                "read_dashboard": can(Method::GET, "/api/system/operator-dashboard/bounded"),
                "read_workers": can(Method::GET, "/api/workers"),
                "manage_schedules": can(Method::POST, "/api/schedules/probe/pause"),
                "pause_activity_dispatch": can(Method::POST, "/api/task-queues/probe/activity-dispatch/pause"),
                "read_service_catalog": can(Method::GET, "/api/service-catalog/endpoints"),
                "read_version_usage": can(Method::GET, "/api/workflow-version-usage"),
                "admin": can(Method::POST, "/api/system/repair/pass"),
            },
            "server": {"version": super::cluster_info::version(), "build": super::cluster_info::build_identity().1},
            "ui": {
                "base_path": base,
                "api_base_path": format!("{base}/api"),
                "csrf_header": "X-DW-CSRF-Token",
                "environment": self.settings.environment.as_ref().map(|environment| json!({"name": environment.name, "color": environment.color})),
            },
        })
    }

    /// Gives the first of `cookies` the session, or clears it, and clears
    /// the others.
    fn set_cookies(&self, response: &mut Response, cookies: &[&str], id: Option<&str>) {
        for (position, name) in cookies.iter().enumerate() {
            let (value, age) = match id {
                Some(id) if position == 0 => (id, self.settings.session_ttl_seconds),
                _ => ("", 0),
            };
            let secure = if *name == SECURE_COOKIE { "; Secure" } else { "" };
            let cookie = format!("{name}={value}; Path={}; Max-Age={age}; HttpOnly; SameSite=Strict{secure}", self.settings.base_path);
            response.headers_mut().append(header::SET_COOKIE, HeaderValue::from_str(&cookie).expect("validated cookie value"));
        }
    }

    fn session_required(&self, headers: &HeaderMap) -> Response {
        let mut response = refusal(StatusCode::UNAUTHORIZED, "session_required", "Sign in to Waterline with a Server token.");
        self.set_cookies(&mut response, self.cookies(headers), None);
        response
    }

    fn signed_out(&self, headers: &HeaderMap) -> Response {
        let mut response = StatusCode::NO_CONTENT.into_response();
        self.set_cookies(&mut response, self.cookies(headers), None);
        response
    }
}

/// The origins the browser names for the page behind a request. `null` names
/// none: some browsers send it because of the pages' `no-referrer` policy.
fn page_origins(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    [PAGE_ORIGIN_HEADER, header::ORIGIN.as_str()].into_iter()
        .flat_map(|name| headers.get_all(name))
        .map(|value| value.to_str().unwrap_or("unreadable"))
        .filter(|origin| *origin != "null")
}

/// Whether a request comes from a page on `http://localhost` or another
/// loopback address. A request that names no page, such as the link to a
/// history export, is judged by its `Host`.
fn local_page(headers: &HeaderMap) -> bool {
    let mut origins = page_origins(headers).peekable();
    if origins.peek().is_some() {
        return origins.all(on_this_machine);
    }
    headers.get(header::HOST).and_then(|host| host.to_str().ok())
        .is_some_and(|host| on_this_machine(&format!("http://{host}")))
}

/// Whether an origin is plain HTTP with a loopback host. Browsers never send
/// such a request over the network.
fn on_this_machine(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("http://").and_then(|rest| rest.parse::<axum::http::uri::Authority>().ok()) else {
        return false;
    };
    let host = authority.host();
    !authority.as_str().contains('@') && (host.eq_ignore_ascii_case("localhost")
        || host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback()))
}

/// A principal that may sign in: a viewer, operator or admin role, or the
/// legacy token's full access.
fn may_sign_in(principal: &Principal) -> bool {
    principal.legacy_full_access || principal.roles.iter().any(|role| UI_ROLES.contains(&role.as_str()))
}

/// The principal a session acts as: its credential's, or only the viewer
/// role for a session that signed in with `"access":"read"`.
fn scoped(mut principal: Principal, access: &str) -> Principal {
    if access == "read" {
        principal.roles = vec!["viewer".to_owned()];
        principal.legacy_full_access = false;
    }
    principal
}

/// The `name` cookie's value when it has the shape this Server issues, or
/// `Err` when the request carries the cookie more than once.
fn session_cookie(headers: &HeaderMap, name: &str) -> Result<Option<String>, ()> {
    let values: Vec<&str> = headers.get_all(header::COOKIE).iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value.trim())
        .collect();
    match values.as_slice() {
        [] => Ok(None),
        [value] => Ok(Some((*value).to_owned()).filter(|value| value.len() == 43
            && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))),
        _ => Err(()),
    }
}

/// 256 random bits, base64url without padding.
fn new_session_id() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("operating system randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

fn hash(id: &str) -> String {
    hex(&Sha256::digest(id.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The session's CSRF token: derived from the session id, so it is never
/// stored and changes whenever the id does.
fn csrf_token(id: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(id.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"durable-workflow/waterline-csrf/v1");
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// The refusal for a mutating request without the session's CSRF token, or
/// one a browser marks as cross-site.
fn csrf_refusal(headers: &HeaderMap, id: &str) -> Option<(&'static str, Response)> {
    if !same_site(headers) {
        return Some(("cross_site_request", cross_site()));
    }
    let expected = csrf_token(id);
    let sent = headers.get(CSRF_HEADER).map(HeaderValue::as_bytes).unwrap_or_default();
    (!super::constant_time::eq_bytes(sent, expected.as_bytes())).then(|| (
        "csrf_token_mismatch",
        refusal(
            StatusCode::FORBIDDEN,
            "csrf_token_mismatch",
            "Send the session's csrf_token in the X-DW-CSRF-Token header.",
        ),
    ))
}

/// Browsers mark each request with `Sec-Fetch-Site`. Only a same-origin
/// request may sign in or change anything; a client that sends no such
/// header is not a browser acting for another site.
fn same_site(headers: &HeaderMap) -> bool {
    headers.get("sec-fetch-site").is_none_or(|site| site.as_bytes().eq_ignore_ascii_case(b"same-origin"))
}

fn cross_site() -> Response {
    refusal(StatusCode::FORBIDDEN, "cross_site_request", "Waterline accepts this request only from its own pages.")
}

fn too_many(seconds: u64, reason: &str, message: &str) -> Response {
    let mut response = (StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"reason": reason, "message": message, "retry_after_seconds": seconds}))).into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    response
}

fn refusal(status: StatusCode, reason: &str, message: &str) -> Response {
    (status, Json(json!({"reason": reason, "message": message}))).into_response()
}

/// Reads the pre-authentication sign-in body within `read_timeout` and
/// `SIGN_IN_BODY_BYTES`, closing the connection on timeout so a stalled client
/// cannot hold a socket open indefinitely.
async fn read_sign_in_body(body: axum::body::Body, read_timeout: Duration) -> Result<axum::body::Bytes, Response> {
    match tokio::time::timeout(read_timeout, axum::body::to_bytes(body, SIGN_IN_BODY_BYTES)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(_)) => Err(refusal(StatusCode::PAYLOAD_TOO_LARGE, "sign_in_request_too_large", "The sign-in request is too large.")),
        Err(_) => {
            let mut response = (
                StatusCode::REQUEST_TIMEOUT,
                Json(json!({
                    "reason": "request_body_timeout",
                    "message": format!("The sign-in request body did not arrive within {} seconds.", read_timeout.as_secs()),
                    "timeout_seconds": read_timeout.as_secs(),
                })),
            )
                .into_response();
            response.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
            Err(response)
        }
    }
}

/// A storage failure, answered without its error text.
fn storage_failure(error: super::RuntimeError) -> Response {
    if let Some(diagnostic) = error.storage_diagnostic() {
        eprintln!("{diagnostic}");
    }
    let mut response = refusal(StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable",
        "Waterline sessions are temporarily unavailable. Retry the request.");
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// The default base path while Waterline is off: says so, and how to turn it
/// on (Server #2105).
async fn waterline_off(request: Request) -> Response {
    const MESSAGE: &str = "Waterline, the operator UI, is off. Set DW_WATERLINE_ENABLED=true and restart the Server to turn it on.";
    let page = matches!(*request.method(), Method::GET | Method::HEAD)
        && request.headers().get(header::ACCEPT).and_then(|accept| accept.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"));
    if page {
        (StatusCode::NOT_FOUND, format!("{MESSAGE}\n")).into_response()
    } else {
        refusal(StatusCode::NOT_FOUND, "waterline_disabled", MESSAGE)
    }
}

/// A UI page from a runtime given no UI. The binary never serves this: it
/// refuses to enable Waterline without one (`WaterlineUi::for_startup`).
fn no_ui() -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE,
        "Waterline is enabled, but this Server build has no UI. Its session and API routes are available.\n").into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response
}

fn iso(milliseconds: i64) -> Value {
    Utc.timestamp_millis_opt(milliseconds).single()
        .map_or(Value::Null, |time| json!(time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
}

const CONTROL_PLANE_VERSION_HEADER: &str = "x-durable-workflow-control-plane-version";

/// Whether `path` is `/api/workflows/{id}/runs/{run}/history/export`.
fn is_history_export(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    matches!(segments.as_slice(), ["", "api", "workflows", id, "runs", run, "history", "export"] if !id.is_empty() && !run.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect();
        move |name| pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
    }

    #[test]
    fn only_the_history_export_link_gets_the_control_plane_version() {
        assert!(is_history_export("/api/workflows/order-1/runs/01ABC/history/export"));
        for path in ["/api/workflows/order-1/runs/01ABC/history", "/api/workflows/order-1/runs//history/export",
            "/api/workflows/order-1/runs/01ABC/history/export/more", "/api/workflows//runs/01ABC/history/export",
            "/api/schedules/order-1/runs/01ABC/history/export"] {
            assert!(!is_history_export(path), "{path}");
        }
    }

    #[test]
    fn waterline_is_off_by_default_and_validates_every_setting() {
        assert_eq!(WaterlineSettings::from_lookup(lookup(&[])), Ok(None));
        assert_eq!(WaterlineSettings::from_lookup(lookup(&[("DW_WATERLINE_ENABLED", "false"), ("DW_WATERLINE_PATH", "bad")])), Ok(None));
        let enabled = WaterlineSettings::from_lookup(lookup(&[("DW_WATERLINE_ENABLED", "true")])).unwrap().unwrap();
        assert_eq!(enabled, WaterlineSettings { base_path: "/waterline".into(), cookie_secure: None,
            session_ttl_seconds: 28_800, session_idle_seconds: 1_800, environment: None });
        let custom = WaterlineSettings::from_lookup(lookup(&[("DW_WATERLINE_ENABLED", "1"), ("DW_WATERLINE_PATH", "/ops/ui"),
            ("DW_WATERLINE_COOKIE_SECURE", "false"), ("DW_WATERLINE_SESSION_TTL_SECONDS", "3600"),
            ("DW_WATERLINE_SESSION_IDLE_SECONDS", "600")])).unwrap().unwrap();
        assert_eq!(custom, WaterlineSettings { base_path: "/ops/ui".into(), cookie_secure: Some(false),
            session_ttl_seconds: 3_600, session_idle_seconds: 600, environment: None });
        // A short lifetime bounds the default idle timeout.
        let short = WaterlineSettings::from_lookup(lookup(&[("DW_WATERLINE_ENABLED", "true"),
            ("DW_WATERLINE_SESSION_TTL_SECONDS", "600")])).unwrap().unwrap();
        assert_eq!(short.session_idle_seconds, 600);
        for (name, value) in [
            ("DW_WATERLINE_ENABLED", "yes"),
            ("DW_WATERLINE_COOKIE_SECURE", "no"),
            ("DW_WATERLINE_SESSION_TTL_SECONDS", "86401"),
            ("DW_WATERLINE_SESSION_TTL_SECONDS", "299"),
            ("DW_WATERLINE_SESSION_TTL_SECONDS", "1h"),
            ("DW_WATERLINE_SESSION_IDLE_SECONDS", "59"),
            ("DW_WATERLINE_SESSION_IDLE_SECONDS", "28801"),
            ("DW_WATERLINE_ENV_COLOR", "red"),
        ] {
            let mut pairs = vec![("DW_WATERLINE_ENABLED", "true")];
            pairs.retain(|(key, _)| *key != name);
            pairs.push((name, value));
            let refusal = WaterlineSettings::from_lookup(lookup(&pairs)).unwrap_err();
            assert!(refusal.starts_with(name), "{refusal}");
            assert!(!refusal.contains(value) || value.len() < 4, "{refusal}");
        }
    }

    #[test]
    fn the_environment_badge_has_a_name_and_a_known_color() {
        let with = |pairs: &[(&str, &str)]| {
            let mut all = vec![("DW_WATERLINE_ENABLED", "true")];
            all.extend_from_slice(pairs);
            WaterlineSettings::from_lookup(lookup(&all)).map(|settings| settings.unwrap().environment)
        };
        assert_eq!(with(&[]), Ok(None));
        assert_eq!(with(&[("DW_WATERLINE_ENV_NAME", " production "), ("DW_WATERLINE_ENV_COLOR", "Red")]),
            Ok(Some(WaterlineEnvironment { name: "production".into(), color: "red".into() })));
        assert_eq!(with(&[("WATERLINE_ENV_NAME", "legacy"), ("WATERLINE_ENV_COLOR", "blue")]),
            Ok(Some(WaterlineEnvironment { name: "legacy".into(), color: "blue".into() })));
        assert_eq!(with(&[("WATERLINE_ENV_NAME", "legacy"), ("DW_WATERLINE_ENV_NAME", "staging")]),
            Ok(Some(WaterlineEnvironment { name: "staging".into(), color: "neutral".into() })));
        let long = "x".repeat(65);
        for pairs in [
            &[("DW_WATERLINE_ENV_NAME", "staging"), ("DW_WATERLINE_ENV_COLOR", "pink")][..],
            &[("DW_WATERLINE_ENV_COLOR", "red")][..],
            &[("DW_WATERLINE_ENV_NAME", "a\nb")][..],
            &[("DW_WATERLINE_ENV_NAME", long.as_str())][..],
        ] {
            assert!(with(pairs).is_err(), "{pairs:?}");
        }
    }

    #[test]
    fn the_base_path_is_absolute_and_never_shadows_the_api() {
        for path in ["/waterline", "/ops/waterline", "/w", "/ui-1.2_x~"] {
            assert_eq!(base_path_setting(path).as_deref(), Ok(path));
        }
        for path in ["", "/", "waterline", "/waterline/", "//x", "/a//b", "/./x", "/x/..", "/api", "/API/ui", "/metrics",
            "/with space", "/q?x", "/x#y", "/%2e"] {
            assert!(base_path_setting(path).is_err(), "{path}");
        }
        assert!(base_path_setting(&format!("/{}", "a".repeat(128))).is_err());
    }

    #[test]
    fn only_plain_http_on_a_loopback_host_is_a_page_on_this_machine() {
        for origin in ["http://localhost", "http://LOCALHOST:8080", "http://127.0.0.1:8080", "http://127.8.0.1", "http://[::1]:8080"] {
            assert!(on_this_machine(origin), "{origin}");
        }
        for origin in ["https://localhost", "localhost:8080", "http://10.0.0.5:8080", "http://localhost.example.com", "http://localhost@example.com",
            "http://example.com@localhost", "http://localhost/path", "http://[::2]", "http://", "null"] {
            assert!(!on_this_machine(origin), "{origin}");
        }
        let page = |headers: &[(&'static str, &str)]| {
            local_page(&headers.iter().map(|(name, value)| (header::HeaderName::from_static(name), HeaderValue::from_str(value).unwrap())).collect())
        };
        assert!(page(&[("host", "localhost:8080")]));
        assert!(page(&[("host", "server:8080"), ("x-dw-page-origin", "http://localhost")]), "a proxy on this machine");
        assert!(page(&[("host", "localhost"), ("origin", "null"), ("x-dw-page-origin", "http://localhost")]));
        for headers in [
            &[][..],
            &[("host", "waterline.example.com")],
            &[("host", "localhost:8080"), ("origin", "https://waterline.example.com")],
            &[("host", "localhost:8080"), ("x-dw-page-origin", "https://waterline.example.com")],
            &[("host", "localhost"), ("origin", "http://localhost"), ("x-dw-page-origin", "https://waterline.example.com")],
        ] {
            assert!(!page(headers), "{headers:?}");
        }
    }

    #[test]
    fn session_ids_are_random_and_only_issued_shapes_are_read() {
        let (first, second) = (new_session_id(), new_session_id());
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(&format!("other=1; {SECURE_COOKIE}={first}; {COOKIE}={second}")).unwrap());
        assert_eq!(session_cookie(&headers, SECURE_COOKIE), Ok(Some(first.clone())));
        assert_eq!(session_cookie(&headers, COOKIE), Ok(Some(second.clone())));
        headers.insert(header::COOKIE, HeaderValue::from_static("dw_waterline_session=short"));
        assert_eq!(session_cookie(&headers, COOKIE), Ok(None));
        // A second cookie of the same name, in one header or another, is
        // refused rather than guessed between.
        headers.insert(header::COOKIE, HeaderValue::from_str(&format!("{COOKIE}={first}; {COOKIE}={second}")).unwrap());
        assert_eq!(session_cookie(&headers, COOKIE), Err(()));
        headers.insert(header::COOKIE, HeaderValue::from_str(&format!("{COOKIE}={first}")).unwrap());
        headers.append(header::COOKIE, HeaderValue::from_str(&format!("{COOKIE}={first}")).unwrap());
        assert_eq!(session_cookie(&headers, COOKIE), Err(()));
        // The CSRF token is bound to the id and is not the id.
        assert_ne!(csrf_token(&first), csrf_token(&second));
        assert_ne!(csrf_token(&first), first);
        assert_eq!(csrf_token(&first), csrf_token(&first));
    }

    #[test]
    fn the_limiter_counts_attempts_per_window_and_never_resets_on_success() {
        let limiter = SignInLimiter::new(SIGN_IN_FAILURES);
        for _ in 0..SIGN_IN_FAILURES - 1 {
            limiter.record("192.0.2.1");
        }
        assert_eq!(limiter.retry_after("192.0.2.1"), None);
        limiter.record("192.0.2.1");
        assert!(limiter.retry_after("192.0.2.1").is_some_and(|seconds| seconds <= SIGN_IN_WINDOW.as_secs()));
        assert_eq!(limiter.retry_after("192.0.2.2"), None);
        // An old window ends; the next attempt starts a new one.
        let Some(expired) = Instant::now().checked_sub(SIGN_IN_WINDOW) else {
            return;
        };
        limiter.clients.lock().unwrap().get_mut("192.0.2.1").unwrap().0 = expired;
        assert_eq!(limiter.retry_after("192.0.2.1"), None);
        limiter.record("192.0.2.1");
        assert_eq!(limiter.clients.lock().unwrap()["192.0.2.1"].1, 1);
    }

    #[test]
    fn untracked_clients_past_the_cap_share_the_overflow_limit() {
        let limiter = SignInLimiter::new(2);
        {
            let mut clients = limiter.clients.lock().unwrap();
            for client in 0..SIGN_IN_CLIENTS {
                clients.insert(format!("client-{client}"), (Instant::now(), 0));
            }
        }
        limiter.record("198.51.100.1");
        assert_eq!(limiter.retry_after("198.51.100.1"), None);
        limiter.record("198.51.100.2");
        // Both landed in the shared entry, which now limits every untracked
        // client, but not a tracked one under its own limit.
        assert!(limiter.clients.lock().unwrap().get("198.51.100.1").is_none());
        assert!(limiter.retry_after("198.51.100.1").is_some());
        assert!(limiter.retry_after("203.0.113.9").is_some());
        assert_eq!(limiter.retry_after("client-7"), None);
    }

    #[tokio::test]
    async fn a_stalled_sign_in_body_times_out_and_closes_the_connection() {
        use futures_util::{StreamExt, stream};
        let stalled = stream::once(async { Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{")) })
            .chain(stream::pending());
        let started = Instant::now();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            read_sign_in_body(axum::body::Body::from_stream(stalled), Duration::from_millis(200)),
        )
        .await
        .expect("sign-in body timeout bounds the read")
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(response.headers().get(header::CONNECTION).unwrap(), "close");
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body["reason"], "request_body_timeout");
    }
}
