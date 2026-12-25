//! Published PHP Server's `EnforcePayloadLimits`, which runs before every
//! other middleware, authentication included: a body over the payload limit,
//! a body without a JSON media type and a body that is not valid JSON are each
//! refused with PHP's JSON error, in the worker or control-plane envelope.
//! The external payload upload keeps its own transport rules.
use axum::{
    body::{Body, BodyDataStream},
    extract::Request,
    http::{Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use serde::{Deserialize, Deserializer, de::{MapAccess, SeqAccess, Visitor}};
use serde_json::{Value, json};
use futures_util::{StreamExt, stream};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How many payloads' worth of bytes one completion that carries workflow
/// commands may send (Server #1136, .github#228). Each command's arguments
/// still meet the payload limit inside the completion; this bounds only the
/// request as a whole, so a fan-out whose commands are each within the limits
/// is not refused as one oversized body.
const COMPLETION_PAYLOADS: usize = 16;
// Refusals must let ordinary clients finish their current upload before the
// HTTP/1 connection closes. Bound both discarded traffic and slow senders.
const REFUSAL_DRAIN_BYTES: usize = 64 * 1024 * 1024;
const REFUSAL_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a request body may take to arrive in full
/// (`DW_HTTP_BODY_READ_TIMEOUT_SECONDS`, default 60). Admission reads every
/// body before authentication, so a client that sends one slowly must not
/// hold its connection and buffer open indefinitely. External payload uploads
/// keep their own transfer deadline.
pub(crate) fn body_read_timeout() -> Duration {
    Duration::from_secs(crate::settings::integer("DW_HTTP_BODY_READ_TIMEOUT_SECONDS").map_or(60, i64::unsigned_abs))
}

/// A request that completes a workflow task with commands.
fn carries_commands(method: &Method, path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    *method == Method::POST
        && matches!(parts.as_slice(), ["", "api", "worker", "workflow-tasks", task, "complete"] if !task.is_empty())
        || *method == Method::POST
            && matches!(parts.as_slice(), ["", "api", "worker", "activity-tasks", task, "continuation", "complete"] if !task.is_empty())
}

/// `server.limits.max_payload_bytes`.
pub(super) fn max_payload_bytes() -> usize {
    crate::settings::integer("DW_MAX_PAYLOAD_BYTES").and_then(|bytes| usize::try_from(bytes).ok()).unwrap_or(2 * 1024 * 1024)
}

pub(super) fn max_completion_bytes() -> usize {
    max_payload_bytes().saturating_mul(COMPLETION_PAYLOADS)
}

/// The connected MySQL-family server's `max_allowed_packet`, read when the
/// runtime opens (Server #1234); zero when unknown or not MySQL-family.
static DATABASE_PACKET_BYTES: AtomicU64 = AtomicU64::new(0);
/// MySQL and MariaDB refusals of a statement or value over
/// `max_allowed_packet`: `ER_NET_PACKET_TOO_LARGE` and
/// `ER_WARN_ALLOWED_PACKET_OVERFLOWED`.
const PACKET_ERRORS: [u32; 2] = [1153, 1301];

/// The largest value native writes in one row for an admitted request is one
/// payload: workflow-task completion receipts keep a digest, and each command
/// argument is written in its own rows. A history event can carry an argument
/// beside its metadata, so require headroom of several payloads.
fn packet_headroom_bytes() -> u64 {
    (max_payload_bytes() as u64).saturating_mul(4)
}

/// The packet limit recorded when the runtime opened, or zero.
#[cfg(test)]
pub(super) fn database_packet_bytes() -> u64 {
    DATABASE_PACKET_BYTES.load(Ordering::Relaxed)
}

/// Record the connected server's `max_allowed_packet` and say, once at
/// startup, whether it holds the configured payload limit with headroom.
pub(super) fn record_database_packet(bytes: u64) {
    DATABASE_PACKET_BYTES.store(bytes, Ordering::Relaxed);
    let required = packet_headroom_bytes();
    let event = if bytes >= required { "database_packet_limit" } else { "database_packet_limit_below_payload_headroom" };
    eprintln!("{}", json!({"event": event, "max_allowed_packet": bytes, "max_payload_bytes": max_payload_bytes(),
        "max_workflow_task_completion_bytes": max_completion_bytes(), "recommended_min_max_allowed_packet": required}));
}

/// A MySQL-family packet refusal while applying a request is a fact about
/// the request's size against the database's configuration, not a passing
/// outage: retrying the same request can never succeed. Answer with a typed,
/// non-retryable `413` instead of `503 storage_unavailable`. A server that
/// drops the connection before its error arrives surfaces as an I/O error,
/// which stays a storage failure; the startup headroom check covers that.
pub(super) fn packet_refusal(error: super::RuntimeError) -> super::RuntimeError {
    let number = match &error {
        super::RuntimeError::Database(sqlx::Error::Database(database)) => database
            .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
            .map(|mysql| u32::from(mysql.number())),
        _ => None,
    };
    let Some(number) = number.filter(|number| PACKET_ERRORS.contains(number)) else { return error };
    let packet = DATABASE_PACKET_BYTES.load(Ordering::Relaxed);
    eprintln!("{}", json!({"event": "runtime_database_packet_refusal", "driver_error_number": number,
        "max_allowed_packet": (packet > 0).then_some(packet)}));
    super::RuntimeError::Protocol {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        response: json!({"reason": "payload_too_large", "limit_kind": "database_max_allowed_packet",
            "limit": (packet > 0).then_some(packet),
            "message": "The request needs a database write larger than the database's max_allowed_packet. Raise max_allowed_packet or offload large payloads."}),
    }
}

async fn oversized_response(response: Response, mut incoming: BodyDataStream) -> Response {
    let (mut parts, body) = response.into_parts();
    parts.headers.insert(header::CONNECTION, axum::http::HeaderValue::from_static("close"));
    // The capabilities layer writes slots only in an exact-sized body, and
    // this one streams, so write the worker refusal's slots here.
    let body = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) => Body::from(super::capabilities_digest::write_all_slots(text)),
            Err(_) => Body::from(bytes),
        },
        Err(_) => Body::empty(),
    };
    let response_stream = stream::once(async move {
        let drain = async {
            let mut consumed = 0_usize;
            while let Some(Ok(chunk)) = incoming.next().await {
                consumed = consumed.saturating_add(chunk.len());
                if consumed >= REFUSAL_DRAIN_BYTES {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(REFUSAL_DRAIN_TIMEOUT, drain).await;
        // Keep the request body alive until the discard finishes. Dropping
        // it with bytes in flight makes Hyper close its read side and can
        // turn the typed 413 into a client write/read transport failure.
        body.into_data_stream()
    }).flatten();
    Response::from_parts(parts, Body::from_stream(response_stream))
}

pub(super) async fn enforce(request: Request, next: Next) -> Response {
    enforce_within(request, next, body_read_timeout()).await
}

async fn enforce_within(request: Request, next: Next, read_timeout: Duration) -> Response {
    let path = request.uri().path().to_owned();
    if request.method() == Method::POST && path == "/api/external-payloads/v1" {
        return next.run(request).await;
    }
    let completion = carries_commands(request.method(), &path);
    let max = if completion { max_completion_bytes() } else { max_payload_bytes() };
    let worker = path == "/api/worker" || path.starts_with("/api/worker/");
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let (parts, body) = request.into_parts();
    let mut incoming = body.into_data_stream();
    let refuse = |status: StatusCode, body: Value| {
        let parts = parts.clone();
        async move { super::http::admission_error(Request::from_parts(parts, Body::empty()), worker, status, body).await }
    };
    let too_large = || {
        let mut body = json!({"message": format!("Request payload exceeds the maximum allowed size of {max} bytes."),
            "reason": "payload_too_large", "limit": max});
        if completion {
            body["limit_kind"] = json!("workflow_task_completion_bytes");
            body["message"] = json!(format!(
                "Workflow task completion exceeds the maximum allowed size of {max} bytes. Each command's arguments may be up to {} bytes; offload larger payloads or split the work across workflow tasks.",
                max_payload_bytes()));
        }
        body
    };
    if declared.is_some_and(|declared| declared > max as u64) {
        return oversized_response(refuse(StatusCode::PAYLOAD_TOO_LARGE, too_large()).await, incoming).await;
    }
    let mut bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + read_timeout;
    loop {
        let Ok(next_chunk) = tokio::time::timeout_at(deadline, incoming.next()).await else {
            drop(bytes);
            let mut response = refuse(StatusCode::REQUEST_TIMEOUT, json!({
                "message": format!("The request body did not arrive within {} seconds.", read_timeout.as_secs()),
                "reason": "request_body_timeout", "timeout_seconds": read_timeout.as_secs()})).await;
            response.headers_mut().insert(header::CONNECTION, axum::http::HeaderValue::from_static("close"));
            return response;
        };
        let Some(chunk) = next_chunk else { break };
        let Ok(chunk) = chunk else {
            return oversized_response(refuse(StatusCode::PAYLOAD_TOO_LARGE, too_large()).await, incoming).await;
        };
        if chunk.len() > max.saturating_sub(bytes.len()) {
            drop(bytes);
            return oversized_response(refuse(StatusCode::PAYLOAD_TOO_LARGE, too_large()).await, incoming).await;
        }
        bytes.extend_from_slice(&chunk);
    }
    let has_body = !bytes.is_empty() || declared.is_some_and(|declared| declared > 0);
    if matches!(parts.method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) && has_body {
        if !json_media_type(parts.headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok())) {
            return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, json!({"message": "Request bodies must use a JSON media type.",
                "reason": "unsupported_media_type", "accepted_content_types": ["application/json", "application/*+json"]})).await;
        }
        if let Some(error) = json_error(&bytes) {
            return refuse(StatusCode::BAD_REQUEST, json!({"message": "Request bodies must contain valid JSON.",
                "reason": "malformed_json", "json_error": error})).await;
        }
    }
    let named = if super::nul_characters::in_uri(&parts.uri) {
        Err(vec!["path".to_owned()])
    } else if super::nul_characters::possible(&bytes) || worker && super::report_limits::possible(&bytes) {
        super::json_body::from_slice(&bytes).map_or(Ok(None), |body| super::nul_characters::settle(body, worker))
    } else {
        Ok(None)
    };
    match named {
        // Writing the body again would drop a repeated member, which the handler
        // may have to refuse.
        Ok(Some(_)) if super::repeated_members::has_duplicate_member(&bytes) => {
            let error = super::validation::invalid("body", "A request with a NUL character or a text that is too long must not repeat a member.");
            if let super::RuntimeError::Protocol { status, response } = error {
                return refuse(status, response).await;
            }
        }
        Ok(Some(cleaned)) => bytes = cleaned,
        Ok(None) => {}
        Err(fields) => {
            let errors = fields.into_iter().map(|field| {
                let message = format!("The {field} field must not contain a NUL character.");
                (field, vec![message])
            }).collect();
            if let Some(super::RuntimeError::Protocol { status, response }) = super::validation::failure(errors) {
                return refuse(status, response).await;
            }
        }
    }
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

/// `usesJsonMediaType`: `application/json` or any `+json` type.
fn json_media_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type.filter(|value| !value.trim().is_empty()) else {
        return false;
    };
    let media = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    media == "application/json" || media.ends_with("+json")
}

/// PHP's `json_last_error_msg()` after `json_decode` of the body, or `None`
/// for valid JSON. PHP's default depth, 512, admits 511 levels of nesting.
fn json_error(bytes: &[u8]) -> Option<&'static str> {
    let message = super::json_body::from_slice::<DiscardJson>(bytes).err()?.to_string();
    Some(if message.contains("recursion limit exceeded") {
        "Maximum stack depth exceeded"
    } else if message.contains("control character") {
        "Control character error, possibly incorrectly encoded"
    } else if message.contains("surrogate") || message.contains("unexpected end of hex escape") {
        "Single unpaired UTF-16 surrogate in unicode escape"
    } else if message.contains("invalid unicode code point") {
        "Malformed UTF-8 characters, possibly incorrectly encoded"
    } else {
        "Syntax error"
    })
}

/// Validate every token, including string escapes and UTF-8, without
/// collecting arrays, objects, or their contents into a value tree.
struct DiscardJson;

impl<'de> Deserialize<'de> for DiscardJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for DiscardJson {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self, E> { Ok(self) }
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> { Ok(self) }
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> { Ok(self) }
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> { Ok(self) }
    fn visit_str<E>(self, _: &str) -> Result<Self, E> { Ok(self) }
    fn visit_unit<E>(self) -> Result<Self, E> { Ok(self) }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self, A::Error> {
        while sequence.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<Self, Self>()?.is_some() {}
        Ok(self)
    }
}

/// The deepest array or object nesting, outside strings.
pub(super) fn depth(bytes: &[u8]) -> usize {
    let (mut current, mut deepest, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for &byte in bytes {
        if in_string {
            match (escaped, byte) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                current += 1;
                deepest = deepest.max(current);
            }
            b']' | b'}' => current = current.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_php_s_json_failures() {
        assert_eq!(json_error(br#"{"a":1}"#), None);
        assert_eq!(json_error(b"\"text\""), None);
        assert_eq!(json_error(br#"{"\u0061":[null,true,false,-1,0,1.25,{"key":"text"}]}"#), None);
        assert_eq!(json_error(br#"{"a":"#), Some("Syntax error"));
        assert_eq!(json_error(b"   "), Some("Syntax error"));
        assert_eq!(json_error(br#"{"a":1} false"#), Some("Syntax error"));
        assert_eq!(json_error(br#"{"\q":1}"#), Some("Syntax error"));
        assert_eq!(json_error(b"{\"a\":\"\x01\"}"), Some("Control character error, possibly incorrectly encoded"));
        assert_eq!(json_error(br#"{"a":"\ud800"}"#), Some("Single unpaired UTF-16 surrogate in unicode escape"));
        assert_eq!(json_error(br#"{"a":"\udc00"}"#), Some("Single unpaired UTF-16 surrogate in unicode escape"));
        assert_eq!(json_error(br#"{"a":"\ud83d\ude00"}"#), None);
        assert_eq!(json_error(b"{\"a\":\"\xff\"}"), Some("Malformed UTF-8 characters, possibly incorrectly encoded"));
        // PHP accepts nesting serde_json's default limit refuses.
        let nested = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels)).into_bytes();
        assert_eq!(json_error(&nested(200)), None);
        // PHP's default depth, 512, admits 511 levels and refuses 512.
        assert_eq!(json_error(&nested(511)), None);
        assert_eq!(json_error(&nested(512)), Some("Maximum stack depth exceeded"));
        assert_eq!(json_error(&nested(600)), Some("Maximum stack depth exceeded"));
    }

    #[tokio::test]
    async fn a_body_that_does_not_arrive_in_time_is_refused_and_closes_the_connection() {
        use axum::{Router, body::Body, middleware, routing::post};
        use tower::ServiceExt;
        let app = Router::new().route("/api/namespaces", post(|| async { "admitted" })).layer(middleware::from_fn(
            |request: Request, next: Next| enforce_within(request, next, Duration::from_millis(200)),
        ));
        // One byte, then nothing: the sender never finishes its body.
        let stalled = stream::once(async { Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{")) })
            .chain(stream::pending());
        let request = Request::builder().method(Method::POST).uri("/api/namespaces")
            .header(header::CONTENT_TYPE, "application/json").header(header::CONTENT_LENGTH, "64")
            .body(Body::from_stream(stalled)).unwrap();
        let started = std::time::Instant::now();
        let response = tokio::time::timeout(Duration::from_secs(5), app.clone().oneshot(request)).await
            .expect("the deadline bounds the read").unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(response.headers().get(header::CONNECTION).unwrap(), "close");
        let body: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body["reason"], "request_body_timeout", "{body}");

        // A body that arrives within the deadline is admitted as before.
        let request = Request::builder().method(Method::POST).uri("/api/namespaces")
            .header(header::CONTENT_TYPE, "application/json").body(Body::from("{}")).unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn body_read_timeout_defaults_to_a_minute() {
        if crate::settings::integer("DW_HTTP_BODY_READ_TIMEOUT_SECONDS").is_none() {
            assert_eq!(body_read_timeout(), Duration::from_secs(60));
        }
    }

    #[test]
    fn media_types_follow_php() {
        assert!(json_media_type(Some("application/json")));
        assert!(json_media_type(Some("Application/JSON; charset=utf-8")));
        assert!(json_media_type(Some("application/vnd.api+json")));
        assert!(!json_media_type(Some("text/plain")));
        assert!(!json_media_type(None));
    }
}
