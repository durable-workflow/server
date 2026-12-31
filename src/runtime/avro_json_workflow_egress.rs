//! Avro JSON payloads in workflow-task responses (Server #1598, W2).
//!
//! A registration that carries `avro_json_workflow_task_responses_v1`, on a
//! server with `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` and an
//! authenticated route, receives every payload of a workflow-task response
//! as `{"codec":"avro-json","value":...}` when the request carries the
//! registration's active `registration_token`. A response converts whole or
//! not at all: any payload that cannot be converted, a bound that cannot be
//! met, or an authority or codec read that fails sends the ordinary binary
//! response and counts a fallback. Stored rows and receipts stay binary.
//! See `docs/contracts/avro-json-workflow-task-responses.md`.

use super::Result;
use super::capabilities_digest::Spliced;
use crate::codec::ValueCodec;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
    time::Duration,
};

/// The flat registration flag, and the server capability that answers it.
pub(super) const CAPABILITY: &str = "avro_json_workflow_task_responses_v1";
/// The same projection, named for its map-order promise (Server #1794): each
/// map's members are in the order of the stored binary's entries, so a worker
/// that re-encodes members in the order received gets the stored order back.
/// Version 1 projects the same way; this flag is how a worker knows it can
/// rely on it.
pub(super) const CAPABILITY_V2: &str = "avro_json_workflow_task_responses_v2";
const METRIC: &str = "dw_avro_json_workflow_task_fallbacks_total";
pub(super) use super::avro_json_egress::AUTHORITY_TIMEOUT;
/// The base64 text every binary Avro Value frame starts with: the
/// single-object marker and the Value schema fingerprint.
const FRAME_TEXT: &str = "wwHioz3/VYAiNw";
/// Members that are not this response's workflow payloads: the server's
/// capability document, and a carried activity poll, which has its own
/// projection (`avro_json_activity_arguments_v1`).
const SKIPPED: [&str; 2] = ["server_capabilities", "activity_poll"];
/// Payload members that history can hold as a bare binary frame rather than
/// an envelope. A bare frame anywhere else makes the response binary.
const BARE_MEMBERS: [&str; 7] = ["arguments", "result", "output", "payload", "details", "entries", "merged"];

pub(super) fn advertise(capabilities: &mut Value) {
    capabilities[CAPABILITY] = json!({"supported": true, "version": 1});
    capabilities[CAPABILITY_V2] = json!({"supported": true, "version": 2});
}

/// Whether a flat capability flag asks for the projection, in either version.
pub(super) fn is_flag(flag: &Value) -> bool {
    flag == CAPABILITY || flag == CAPABILITY_V2
}

/// Whether a registration's flat capability flags ask for the projection.
pub(super) fn requested(flags: &Value) -> bool {
    flags.as_array().is_some_and(|flags| flags.iter().any(is_flag))
}

/// The response a projection is decided for, as the fallback metric names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Surface {
    /// A workflow-task poll or offer, including an update-validation task a
    /// multiplexed poll leased.
    WorkflowPoll,
    /// `…/{id}/history` of a workflow, query or update-validation task.
    History,
    /// A completion that carries a workflow poll or a continuation tail.
    Completion,
    /// `…/continuation/history`.
    ContinuationHistory,
    Query,
    UpdateValidation,
}

impl Surface {
    pub(super) const ALL: [Self; 6] =
        [Self::WorkflowPoll, Self::History, Self::Completion, Self::ContinuationHistory, Self::Query, Self::UpdateValidation];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::WorkflowPoll => "workflow_poll",
            Self::History => "history",
            Self::Completion => "completion",
            Self::ContinuationHistory => "continuation_history",
            Self::Query => "query",
            Self::UpdateValidation => "update_validation",
        }
    }
}

/// Why a response was sent binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    /// The registration, its token or its freshness could not be confirmed.
    Authority,
    /// An external reference, or an Avro envelope that is not inline binary.
    NotInline,
    /// An inline payload that is not one complete Value within the bounds.
    NotValue,
    /// A payload's binary or Avro JSON envelope exceeds the inline bound.
    PayloadOverBudget,
    /// The response exceeds its bound, and is not a page that can shorten.
    ResponseOverBudget,
    /// The codec or the page read was not available for this response.
    Unavailable,
}

impl Reason {
    pub(super) const ALL: [Self; 6] =
        [Self::Authority, Self::NotInline, Self::NotValue, Self::PayloadOverBudget, Self::ResponseOverBudget, Self::Unavailable];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Authority => "authority",
            Self::NotInline => "not_inline",
            Self::NotValue => "not_value",
            Self::PayloadOverBudget => "payload_over_budget",
            Self::ResponseOverBudget => "response_over_budget",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The bounds a projection is measured against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Bounds {
    /// Each payload's binary text and Avro JSON envelope: the payload ceiling,
    /// lowered by any structural payload limit.
    pub(super) inline_bytes: usize,
    /// The whole uncompressed response, less room for capability-digest growth.
    pub(super) response_bytes: usize,
}

impl Bounds {
    pub(super) fn new(payload_bytes: usize, structural: Option<usize>, response_growth: usize) -> Self {
        Self {
            inline_bytes: structural.map_or(payload_bytes, |limit| limit.min(payload_bytes)),
            response_bytes: payload_bytes.saturating_sub(response_growth),
        }
    }
}

/// Converts, in place, every binary payload envelope of `answer` outside
/// the skipped members. Nothing is left half converted on error: the caller
/// discards `answer` and sends its binary original.
pub(super) fn convert(answer: &mut Value, bounds: Bounds, codec: &ValueCodec) -> std::result::Result<usize, Reason> {
    let mut converted = 0;
    let mut stack: Vec<&mut Value> = vec![answer];
    while let Some(node) = stack.pop() {
        if let Value::Object(fields) = &*node
            && fields.get("codec").is_some_and(|name| name == "avro")
            && !fields.contains_key("external_payload")
        {
            *node = envelope(fields, bounds, codec)?;
            converted += 1;
            continue;
        }
        match node {
            Value::Object(fields) => {
                if fields.contains_key("external_payload") || fields.contains_key("external_storage") {
                    return Err(Reason::NotInline);
                }
                for (key, value) in fields.iter_mut() {
                    if SKIPPED.contains(&key.as_str()) {
                        continue;
                    }
                    // A payload stored bare, as the activity snapshot's
                    // failure `details` is, is sent as an envelope too.
                    if let Value::String(blob) = value
                        && blob.starts_with(FRAME_TEXT)
                        && BARE_MEMBERS.contains(&key.as_str())
                    {
                        *value = datum_envelope(blob, bounds, codec)?;
                        converted += 1;
                        continue;
                    }
                    stack.push(value);
                }
            }
            Value::Array(items) => stack.extend(items.iter_mut()),
            Value::String(text) => {
                if text.starts_with(FRAME_TEXT)
                    || text.starts_with(super::external_resolution::STORED_PREFIX)
                    || text.starts_with(super::history_presentation::PHP_EXTERNAL_REFERENCE)
                {
                    return Err(Reason::NotInline);
                }
            }
            _ => {}
        }
    }
    Ok(converted)
}

fn envelope(fields: &Map<String, Value>, bounds: Bounds, codec: &ValueCodec) -> std::result::Result<Value, Reason> {
    match (fields.len(), fields.get("blob")) {
        (2, Some(Value::String(blob))) => datum_envelope(blob, bounds, codec),
        _ => Err(Reason::NotInline),
    }
}

fn datum_envelope(blob: &str, bounds: Bounds, codec: &ValueCodec) -> std::result::Result<Value, Reason> {
    if blob.len() > bounds.inline_bytes {
        return Err(Reason::PayloadOverBudget);
    }
    codec.validate_inline_v1_structure(blob).map_err(|_| Reason::NotValue)?;
    let datum = codec.decode_ordered(blob).map_err(|_| Reason::NotValue)?;
    let envelope = super::avro_json_egress::Envelope::avro_json(&datum);
    let bytes = super::avro_json_egress::bounded_json(&envelope, bounds.inline_bytes).ok_or(Reason::PayloadOverBudget)?;
    serde_json::from_slice(&bytes).map_err(|_| Reason::NotValue)
}

/// The serialized size of `value`, or `None` past `limit`.
pub(super) fn size_within(value: &Value, limit: usize) -> Option<usize> {
    super::avro_json_egress::bounded_json(value, limit).map(|bytes| bytes.len())
}

/// A compressed history page, expanded so its events can be converted and
/// measured, then compressed again with the encoding the worker accepted.
pub(super) struct Expanded {
    /// The member path from the answer to the object holding the page.
    path: Vec<&'static str>,
    encoding: &'static str,
}

/// Expands every compressed page of `answer` (top level, its `task`, and a
/// carried `workflow_poll.answer.task`).
pub(super) fn expand_pages(answer: &mut Value) -> std::result::Result<Vec<Expanded>, Reason> {
    let mut expanded = Vec::new();
    for path in [&[][..], &["task"][..], &["workflow_poll", "answer", "task"][..]] {
        let Some(holder) = member_mut(answer, path) else { continue };
        let Some(compressed) = holder.get("history_events_compressed").and_then(Value::as_str) else { continue };
        let encoding = match holder.get("history_events_encoding").and_then(Value::as_str) {
            Some("gzip") => "gzip",
            Some("deflate") => "deflate",
            _ => return Err(Reason::Unavailable),
        };
        let bytes = STANDARD.decode(compressed).map_err(|_| Reason::Unavailable)?;
        let raw = match encoding {
            // `response_compression::gzip`: a 10-byte header, raw deflate,
            // then CRC-32 and length.
            "gzip" if bytes.len() >= 18 && bytes[..4] == [0x1f, 0x8b, 8, 0] => &bytes[10..bytes.len() - 8],
            "gzip" => return Err(Reason::Unavailable),
            _ => &bytes[..],
        };
        let json = miniz_oxide::inflate::decompress_to_vec_with_limit(raw, super::payload_limits::max_payload_bytes().saturating_mul(4))
            .map_err(|_| Reason::Unavailable)?;
        let events: Value = serde_json::from_slice(&json).map_err(|_| Reason::Unavailable)?;
        let holder = holder.as_object_mut().ok_or(Reason::Unavailable)?;
        holder.remove("history_events_compressed");
        holder.remove("history_events_encoding");
        holder.insert("history_events".into(), events);
        expanded.push(Expanded { path: path.to_vec(), encoding });
    }
    Ok(expanded)
}

/// Compresses again each page `expand_pages` expanded, once converted.
pub(super) fn compress_pages(answer: &mut Value, expanded: &[Expanded]) -> Result<()> {
    for page in expanded {
        if let Some(holder) = member_mut(answer, &page.path) {
            super::history_pages::compress(holder, Some(page.encoding))?;
        }
    }
    Ok(())
}

pub(super) fn member_mut<'a>(mut value: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
    for key in path {
        value = value.get_mut(*key)?;
    }
    value.is_object().then_some(value)
}

/// How many leading events of a converted page fit the response bound,
/// given the converted response's size. At least one event is kept when one
/// fits; `None` when even one does not.
pub(super) fn fitting_events(events: &[Value], response_size: usize, bound: usize) -> Option<usize> {
    let sizes: Vec<usize> = events.iter().map(|event| size_within(event, usize::MAX).unwrap_or(usize::MAX)).collect();
    let all: usize = sizes.iter().fold(0usize, |sum, size| sum.saturating_add(*size).saturating_add(1));
    let base = response_size.saturating_sub(all);
    let mut used = base;
    let mut count = 0;
    for size in sizes {
        used = used.saturating_add(size).saturating_add(1);
        if used > bound {
            break;
        }
        count += 1;
    }
    (count > 0).then_some(count)
}

/// Whether `answer` holds anything a projection would convert or refuse.
pub(super) fn any_payload(answer: &Value) -> bool {
    let mut stack = vec![answer];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(fields) => {
                if fields.contains_key("codec") || fields.contains_key("history_events_compressed")
                    || fields.contains_key("external_payload") || fields.contains_key("external_storage")
                {
                    return true;
                }
                stack.extend(fields.iter().filter(|(key, _)| !SKIPPED.contains(&key.as_str())).map(|(_, value)| value));
            }
            Value::Array(items) => stack.extend(items),
            Value::String(text) => {
                if text.starts_with(FRAME_TEXT) || text.starts_with(super::external_resolution::STORED_PREFIX)
                    || text.starts_with(super::history_presentation::PHP_EXTERNAL_REFERENCE)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The requester a projection is decided for: the registration named by
/// the request's `worker_id` or `lease_owner`, and the token it presented.
#[derive(Clone, Copy, Debug)]
pub(super) struct Requester<'a> {
    pub(super) worker_id: &'a str,
    pub(super) token: &'a str,
}

impl<'a> Requester<'a> {
    pub(super) fn of(body: &'a Value) -> Option<Self> {
        let token = super::avro_json_egress::registration_token(body)?;
        let worker_id = body["worker_id"].as_str().or_else(|| body["lease_owner"].as_str())?;
        Some(Self { worker_id, token })
    }
}

/// The members of a history page a shorter read replaces.
const PAGE_MEMBERS: [&str; 4] = ["history_events", "next_history_page_token", "workflow_task_turns", "workflow_task_turn_inputs"];

/// The kind of task whose history a page belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PagedTask {
    Workflow,
    Query,
    UpdateValidation,
}

impl PagedTask {
    fn of(task: &Value) -> Option<Self> {
        match task["task_kind"].as_str() {
            Some("workflow") => Some(Self::Workflow),
            Some("update_validation") => Some(Self::UpdateValidation),
            _ => task.get("query_task_id").map(|_| Self::Query),
        }
    }

    const fn id(self) -> &'static str {
        match self {
            Self::Workflow => "task_id",
            Self::Query => "query_task_id",
            Self::UpdateValidation => "update_validation_task_id",
        }
    }

    const fn attempt(self) -> &'static str {
        match self {
            Self::Workflow => "workflow_task_attempt",
            Self::Query => "query_task_attempt",
            Self::UpdateValidation => "update_validation_attempt",
        }
    }

    /// The members a page brings. A query's or validation's turns come whole
    /// with its first page, and no shorter page changes them.
    fn members(self) -> &'static [&'static str] {
        if self == Self::Workflow { &PAGE_MEMBERS } else { &PAGE_MEMBERS[..2] }
    }
}

/// How to read a response's history page again with fewer events.
#[derive(Clone, Debug)]
pub(super) struct Page {
    kind: PagedTask,
    holder: Vec<&'static str>,
    task_id: String,
    owner: String,
    attempt: Value,
    start: Value,
}

impl Page {
    /// The first page of the leased task at `holder` in `answer`.
    /// A sticky suffix of a workflow-turn history starts at a cursor no
    /// history request can name, so that page cannot be shortened.
    pub(super) fn first(answer: &Value, holder: &[&'static str]) -> Option<Self> {
        let mut task = answer;
        for key in holder {
            task = task.get(*key)?;
        }
        let kind = PagedTask::of(task)?;
        task.get("next_history_page_token")?;
        let after = task["history_after_sequence"].as_i64().unwrap_or(0);
        let start = if after > 0 {
            if kind == PagedTask::Workflow && task.get("workflow_task_turns").is_some() {
                return None;
            }
            json!(STANDARD.encode(after.to_string()))
        } else {
            Value::Null
        };
        Some(Self {
            kind,
            holder: holder.to_vec(),
            task_id: task[kind.id()].as_str()?.to_owned(),
            owner: task["lease_owner"].as_str()?.to_owned(),
            attempt: task[kind.attempt()].clone(),
            start,
        })
    }

    /// The page a `…/history` request read.
    pub(super) fn requested(kind: PagedTask, task_id: &str, body: &Value) -> Option<Self> {
        Some(Self {
            kind,
            holder: Vec::new(),
            task_id: task_id.to_owned(),
            owner: body["lease_owner"].as_str()?.to_owned(),
            attempt: body[kind.attempt()].clone(),
            start: body.get("next_history_page_token").cloned().unwrap_or(Value::Null),
        })
    }

    fn request(&self, size: usize, token: &str) -> Value {
        json!({"lease_owner": self.owner, self.kind.attempt(): self.attempt, "next_history_page_token": self.start,
            "history_page_size": size, "registration_token": token})
    }

    /// Replaces the page members at the holder with a shorter read's.
    fn splice(&self, answer: &mut Value, read: &Value) -> std::result::Result<(), Reason> {
        let holder = member_mut(answer, &self.holder).and_then(Value::as_object_mut).ok_or(Reason::Unavailable)?;
        holder.remove("history_events_compressed");
        holder.remove("history_events_encoding");
        for &member in self.kind.members() {
            match read.get(member) {
                Some(value) => { holder.insert(member.to_owned(), value.clone()); }
                None => { holder.remove(member); }
            }
        }
        Ok(())
    }
}

enum Attempt {
    Fits(Vec<u8>),
    Shorten(usize),
}

/// One conversion of `answer`: its bytes, or how many events of its page
/// to read instead.
fn attempt(mut answer: Value, bounds: Bounds, holder: Option<&[&'static str]>) -> std::result::Result<Attempt, Reason> {
    let expanded = expand_pages(&mut answer)?;
    let codec = ValueCodec::new().map_err(|_| Reason::Unavailable)?;
    convert(&mut answer, bounds, &codec)?;
    // Measured and sent with each capabilities slot as its text (#1916).
    let size = serde_json::to_vec(&Spliced(&answer)).map_err(|_| Reason::Unavailable)?.len();
    if size <= bounds.response_bytes {
        compress_pages(&mut answer, &expanded).map_err(|_| Reason::Unavailable)?;
        return serde_json::to_vec(&Spliced(&answer)).map(Attempt::Fits).map_err(|_| Reason::Unavailable);
    }
    let holder = holder.ok_or(Reason::ResponseOverBudget)?;
    let mut page = &answer;
    for key in holder {
        page = page.get(*key).ok_or(Reason::ResponseOverBudget)?;
    }
    let events = page["history_events"].as_array().ok_or(Reason::ResponseOverBudget)?;
    match fitting_events(events, size, bounds.response_bytes) {
        Some(count) if count < events.len() => Ok(Attempt::Shorten(count)),
        // The other members grew with the shorter read: drop one more.
        Some(_) if events.len() > 1 => Ok(Attempt::Shorten(events.len() - 1)),
        _ => Err(Reason::ResponseOverBudget),
    }
}

/// Reads of a shorter page before the response falls back.
const MAX_SHORTER_READS: usize = 8;

impl super::Runtime {
    /// The requester, when the switch is on and the request presented a
    /// registration token.
    pub(super) fn workflow_projection_requester<'a>(&self, body: &'a Value) -> Option<Requester<'a>> {
        self.avro_json_workflow_task_responses_enabled().then(|| Requester::of(body)).flatten()
    }

    async fn workflow_projection_authority(&self, requester: Requester<'_>) -> bool {
        matches!(tokio::time::timeout(AUTHORITY_TIMEOUT,
            self.workflow_response_authority(requester.worker_id, requester.token)).await, Ok(Ok(true)))
    }

    /// `answer` with every payload as Avro JSON, or why it stays binary.
    /// Authority is read before the conversion and again after it. An
    /// over-budget page is read again with fewer events, down to one.
    pub(super) async fn project_workflow_response(
        &self, requester: Requester<'_>, answer: &Value, page: Option<Page>, bounds: Bounds, protocol: &str,
        codec_wait: Duration,
    ) -> std::result::Result<Vec<u8>, Reason> {
        if !self.workflow_projection_authority(requester).await {
            return Err(Reason::Authority);
        }
        let mut source = answer.clone();
        for _ in 0..=MAX_SHORTER_READS {
            let permit = tokio::time::timeout(codec_wait, self.signal_codec.clone().acquire_owned()).await
                .ok().and_then(std::result::Result::ok).ok_or(Reason::Unavailable)?;
            let holder = page.as_ref().map(|page| page.holder.clone());
            let candidate = source.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                attempt(candidate, bounds, holder.as_deref())
            }).await.map_err(|_| Reason::Unavailable)??;
            match outcome {
                Attempt::Fits(bytes) => {
                    if !self.workflow_projection_authority(requester).await {
                        return Err(Reason::Authority);
                    }
                    return Ok(bytes);
                }
                Attempt::Shorten(count) => {
                    let page = page.as_ref().ok_or(Reason::ResponseOverBudget)?;
                    let request = page.request(count, requester.token);
                    let read = match page.kind {
                        PagedTask::Workflow => self.task_history(&page.task_id, request, self.history_pages(), protocol).await,
                        PagedTask::Query => self.query_history(&page.task_id, request, protocol).await,
                        PagedTask::UpdateValidation => self.update_validation_history(&page.task_id, request, protocol).await
                            .map(|(_, read)| read),
                    }.map_err(|_| Reason::Unavailable)?;
                    page.splice(&mut source, &read)?;
                }
            }
        }
        Err(Reason::ResponseOverBudget)
    }
}

/// Process-local fallback counters for `GET /metrics`.
#[derive(Clone, Default)]
pub(super) struct Fallbacks(Arc<Mutex<BTreeMap<(&'static str, &'static str), u64>>>);

impl Fallbacks {
    pub(super) fn record(&self, surface: Surface, reason: Reason) {
        let mut counts = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let count = counts.entry((surface.label(), reason.label())).or_default();
        *count = count.saturating_add(1);
    }

    pub(super) fn append_exposition(&self, out: &mut String) {
        let counts = self.0.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let _ = writeln!(out, "# HELP {METRIC} Workflow-task responses sent as binary Avro to a worker that asked for Avro JSON, by surface and reason.");
        let _ = writeln!(out, "# TYPE {METRIC} counter");
        for surface in Surface::ALL {
            for reason in Reason::ALL {
                let (surface, reason) = (surface.label(), reason.label());
                let count = counts.get(&(surface, reason)).copied().unwrap_or(0);
                let _ = writeln!(out, "{METRIC}{{surface=\"{surface}\",reason=\"{reason}\"}} {count}");
            }
        }
    }
}

store_methods! {
    /// Whether `worker_id`'s current registration asks for the projection,
    /// is fresh, and has `token` as its active incarnation.
    pub(super) async fn workflow_response_authority(&self, worker_id: &str, token: &str) -> Result<bool> {
        let row = Self::query(
            "SELECT w.status,w.capabilities,w.last_heartbeat_at FROM workflow_worker_registrations w
             JOIN dw_worker_registration_incarnations i ON i.namespace=w.namespace AND i.worker_id=w.worker_id
             WHERE w.namespace=$1 AND w.worker_id=$2 AND i.token=$3 AND i.status='active'",
        ).bind(self.namespace.as_ref()).bind(worker_id).bind(token).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(false) };
        Ok(super::worker_poll_fence::WorkerPollFence::fresh::<DB>(&row, self.worker_stale_after_seconds)?
            && DB::optional_document_row(&row, "capabilities")?.as_ref().is_some_and(requested))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Value as Payload;

    fn binary(codec: &ValueCodec, value: &Payload) -> Value {
        json!({"codec": "avro", "blob": codec.encode(value).unwrap()})
    }

    const WIDE: Bounds = Bounds { inline_bytes: 1 << 20, response_bytes: 1 << 20 };

    /// The registration is read before any codec work and again after the
    /// conversion: a token that is stale from the start is refused without
    /// waiting for the codec, and a registration replaced during the
    /// conversion gets nothing.
    #[tokio::test]
    async fn authority_is_read_before_and_after_the_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = super::super::Runtime::open(dir.path().join("authority.sqlite").to_str().unwrap(), "test-token".into())
            .await.unwrap().with_avro_json_workflow_worker_input(true).with_avro_json_workflow_task_responses(true);
        let register = || runtime.register(json!({"worker_id":"authority-worker","task_queue":"authority","runtime":"python",
            "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":[CAPABILITY],
            "capability_manifest":{"local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"}}}));
        let token = register().await.unwrap()["registration_token"].as_str().unwrap().to_owned();
        let codec = ValueCodec::new().unwrap();
        let answer = json!({"task": {"arguments": binary(&codec, &Payload::Long(1))}});
        // Far longer than any registration: the test drops the permit itself.
        let wait = Duration::from_secs(600);
        let project = |runtime: super::super::Runtime, token: String| {
            let answer = answer.clone();
            async move {
                runtime.project_workflow_response(Requester { worker_id: "authority-worker", token: &token }, &answer, None, WIDE,
                    "1.20", wait).await
            }
        };
        assert!(project(runtime.clone(), token.clone()).await.is_ok());

        let permit = runtime.signal_codec.clone().acquire_owned().await.unwrap();
        let stale = format!("{}0", &token[..token.len() - 1]);
        let stale = if stale == token { format!("{}1", &token[..token.len() - 1]) } else { stale };
        let refused = tokio::time::timeout(Duration::from_secs(60), project(runtime.clone(), stale)).await
            .expect("a stale token is refused before the codec is awaited");
        assert_eq!(refused, Err(Reason::Authority));

        let pending = tokio::spawn(project(runtime.clone(), token.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!pending.is_finished(), "the conversion waits for the codec");
        let replaced = register().await.unwrap()["registration_token"].as_str().unwrap().to_owned();
        assert_ne!(replaced, token);
        drop(permit);
        assert_eq!(pending.await.unwrap(), Err(Reason::Authority));
        assert!(project(runtime.clone(), replaced).await.is_ok());
    }

    #[test]
    fn converts_every_payload_or_reports_why_not() {
        let codec = ValueCodec::new().unwrap();
        let map = Payload::Map([("b".to_owned(), Payload::Long(2)), ("a".to_owned(), Payload::String("λ".into()))].into());
        let mut answer = json!({
            "task": {"arguments": binary(&codec, &Payload::Array(vec![Payload::Long(9_007_199_254_740_993)])),
                "history_events": [{"payload": {"result": binary(&codec, &map), "command": {"payload": binary(&codec, &Payload::Null)}}}]},
            "server_capabilities": {"codec": "avro", "note": "not a payload"},
            "activity_poll": {"answer": {"task": {"arguments": binary(&codec, &Payload::Long(1))}}},
        });
        assert_eq!(convert(&mut answer, WIDE, &codec), Ok(3));
        assert_eq!(answer["task"]["arguments"], json!({"codec":"avro-json","value":{"value":{"durable_workflow.protocol.ArrayValue":
            {"items":[{"value":{"durable_workflow.protocol.LongValue":{"long":9_007_199_254_740_993_i64}}}]}}}}));
        assert_eq!(answer["task"]["history_events"][0]["payload"]["result"]["value"]["value"]["durable_workflow.protocol.MapValue"]["entries"]
            .as_object().unwrap().keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(answer["task"]["history_events"][0]["payload"]["command"]["payload"], json!({"codec":"avro-json","value":{"value":null}}));
        assert_eq!(answer["server_capabilities"]["codec"], "avro");
        assert_eq!(answer["activity_poll"]["answer"]["task"]["arguments"]["codec"], "avro");

        let small = binary(&codec, &Payload::Long(1));
        for (payload, reason) in [
            (json!({"codec":"avro","blob":small["blob"],"size":1}), Reason::NotInline),
            (json!({"codec":"avro","external_payload":{"uri":"x"}}), Reason::NotInline),
            (json!({"external_storage":{"uri":"x"}}), Reason::NotInline),
            (json!("dw-native-external-payload-v1:{}"), Reason::NotInline),
            (json!("dw-external-payload:v1:abc"), Reason::NotInline),
            (small["blob"].clone(), Reason::NotInline),
            (json!({"codec":"avro","blob":"wwHioz3/VYAiNw=="}), Reason::NotValue),
            (json!({"codec":"avro","blob":"not base64"}), Reason::NotValue),
            (binary(&codec, &Payload::String("x".repeat(64))), Reason::PayloadOverBudget),
        ] {
            let mut answer = json!({"task": {"history_events": [{"payload": {"result": small.clone(), "other": payload.clone()}}]}});
            let bounds = Bounds { inline_bytes: 60, response_bytes: 1 << 20 };
            assert_eq!(convert(&mut answer, bounds, &codec), Err(reason), "{payload}");
        }
        // The Avro JSON envelope is held to the same bound as the binary.
        let text = binary(&codec, &Payload::String("x".repeat(30)));
        let binary_len = text["blob"].as_str().unwrap().len();
        let mut answer = json!({"task": {"arguments": text}});
        assert_eq!(convert(&mut answer, Bounds { inline_bytes: binary_len, response_bytes: 1 << 20 }, &codec), Err(Reason::PayloadOverBudget));
        // The binary text is bounded on its own, even when its Avro JSON
        // envelope would be shorter (printable bytes expand less than base64).
        let ascii = binary(&codec, &Payload::Bytes(vec![b'a'; 1000]));
        let blob_len = ascii["blob"].as_str().unwrap().len();
        let mut answer = json!({"task": {"arguments": ascii.clone()}});
        assert_eq!(convert(&mut answer, Bounds { inline_bytes: blob_len - 1, response_bytes: 1 << 20 }, &codec), Err(Reason::PayloadOverBudget));
        let mut answer = json!({"task": {"arguments": ascii}});
        assert_eq!(convert(&mut answer, Bounds { inline_bytes: blob_len, response_bytes: 1 << 20 }, &codec), Ok(1));
        assert!(answer.to_string().len() < blob_len, "{answer}");
        // Other codecs and plain JSON pass through.
        let mut answer = json!({"task": {"result": {"codec": "json", "blob": "{}"}, "memo": {"a": 1}}});
        assert_eq!(convert(&mut answer, WIDE, &codec), Ok(0));
        // A bare frame in a payload member is sent as an envelope.
        let mut answer = json!({"activity": {"exception": {"details": small["blob"], "message": "m"}}});
        assert_eq!(convert(&mut answer, WIDE, &codec), Ok(1));
        assert_eq!(answer["activity"]["exception"]["details"],
            json!({"codec":"avro-json","value":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}}));
    }

    #[test]
    fn compressed_pages_expand_and_compress_again() {
        for encoding in ["gzip", "deflate"] {
            let events: Vec<Value> = (0..60).map(|sequence| json!({"sequence": sequence, "payload": {"note": "λ"}})).collect();
            let mut answer = json!({"task": {"history_events": events.clone(), "next_history_page_token": null}});
            super::super::history_pages::compress(&mut answer["task"], Some(encoding)).unwrap();
            assert_eq!(answer["task"]["history_events"], json!([]));
            let expanded = expand_pages(&mut answer).unwrap();
            assert_eq!(answer["task"]["history_events"], json!(events));
            assert!(answer["task"].get("history_events_compressed").is_none());
            compress_pages(&mut answer, &expanded).unwrap();
            assert_eq!(answer["task"]["history_events_encoding"], encoding);
            let mut corrupt = answer.clone();
            corrupt["task"]["history_events_compressed"] = json!("AAAA");
            assert!(expand_pages(&mut corrupt).is_err());
        }
    }

    #[test]
    fn a_page_keeps_the_leading_events_that_fit() {
        let events: Vec<Value> = (0..4).map(|index| json!({"e": "x".repeat(10 * (index + 1))})).collect();
        let sizes: Vec<usize> = events.iter().map(|event| serde_json::to_vec(event).unwrap().len()).collect();
        let base = 100;
        let total = base + sizes.iter().map(|size| size + 1).sum::<usize>();
        assert_eq!(fitting_events(&events, total, total), Some(4));
        assert_eq!(fitting_events(&events, total, base + sizes[0] + 1 + sizes[1] + 1), Some(2));
        assert_eq!(fitting_events(&events, total, base + sizes[0]), None);
        assert_eq!(fitting_events(&events, total, base + sizes[0] + 1), Some(1));
    }

    #[test]
    fn every_fallback_label_is_exposed() {
        let fallbacks = Fallbacks::default();
        fallbacks.record(Surface::History, Reason::ResponseOverBudget);
        let mut text = String::new();
        fallbacks.append_exposition(&mut text);
        assert!(text.contains(&format!("{METRIC}{{surface=\"history\",reason=\"response_over_budget\"}} 1")));
        assert_eq!(text.lines().filter(|line| line.starts_with(METRIC)).count(), 36);
    }
}
