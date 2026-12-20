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
//!
//! Handlers do not build the object (#1916). A handler puts a slot where the
//! object goes: a short string, unguessable outside this process, that names
//! the document it stands for. This layer writes that document's compact
//! text, rendered once per configuration, in the slot's place, or the digest
//! or the tagged copy where a worker opted in. Every answer's bytes are the
//! bytes it had when the handler built the object.
use axum::{
    body::{Body, HttpBody as _},
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use serde::{Serialize, Serializer, ser::{SerializeMap as _, SerializeSeq as _}};
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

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

    fn index(self) -> usize {
        usize::from(self.activity_arguments) | (usize::from(self.workflow_task_responses) << 1)
    }

    fn of_index(index: usize) -> Self {
        Self { activity_arguments: index & 1 != 0, workflow_task_responses: index & 2 != 0 }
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

    /// The digest of [`Self::capabilities`]: the value an opted-in worker
    /// holds, and the digest a digest string in its answers names. `GET
    /// /api/cluster/info` publishes it beside the object (#2017).
    pub(super) fn digest(self) -> String {
        rendered(self).digest.clone()
    }

    /// What a worker answer's `server_capabilities` holds until this layer
    /// writes it: the slot for [`Self::capabilities`] (#1916).
    pub(super) fn slot(self) -> Value {
        #[cfg(debug_assertions)]
        if INLINE.load(std::sync::atomic::Ordering::SeqCst) {
            return self.capabilities();
        }
        Value::String(slots().text[self.index()].clone())
    }
}

/// Debug builds only: handlers build the object again, as before #1916, so
/// a test can compare those answers with the slotted ones.
#[cfg(debug_assertions)]
static INLINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(debug_assertions)]
pub(super) fn set_inline(inline: bool) {
    INLINE.store(inline, std::sync::atomic::Ordering::SeqCst);
}

/// The JSON text every slot starts with, whichever process made it.
const SLOT_JSON_START: &str = "\"\\u0000server_capabilities:";
const SLOT_TEXT_START: &str = "\u{0}server_capabilities:";
/// A nonce is 16 random bytes in lowercase hex.
const NONCE_LEN: usize = 32;
/// `"\u0000server_capabilities:`, the nonce, `:`, the index and `"`.
const SLOT_JSON_LEN: usize = SLOT_JSON_START.len() + NONCE_LEN + 3;
/// The member every slot a handler makes is the value of.
const MEMBER: &str = "\"server_capabilities\":";

/// This process's four slots, one per set of advertised projections. A slot
/// is `\0server_capabilities:`, a random per-process nonce, `:` and the
/// index, so no payload can spell one.
struct Slots {
    nonce: String,
    text: [String; 4],
}

impl Slots {
    fn new() -> Self {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).expect("the operating system's random source");
        let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let text = std::array::from_fn(|index| format!("{SLOT_TEXT_START}{nonce}:{index}"));
        Self { nonce, text }
    }
}

static SLOTS: RwLock<Option<Arc<Slots>>> = RwLock::new(None);

fn slots() -> Arc<Slots> {
    if let Some(slots) = SLOTS.read().unwrap_or_else(PoisonError::into_inner).as_ref() {
        return slots.clone();
    }
    SLOTS.write().unwrap_or_else(PoisonError::into_inner).get_or_insert_with(|| Arc::new(Slots::new())).clone()
}

/// Debug builds only: a new nonce, as a restarted process has. Every slot
/// made before is then an earlier process's.
#[cfg(debug_assertions)]
pub(super) fn restart_nonce() {
    *SLOTS.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(Slots::new()));
}

/// The nonce and index after a slot's start, as `nonce:index` and the rest.
fn nonce_and_index(rest: &str) -> Option<(&str, Advertise, &str)> {
    let (nonce, rest) = rest.split_at_checked(NONCE_LEN)?;
    if !nonce.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    match rest.as_bytes() {
        [b':', index @ b'0'..=b'3', ..] => Some((nonce, Advertise::of_index(usize::from(index - b'0')), &rest[2..])),
        _ => None,
    }
}

/// The nonce and projections of a slot's JSON text, made by any process.
fn parse_slot_json(raw: &str) -> Option<(&str, Advertise)> {
    match nonce_and_index(raw.strip_prefix(SLOT_JSON_START)?)? {
        (nonce, advertise, "\"") => Some((nonce, advertise)),
        _ => None,
    }
}

/// The projections a slot stands for, when `text` is one: this process's
/// anywhere, an earlier process's only as a `server_capabilities` member.
fn slot_text(text: &str, member: bool) -> Option<Advertise> {
    match nonce_and_index(text.strip_prefix(SLOT_TEXT_START)?)? {
        (nonce, advertise, "") if member || nonce == slots().nonce => Some(advertise),
        _ => None,
    }
}

/// The projections a slot stands for, when `raw`, the raw value of a
/// `server_capabilities` member, is a slot from any process.
fn slot_json(raw: &str) -> Option<Advertise> {
    parse_slot_json(raw).map(|(_, advertise)| advertise)
}

/// Every slot in `text`: where it starts and ends, and what it stands for.
/// One byte search for the start every slot shares finds them. This
/// process's slots are written wherever they are. A slot with another nonce
/// was made by an earlier process and stored somewhere this answer replays:
/// it is written from its index, as the current text of the document it
/// names, wherever it is the value of a `server_capabilities` member (the
/// only place a handler puts one). Elsewhere it is not a slot: such a string
/// can only be a payload's.
fn slots_in(text: &str) -> Vec<(usize, usize, Advertise)> {
    let own = slots();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(SLOT_JSON_START) {
        let start = from + at;
        let end = start + SLOT_JSON_LEN;
        let slot = text.get(start..end).and_then(parse_slot_json)
            .filter(|(nonce, _)| *nonce == own.nonce || text[..start].ends_with(MEMBER));
        match slot {
            Some((_, advertise)) => {
                found.push((start, end, advertise));
                from = end;
            }
            None => from = start + SLOT_JSON_START.len(),
        }
    }
    found
}

/// Debug builds: a document about to be stored holds no slot. A slot is
/// only ever written into an answer.
#[cfg(debug_assertions)]
pub(super) fn debug_assert_unslotted(text: &str) {
    debug_assert!(!text.contains(SLOT_JSON_START), "a capabilities slot left its answer: {text}");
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
    rewrite(response, held.as_deref(), advertise).await
}

/// The compact JSON text of the worker capabilities, as a handler's answer
/// serializes them, and the digest of the advertised document.
#[derive(Debug)]
struct Rendered {
    /// `store::capabilities()`.
    base: Box<RawValue>,
    /// With every advertised descriptor, when any is advertised.
    advertised: Option<Box<RawValue>>,
    digest: String,
    /// The digest as a JSON string: a copy a worker already holds.
    digest_json: String,
    /// The current text with the `digest` member before its closing brace:
    /// a copy for a worker that does not hold the digest.
    tagged: String,
}

impl Rendered {
    fn current_raw(&self) -> &RawValue {
        self.advertised.as_deref().unwrap_or(&self.base)
    }

    fn current(&self) -> &str {
        self.current_raw().get()
    }
}

/// The rendered capabilities for these projections. Rendering them (a deep
/// clone, about 19 KB of JSON and a SHA-256) once per answer cost more than
/// the rest of this layer, so they are cached (#1877).
fn rendered(advertise: Advertise) -> Arc<Rendered> {
    rendered_for(&super::payload_discovery::transport_manifest(), advertise)
}

/// The cache is keyed by the external payload transport manifest, the only
/// member `store::capabilities()` reads from configuration on each call, and
/// holds one entry per set of advertised projections. A different manifest
/// replaces every entry, so a cached text and digest never outlive the
/// capabilities they describe.
fn rendered_for(transport: &Value, advertise: Advertise) -> Arc<Rendered> {
    type Entries = [Option<Arc<Rendered>>; 4];
    static CACHE: Mutex<Option<(Value, Entries)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.as_ref().is_none_or(|(cached, _)| cached != transport) {
        *cache = Some((transport.clone(), Entries::default()));
    }
    let (cached, entries) = cache.as_mut().expect("the cache was just filled");
    entries[advertise.index()]
        .get_or_insert_with(|| {
            let mut capabilities = super::store::capabilities_with(cached.clone());
            let raw = |value: &Value| RawValue::from_string(value.to_string()).expect("compact JSON is JSON");
            let base = raw(&capabilities);
            let advertised = advertise.any().then(|| {
                advertise.apply(&mut capabilities);
                raw(&capabilities)
            });
            let current = advertised.as_deref().unwrap_or(&base).get();
            let digest = digest(current);
            let digest_json = json!(digest).to_string();
            // `{...}` plus the digest member before the closing brace.
            let mut tagged = current[..current.len() - 1].to_owned();
            if tagged.len() > 1 {
                tagged.push(',');
            }
            tagged.push_str(&format!("\"digest\":{digest_json}}}"));
            Arc::new(Rendered { base, advertised, digest, digest_json, tagged })
        })
        .clone()
}

/// The documents one answer's slots stand for, each rendered once.
#[derive(Default)]
struct Documents {
    transport: Option<Value>,
    rendered: [Option<Arc<Rendered>>; 4],
}

impl Documents {
    fn load(&mut self, advertise: Advertise) -> Arc<Rendered> {
        let transport = self.transport.get_or_insert_with(super::payload_discovery::transport_manifest);
        self.rendered[advertise.index()].get_or_insert_with(|| rendered_for(transport, advertise)).clone()
    }

    /// The text a loaded slot stands for.
    fn text(&self, advertise: Advertise) -> &str {
        self.rendered[advertise.index()].as_deref().expect("each slot's document is loaded first").current()
    }

    /// `raw`, or the text it stands for when it is a slot.
    fn effective<'a>(&'a self, raw: &'a str) -> &'a str {
        slot_json(raw).map_or(raw, |advertise| self.text(advertise))
    }
}

async fn rewrite(response: Response, held: Option<&str>, advertise: Advertise) -> Response {
    let opted = held.is_some() || advertise.any();
    let mut documents = Documents::default();
    let current = opted.then(|| documents.load(advertise));
    let current_digest = held.and(current.as_ref()).map(|rendered| rendered.digest.as_str());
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
    // An in-memory JSON answer of any size has its slots written. One within
    // the bound is also rewritten for a worker that opted in.
    let Some(size) = size.filter(|_| json && !parts.headers.contains_key(header::CONTENT_ENCODING)) else {
        return Response::from_parts(parts, body);
    };
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        // An exact-sized in-memory body cannot fail to collect.
        return Response::from_parts(parts, Body::empty());
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let slotted = slots_in(text);
    let rewrite = opted && size <= MAX_BYTES;
    if slotted.is_empty() && !rewrite {
        return Response::from_parts(parts, Body::from(bytes));
    }
    for &(_, _, advertise) in &slotted {
        documents.load(advertise);
    }
    let rewritten = current.as_deref().filter(|_| rewrite).and_then(|rendered| {
        let replacement = match current_digest {
            Some(digest) if held == Some(digest) => rendered.digest_json.as_str(),
            Some(_) => rendered.tagged.as_str(),
            None => rendered.current(),
        };
        if advertise.any() {
            replace_advertised(text, rendered.base.get(), rendered.current(), replacement, advertise, &documents)
        } else {
            replace(text, rendered.current(), replacement, 1, &documents)
        }
    });
    let written = match rewritten {
        Some(rewritten) => Some(write_slots(&rewritten, &slots_in(&rewritten), &documents).unwrap_or(rewritten)),
        None => write_slots(text, &slotted, &documents),
    };
    match written {
        Some(written) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(written))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// `text` with each slot written as the text it stands for, or `None`
/// without slots.
fn write_slots(text: &str, slotted: &[(usize, usize, Advertise)], documents: &Documents) -> Option<String> {
    if slotted.is_empty() {
        return None;
    }
    let mut written = String::with_capacity(text.len() + slotted.iter().map(|&(_, _, advertise)| documents.text(advertise).len()).sum::<usize>());
    let mut last = 0;
    for &(start, end, advertise) in slotted {
        written.push_str(&text[last..start]);
        written.push_str(documents.text(advertise));
        last = end;
    }
    written.push_str(&text[last..]);
    Some(written)
}

/// `text` with every slot written, as this layer sends an answer to a
/// worker that did not opt in.
pub(super) fn write_all_slots(text: &str) -> String {
    let slotted = slots_in(text);
    let mut documents = Documents::default();
    for &(_, _, advertise) in &slotted {
        documents.load(advertise);
    }
    write_slots(text, &slotted, &documents).unwrap_or_else(|| text.to_owned())
}

/// The object with each `server_capabilities` member whose raw value is
/// `current` replaced, or `None` when nothing changed or it is not an object.
/// Members are rewritten from their raw text, so only whitespace between
/// them changes. A slot counts as the text it stands for.
fn replace(text: &str, current: &str, replacement: &str, depth: usize, documents: &Documents) -> Option<String> {
    edit_members(text, |key, raw| {
        if key == "server_capabilities" && documents.effective(raw) == current {
            Some(replacement.to_owned())
        } else if depth < MAX_DEPTH {
            replace(raw, current, replacement, depth + 1, documents)
        } else {
            None
        }
    })
}

/// Advertise only in the worker envelope and the two carry-answer envelopes.
/// Preserve distinct negotiated objects in full even if the common digest matches.
fn replace_advertised(
    text: &str, base: &str, current: &str, replacement: &str, advertise: Advertise, documents: &Documents,
) -> Option<String> {
    let capabilities = |name: &str, raw: &str| {
        if name != "server_capabilities" {
            return None;
        }
        let raw = documents.effective(raw);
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

/// An answer serialized with each slot written as the text it stands for:
/// the bytes the answer is sent as, for a caller that measures them before
/// this layer runs (the response projections). Serializing the answer with
/// the documents in place gives the same bytes.
pub(super) struct Spliced<'a>(pub(super) &'a Value);

impl Serialize for Spliced<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        SplicedValue { value: self.0, member: false }.serialize(serializer)
    }
}

/// A value of `Spliced`, and whether it is a `server_capabilities` member.
struct SplicedValue<'a> {
    value: &'a Value,
    member: bool,
}

impl Serialize for SplicedValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self.value {
            Value::String(text) => match slot_text(text, self.member) {
                Some(advertise) => rendered(advertise).current_raw().serialize(serializer),
                None => serializer.serialize_str(text),
            },
            Value::Array(items) => {
                let mut sequence = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    sequence.serialize_element(&SplicedValue { value: item, member: false })?;
                }
                sequence.end()
            }
            Value::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for (key, value) in members {
                    map.serialize_entry(key, &SplicedValue { value, member: key == "server_capabilities" })?;
                }
                map.end()
            }
            other => other.serialize(serializer),
        }
    }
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
        let first = rendered_for(&transport, plain);
        assert_eq!(first.base.get(), caps().to_string(), "the text a handler's answer carries");
        assert!(first.advertised.is_none());
        assert_eq!(first.digest, digest(first.base.get()));
        assert_eq!(first.digest_json, json!(first.digest).to_string());
        let mut tagged = caps();
        tagged["digest"] = json!(first.digest);
        assert_eq!(first.tagged, tagged.to_string());
        // Unchanged capabilities: rendered once, the same digest every time.
        assert!(std::sync::Arc::ptr_eq(&first, &rendered_for(&transport, plain)));

        // Another transport manifest is other capabilities: another digest.
        let mut changed = transport.clone();
        changed["upload"]["completion_context"]["max_bytes_per_lease"] = json!(1);
        let moved = rendered_for(&changed, plain);
        assert_eq!(moved.base.get(), super::super::store::capabilities_with(changed).to_string());
        assert_ne!(moved.base.get(), first.base.get());
        assert_eq!(moved.digest, digest(moved.base.get()));
        assert_ne!(moved.digest, first.digest);
        // And back: the digest depends on the capabilities alone.
        let back = rendered_for(&transport, plain);
        assert_eq!((back.base.get(), &back.digest), (first.base.get(), &first.digest));

        // Each advertised set has its own document and digest over one base.
        for advertise in [
            Advertise { activity_arguments: true, workflow_task_responses: false },
            Advertise { activity_arguments: false, workflow_task_responses: true },
            Advertise { activity_arguments: true, workflow_task_responses: true },
        ] {
            let projected = rendered_for(&transport, advertise);
            assert_eq!(projected.base.get(), first.base.get());
            let document = advertise.capabilities().to_string();
            assert_eq!(projected.advertised.as_deref().map(RawValue::get), Some(document.as_str()));
            assert_eq!(projected.current(), document);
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
            Advertise { activity_arguments: true, workflow_task_responses: false }, &Documents::default(),
        ).unwrap();
        let projected: Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(projected["server_capabilities"], current_digest);
        assert_eq!(projected["activity_poll"]["answer"]["server_capabilities"], current_digest);
        assert_eq!(projected["workflow_poll"]["answer"]["server_capabilities"], current_digest);
        assert_eq!(projected["activity_poll"]["answer"]["task"]["arguments"], embedded);
        assert_eq!(projected["other"], reply["other"]);
    }

    /// Answers of each shape a handler builds, with `capabilities` in each
    /// place the object goes: a poll, a leased poll, a completion carrying
    /// an activity poll, one carrying a workflow poll with the advertised
    /// document, copies past the rewritten depth and outside the protocol
    /// slots, distinct documents, and a non-object answer.
    fn shapes(capabilities: &dyn Fn(Advertise) -> Value, advertise: Advertise) -> Vec<Value> {
        let plain = Advertise::default();
        let both = Advertise { activity_arguments: true, workflow_task_responses: true };
        let task = json!({"task_id": "t", "history_events": [{"sequence": 1,
            "payload": {"server_capabilities": "\u{0}server_capabilities:0", "big": 123456789012345678_u64, "x": 1.5}}]});
        vec![
            json!({"task": null, "poll_status": "empty", "server_capabilities": capabilities(plain)}),
            json!({"task": task, "poll_status": "leased", "server_capabilities": capabilities(plain), "protocol_version": "1.20"}),
            json!({"outcome": "completed", "activity_poll": {"leased": true, "answer": {"task": task, "poll_status": "leased",
                "server_capabilities": capabilities(plain), "protocol_version": "1.20"}}, "protocol_version": "1.20",
                "server_capabilities": capabilities(plain)}),
            json!({"recorded": true, "workflow_poll": {"leased": true, "answer": {"task": task,
                "server_capabilities": capabilities(advertise)}}, "server_capabilities": capabilities(advertise)}),
            json!({"server_capabilities": capabilities(plain), "error": {"answer": {"server_capabilities": capabilities(plain)}},
                "deep": {"a": {"b": {"server_capabilities": capabilities(plain)}}}}),
            json!({"server_capabilities": capabilities(both),
                "workflow_poll": {"answer": {"server_capabilities": capabilities(Advertise { activity_arguments: false, workflow_task_responses: true })}}}),
            json!([capabilities(plain)]),
        ]
    }

    async fn sent(answer: &Value, held: Option<&str>, advertise: Advertise) -> (Option<String>, Vec<u8>) {
        use axum::response::IntoResponse as _;
        let response = rewrite(axum::Json(answer).into_response(), held, advertise).await;
        let header = response.headers().get(HEADER).map(|value| value.to_str().unwrap().to_owned());
        (header, axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
    }

    /// Server #1916: an answer with slots is sent as exactly the bytes of the
    /// answer with the objects built in, for every way a worker can hold the
    /// digest and every set of advertised projections; and a projection
    /// measures exactly those bytes.
    #[tokio::test]
    async fn slotted_answers_are_sent_as_the_built_answers_were() {
        let plain_digest = rendered(Advertise::default()).digest.clone();
        for index in 0..4 {
            let advertise = Advertise::of_index(index);
            let current = rendered(advertise).digest.clone();
            for held in [None, Some("none"), Some("sha256:0000"), Some(current.as_str()), Some(plain_digest.as_str())] {
                let built = shapes(&Advertise::capabilities, advertise);
                let slotted = shapes(&Advertise::slot, advertise);
                for (built, slotted) in built.iter().zip(&slotted) {
                    assert_ne!(built, slotted);
                    let expected = sent(built, held, advertise).await;
                    let actual = sent(slotted, held, advertise).await;
                    assert!(actual == expected, "{advertise:?} {held:?}\n{}\n{}",
                        String::from_utf8_lossy(&expected.1), String::from_utf8_lossy(&actual.1));
                    assert_eq!(serde_json::to_vec(&Spliced(slotted)).unwrap(), serde_json::to_vec(built).unwrap());
                }
            }
        }
    }

    /// A slot an earlier process made: another nonce, as an answer stored
    /// before a restart and replayed after it would carry.
    fn earlier(advertise: Advertise) -> Value {
        let nonce = if slots().nonce == "f".repeat(NONCE_LEN) { "e" } else { "f" }.repeat(NONCE_LEN);
        Value::String(format!("{SLOT_TEXT_START}{nonce}:{}", advertise.index()))
    }

    #[test]
    fn only_this_process_can_spell_a_slot() {
        let slot = Advertise::default().slot();
        let text = slot.as_str().unwrap();
        assert!(text.starts_with("\u{0}server_capabilities:") && text.len() == SLOT_TEXT_START.len() + NONCE_LEN + 2, "{text}");
        assert_eq!(slot.to_string().len(), SLOT_JSON_LEN);
        assert_eq!(slot_json(&slot.to_string()), Some(Advertise::default()));
        let both = Advertise { activity_arguments: true, workflow_task_responses: true };
        assert_eq!(slot_json(&both.slot().to_string()), Some(both));
        // A look-alike is ordinary text, even as a `server_capabilities` member.
        let hex = "0".repeat(NONCE_LEN);
        for text in ["\u{0}server_capabilities:0".to_owned(), format!("\u{0}server_capabilities:{}:0", "A".repeat(NONCE_LEN)),
            format!("\u{0}server_capabilities:{hex}:4"), format!("\u{0}server_capabilities:{hex}:0 "), format!("\u{0}server_capabilities:{hex}0:0")]
        {
            let answer = json!({"server_capabilities": text, "other": text}).to_string();
            assert!(slots_in(&answer).is_empty(), "{answer}");
            assert_eq!(write_all_slots(&answer), answer);
        }
        // An earlier process's slot counts only as a `server_capabilities` member.
        let answer = json!({"a": earlier(both), "b": [earlier(both)], "c": {"text": earlier(both)}}).to_string();
        assert!(slots_in(&answer).is_empty());
        assert_eq!(write_all_slots(&answer), answer);
        let answer = json!({"server_capabilities": earlier(both), "c": {"answer": {"server_capabilities": earlier(Advertise::default())}}}).to_string();
        assert_eq!(write_all_slots(&answer), json!({"server_capabilities": both.capabilities(), "c": {"answer": {"server_capabilities": caps()}}}).to_string());
        // This process's slot is written wherever it is.
        let answer = json!({"a": slot, "b": [slot]}).to_string();
        assert_eq!(slots_in(&answer).len(), 2);
        assert_eq!(write_all_slots(&answer), json!({"a": caps(), "b": [caps()]}).to_string());
    }

    /// Server #1916 review: a slot an earlier process stored and this one
    /// replays is sent as this process's own slot is: the current document,
    /// its tagged copy or the digest, never the slot. Its index names the
    /// document; the text is this configuration's.
    #[tokio::test]
    async fn an_earlier_process_slot_is_sent_as_the_current_document() {
        let plain_digest = rendered(Advertise::default()).digest.clone();
        for index in 0..4 {
            let advertise = Advertise::of_index(index);
            let current = rendered(advertise).digest.clone();
            for held in [None, Some("none"), Some("sha256:0000"), Some(current.as_str()), Some(plain_digest.as_str())] {
                // Every shape but the bare array, whose copy is no member.
                let built = shapes(&Advertise::capabilities, advertise);
                let replayed = shapes(&earlier, advertise);
                for (built, replayed) in built.iter().zip(&replayed).take(built.len() - 1) {
                    let expected = sent(built, held, advertise).await;
                    let actual = sent(replayed, held, advertise).await;
                    assert!(actual == expected, "{advertise:?} {held:?}\n{}\n{}",
                        String::from_utf8_lossy(&expected.1), String::from_utf8_lossy(&actual.1));
                    // No earlier slot is left (the task's look-alike payload text stays).
                    let earlier = earlier(Advertise::default()).to_string();
                    assert!(!String::from_utf8_lossy(&actual.1).contains(&earlier[..earlier.len() - 3]));
                    assert_eq!(serde_json::to_vec(&Spliced(replayed)).unwrap(), serde_json::to_vec(built).unwrap());
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "a capabilities slot left its answer")]
    fn a_stored_document_never_holds_a_slot() {
        debug_assert_unslotted(&json!({"answer": {"server_capabilities": Advertise::default().slot()}}).to_string());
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
