//! Worker answers without repeated server capabilities (opt-in).
//!
//! Every worker-plane JSON answer carries `server_capabilities` (PHP's
//! `WorkerProtocol::json`), and a completion that carries a poll carries a
//! second copy in its `answer`. The object is about 19 KB, so on a small
//! deployment it is most of a worker's response bytes. A worker that sends
//! `X-Durable-Workflow-Server-Capabilities-Digest` opts in:
//!
//! - the header names the digest of the capabilities the worker holds, or
//!   `none`;
//! - when it names the current digest, each copy of the current capabilities
//!   in the answer (top level, or one or two objects deep, as in a carried
//!   poll's `answer`) is replaced by the digest string;
//! - otherwise each copy is sent in full with a `digest` member added, which
//!   the worker keeps for its next request;
//! - every opted-in answer also has the current digest in the same header.
//!
//! A request without the header receives the full capability objects. The
//! digest is `sha256:` and the lowercase hex SHA-256 of the capabilities'
//! compact JSON. A copy that differs from the current capabilities is never
//! replaced.
use axum::{
    body::{Body, HttpBody as _},
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};

pub(super) const HEADER: &str = "x-durable-workflow-server-capabilities-digest";
const DIGEST_PREFIX: &str = "sha256:";
const DIGEST_BYTES: usize = DIGEST_PREFIX.len() + 64;
/// The largest answer that is rewritten; bigger ones pass through.
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Top level, a carried poll, and its `answer`.
const MAX_DEPTH: usize = 3;

/// Set by the worker guard after authentication and a successful reply:
/// the opt-in response projections this server offers its workers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Advertise {
    pub(super) activity_arguments: bool,
    pub(super) workflow_task_responses: bool,
}

impl Advertise {
    fn any(self) -> bool {
        self.activity_arguments || self.workflow_task_responses
    }

    /// Adds each advertised descriptor, always in the same order, so the
    /// advertised document has one text and one digest.
    pub(super) fn apply(self, capabilities: &mut Value) {
        if self.activity_arguments {
            super::avro_json_egress::advertise(capabilities);
        }
        if self.workflow_task_responses {
            super::avro_json_workflow_egress::advertise(capabilities);
        }
    }

    /// The worker capabilities with every advertised descriptor.
    pub(super) fn capabilities(self) -> Value {
        let mut capabilities = super::store::capabilities();
        self.apply(&mut capabilities);
        capabilities
    }
}

/// How much one capabilities copy can grow after a handler measured its
/// response: a digest miss adds one member to each copy.
pub(super) fn response_growth_per_copy(headers: &HeaderMap) -> usize {
    activity_poll_response_growth(headers)
}

pub(super) fn digest(text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    let mut digest = String::with_capacity(DIGEST_BYTES);
    digest.push_str(DIGEST_PREFIX);
    for byte in hash {
        digest.push_str(&format!("{byte:02x}"));
    }
    digest
}

fn held_digest(headers: &HeaderMap) -> Option<&str> {
    headers.get(HEADER).and_then(|value| value.to_str().ok()).map(str::trim)
}

/// An ordinary activity poll has one capabilities object. A digest miss
/// can add one member, so reserve that space in its uncompressed JSON budget.
pub(super) fn activity_poll_response_growth(headers: &HeaderMap) -> usize {
    held_digest(headers).map_or(0, |_| r#","digest":"""#.len() + DIGEST_BYTES)
}

pub(super) async fn elide(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let worker = path == "/api/worker" || path.starts_with("/api/worker/");
    let held = worker
        .then(|| held_digest(request.headers()).map(str::to_owned))
        .flatten();
    let response = next.run(request).await;
    let advertise = if worker { response.extensions().get::<Advertise>().copied().unwrap_or_default() } else { Advertise::default() };
    if held.is_some() || advertise.any() {
        rewrite(response, held.as_deref(), advertise).await
    } else {
        response
    }
}

/// The compact JSON text of the worker capabilities, as a handler's answer
/// serializes them, and the digest of the advertised document.
#[derive(Debug)]
struct Rendered {
    /// `store::capabilities()`.
    base: String,
    /// With every advertised descriptor, when any is advertised.
    advertised: Option<String>,
    digest: String,
}

impl Rendered {
    fn current(&self) -> &str {
        self.advertised.as_deref().unwrap_or(&self.base)
    }
}

/// The rendered capabilities for this request. Rendering them (a deep clone,
/// about 19 KB of JSON and a SHA-256) once per answer cost more than the
/// rest of this layer, so they are cached (#1877).
fn rendered(advertise: Advertise) -> std::sync::Arc<Rendered> {
    rendered_for(super::payload_discovery::transport_manifest(), advertise)
}

/// The cache is keyed by the external payload transport manifest, the only
/// member `store::capabilities()` reads from configuration on each call, and
/// holds one entry per set of advertised projections. A different manifest
/// replaces every entry, so a cached text and digest never outlive the
/// capabilities they describe.
fn rendered_for(transport: Value, advertise: Advertise) -> std::sync::Arc<Rendered> {
    type Entries = [Option<std::sync::Arc<Rendered>>; 4];
    static CACHE: std::sync::Mutex<Option<(Value, Entries)>> = std::sync::Mutex::new(None);
    let slot = usize::from(advertise.activity_arguments) | (usize::from(advertise.workflow_task_responses) << 1);
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.as_ref().is_none_or(|(cached, _)| *cached != transport) {
        *cache = Some((transport, Entries::default()));
    }
    let (cached, entries) = cache.as_mut().expect("the cache was just filled");
    entries[slot]
        .get_or_insert_with(|| {
            let mut capabilities = super::store::capabilities_with(cached.clone());
            let base = capabilities.to_string();
            let advertised = advertise.any().then(|| {
                advertise.apply(&mut capabilities);
                capabilities.to_string()
            });
            let digest = digest(advertised.as_deref().unwrap_or(&base));
            std::sync::Arc::new(Rendered { base, advertised, digest })
        })
        .clone()
}

async fn rewrite(response: Response, held: Option<&str>, advertise: Advertise) -> Response {
    let rendered = rendered(advertise);
    let base = rendered.base.as_str();
    let current = rendered.current();
    let current_digest = held.map(|_| rendered.digest.as_str());
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    let size = response.body().size_hint().exact();
    let (mut parts, body) = response.into_parts();
    if let Some(value) = current_digest.and_then(|digest| HeaderValue::from_str(digest).ok()) {
        parts.headers.insert(HEADER, value);
    }
    if !json || parts.headers.contains_key(header::CONTENT_ENCODING) || !size.is_some_and(|size| size <= MAX_BYTES) {
        return Response::from_parts(parts, body);
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BYTES as usize).await else {
        // An exact-sized in-memory body cannot fail to collect.
        return Response::from_parts(parts, Body::empty());
    };
    let replacement = match current_digest {
        Some(digest) if held == Some(digest) => json!(digest).to_string(),
        Some(digest) => {
            // `{...}` plus the digest member before the closing brace.
            let mut tagged = current[..current.len() - 1].to_owned();
            if tagged.len() > 1 {
                tagged.push(',');
            }
            tagged.push_str(&format!("\"digest\":{}}}", json!(digest)));
            tagged
        }
        None => current.to_owned(),
    };
    let rewritten = std::str::from_utf8(&bytes).ok().and_then(|text| {
        if advertise.any() {
            replace_advertised(text, base, current, &replacement, advertise)
        } else {
            replace(text, current, &replacement, 1)
        }
    });
    match rewritten {
        Some(rewritten) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(rewritten))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// The object with each `server_capabilities` member whose raw value is
/// `current` replaced, or `None` when nothing changed or it is not an object.
/// Members are rewritten from their raw text, so only whitespace between
/// them changes.
fn replace(text: &str, current: &str, replacement: &str, depth: usize) -> Option<String> {
    edit_members(text, |key, raw| {
        if key == "server_capabilities" && raw == current {
            Some(replacement.to_owned())
        } else if depth < MAX_DEPTH {
            replace(raw, current, replacement, depth + 1)
        } else {
            None
        }
    })
}

/// Advertise only in the worker envelope and the two carry-answer envelopes.
/// Preserve distinct negotiated objects in full even if the common digest matches.
fn replace_advertised(text: &str, base: &str, current: &str, replacement: &str, advertise: Advertise) -> Option<String> {
    let capabilities = |name: &str, raw: &str| {
        if name != "server_capabilities" {
            return None;
        }
        if raw == base || raw == current {
            return (raw != replacement).then(|| replacement.to_owned());
        }
        let mut distinct: Value = serde_json::from_str(raw).ok()?;
        distinct.as_object()?;
        advertise.apply(&mut distinct);
        Some(distinct.to_string())
    };
    edit_members(text, |name, raw| match name {
        "activity_poll" | "workflow_poll" => edit_members(raw, |name, raw| {
            if name == "answer" {
                edit_members(raw, capabilities)
            } else {
                None
            }
        }),
        _ => capabilities(name, raw),
    })
}

fn edit_members(text: &str, edit: impl Fn(&str, &str) -> Option<String>) -> Option<String> {
    if !text.trim_start().starts_with('{') {
        return None;
    }
    let super::http::ObjectMembers(members) = serde_json::from_str(text).ok()?;
    let mut changed = false;
    let rendered: Vec<String> = members
        .iter()
        .map(|(key, raw): &(String, &RawValue)| {
            let raw = raw.get();
            let value = if let Some(value) = edit(key, raw) {
                changed = true;
                value
            } else {
                raw.to_owned()
            };
            format!("{}:{value}", json!(key))
        })
        .collect();
    changed.then(|| format!("{{{}}}", rendered.join(",")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, middleware, routing::post};
    use serde_json::Value;
    use tower::ServiceExt as _;

    fn caps() -> Value {
        super::super::store::capabilities()
    }

    #[test]
    fn the_cached_digest_changes_exactly_when_the_capabilities_change() {
        let transport = super::super::payload_discovery::transport_manifest();
        let plain = Advertise::default();
        let first = rendered_for(transport.clone(), plain);
        assert_eq!(first.base, caps().to_string(), "the text a handler's answer carries");
        assert_eq!(first.advertised, None);
        assert_eq!(first.digest, digest(&first.base));
        // Unchanged capabilities: rendered once, the same digest every time.
        assert!(std::sync::Arc::ptr_eq(&first, &rendered_for(transport.clone(), plain)));

        // Another transport manifest is other capabilities: another digest.
        let mut changed = transport.clone();
        changed["upload"]["completion_context"]["max_bytes_per_lease"] = json!(1);
        let moved = rendered_for(changed.clone(), plain);
        assert_eq!(moved.base, super::super::store::capabilities_with(changed).to_string());
        assert_ne!(moved.base, first.base);
        assert_eq!(moved.digest, digest(&moved.base));
        assert_ne!(moved.digest, first.digest);
        // And back: the digest depends on the capabilities alone.
        let back = rendered_for(transport.clone(), plain);
        assert_eq!((&back.base, &back.digest), (&first.base, &first.digest));

        // Each advertised set has its own document and digest over one base.
        for advertise in [
            Advertise { activity_arguments: true, workflow_task_responses: false },
            Advertise { activity_arguments: false, workflow_task_responses: true },
            Advertise { activity_arguments: true, workflow_task_responses: true },
        ] {
            let projected = rendered_for(transport.clone(), advertise);
            assert_eq!(projected.base, first.base);
            let document = advertise.capabilities().to_string();
            assert_eq!(projected.advertised.as_deref(), Some(document.as_str()));
            assert_eq!(projected.digest, digest(&document));
            assert_ne!(projected.digest, first.digest);
        }
    }

    #[test]
    fn the_advertised_snapshot_rewrites_protocol_slots_only() {
        let base = caps();
        let mut current = base.clone();
        super::super::avro_json_egress::advertise(&mut current);
        let current_digest = digest(&current.to_string());
        let embedded = json!({"server_capabilities":base,"long":9007199254740993_i64});
        let reply = json!({"server_capabilities":base,
            "activity_poll":{"answer":{"server_capabilities":base,"task":{"arguments":embedded}}},
            "workflow_poll":{"answer":{"server_capabilities":current}},
            "other":{"answer":{"server_capabilities":base}}});
        let projected = replace_advertised(
            &reply.to_string(), &base.to_string(), &current.to_string(), &json!(current_digest).to_string(),
            Advertise { activity_arguments: true, workflow_task_responses: false },
        ).unwrap();
        let projected: Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(projected["server_capabilities"], current_digest);
        assert_eq!(projected["activity_poll"]["answer"]["server_capabilities"], current_digest);
        assert_eq!(projected["workflow_poll"]["answer"]["server_capabilities"], current_digest);
        assert_eq!(projected["activity_poll"]["answer"]["task"]["arguments"], embedded);
        assert_eq!(projected["other"], reply["other"]);
    }

    fn app() -> Router {
        let carried = || async {
            axum::Json(json!({"outcome": "completed", "server_capabilities": caps(),
                "activity_poll": {"leased": true, "answer": {"task": {"id": 1}, "poll_status": "leased", "server_capabilities": caps()}},
                "protocol_version": "1.20"}))
        };
        Router::new()
            .route("/api/worker/activity-tasks/poll", post(|| async { axum::Json(json!({"task": null, "server_capabilities": caps()})) }))
            .route("/api/worker/workflow-tasks/t/complete", post(carried))
            .route("/api/worker/other", post(|| async { axum::Json(json!({"server_capabilities": {"different": true}})) }))
            .route("/api/workflows", post(|| async { axum::Json(json!({"server_capabilities": caps()})) }))
            .layer(middleware::from_fn(elide))
    }

    async fn call(path: &str, held: Option<&str>) -> (Option<String>, Value, Vec<u8>) {
        let mut request = axum::http::Request::builder().method("POST").uri(path);
        if let Some(held) = held {
            request = request.header(HEADER, held);
        }
        let response = app().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let header = response.headers().get(HEADER).map(|value| value.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec();
        (header, serde_json::from_slice(&bytes).unwrap(), bytes)
    }

    #[tokio::test]
    async fn answers_without_the_header_are_unchanged() {
        for path in ["/api/worker/activity-tasks/poll", "/api/worker/workflow-tasks/t/complete"] {
            let (header, body, _) = call(path, None).await;
            assert_eq!(header, None);
            assert_eq!(body["server_capabilities"], caps());
        }
        let (_, body, _) = call("/api/worker/workflow-tasks/t/complete", None).await;
        assert_eq!(body["activity_poll"]["answer"]["server_capabilities"], caps());
    }

    #[tokio::test]
    async fn a_worker_without_the_digest_gets_tagged_capabilities() {
        let current = digest(&caps().to_string());
        for held in ["none", "sha256:0000"] {
            let (header, body, _) = call("/api/worker/workflow-tasks/t/complete", Some(held)).await;
            assert_eq!(header.as_deref(), Some(current.as_str()));
            let mut tagged = caps();
            tagged["digest"] = json!(current);
            assert_eq!(body["server_capabilities"], tagged);
            assert_eq!(body["activity_poll"]["answer"]["server_capabilities"], tagged);
            // The digest covers the capabilities without the digest member.
            let mut untagged = body["server_capabilities"].clone();
            untagged.as_object_mut().unwrap().remove("digest");
            assert_eq!(digest(&untagged.to_string()), current);
        }
    }

    #[tokio::test]
    async fn a_worker_with_the_current_digest_gets_the_digest_in_place_of_each_copy() {
        let current = digest(&caps().to_string());
        let (header, body, bytes) = call("/api/worker/workflow-tasks/t/complete", Some(&current)).await;
        assert_eq!(header.as_deref(), Some(current.as_str()));
        assert_eq!(body["server_capabilities"], json!(current));
        assert_eq!(body["activity_poll"]["answer"]["server_capabilities"], json!(current));
        assert_eq!(body["activity_poll"]["answer"]["task"], json!({"id": 1}));
        assert_eq!(body["outcome"], json!("completed"));
        assert!(bytes.len() < 1024, "{}", bytes.len());
        let (_, poll, _) = call("/api/worker/activity-tasks/poll", Some(&current)).await;
        assert_eq!(poll, json!({"task": null, "server_capabilities": current}));
    }

    #[tokio::test]
    async fn other_values_and_the_control_plane_are_never_replaced() {
        let current = digest(&caps().to_string());
        let (_, body, _) = call("/api/worker/other", Some(&current)).await;
        assert_eq!(body["server_capabilities"], json!({"different": true}));
        let (header, body, _) = call("/api/workflows", Some(&current)).await;
        assert_eq!(header, None);
        assert_eq!(body["server_capabilities"], caps());
    }
}
