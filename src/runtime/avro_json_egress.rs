//! Optional Avro JSON arguments and trace origin on ordinary activity polls.
//! Neither projection changes the stored poll receipt.

use super::{
    Result, activity_deliveries::Delivery, avro_json_strict::{Decline, Reason}, cooperative::CLAIM_KEY,
    observability_context, store::now, worker_sessions::incarnation_digest,
};
use crate::codec::{OrderedValue, ValueCodec};
use chrono::{DateTime, Utc};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value, value::RawValue};
use std::{io, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

// Registration opt-in for the default-off activity-poll response projection.
pub(super) const CAPABILITY: &str = "avro_json_activity_arguments_v1";
/// The same projection, named for its map-order promise (Server #1794): each
/// map's members are in the order of the stored binary's entries. Version 1
/// projects the same way; this flag is how a worker knows it can rely on it.
pub(super) const CAPABILITY_V2: &str = "avro_json_activity_arguments_v2";
/// How long the check may take before the answer goes out in binary. The test
/// suites expect JSON, also on a busy machine, so a debug build waits longer.
pub(super) const AUTHORITY_TIMEOUT: Duration = Duration::from_millis(if cfg!(debug_assertions) { 5_000 } else { 100 });

pub(super) fn advertise(capabilities: &mut Value) {
    capabilities[CAPABILITY] = serde_json::json!({"supported": true, "version": 1});
    capabilities[CAPABILITY_V2] = serde_json::json!({"supported": true, "version": 2});
}

/// Whether a flat capability flag asks for this projection, in either version.
pub(super) fn is_flag(flag: &Value) -> bool {
    flag == CAPABILITY || flag == CAPABILITY_V2
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static AFTER_ENCODE: (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

#[derive(Clone, Copy)]
pub(super) struct Budget {
    binary_bytes: usize,
    envelope_bytes: usize,
    response_bytes: usize,
}

impl Budget {
    pub(super) fn activity_poll(
        payload_limit: usize,
        inline_limit: Option<usize>,
        response_growth: usize,
    ) -> Self {
        let inline_bytes = inline_limit.map_or(payload_limit, |limit| limit.min(payload_limit));
        Self {
            binary_bytes: inline_bytes,
            envelope_bytes: inline_bytes,
            response_bytes: payload_limit.saturating_sub(response_growth),
        }
    }
}

fn valid_registration_token(token: &str) -> bool {
    token.len() == 32
        && token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn registration_token(body: &Value) -> Option<&str> {
    body["registration_token"]
        .as_str()
        .filter(|token| valid_registration_token(token))
}

#[derive(Clone, Copy)]
pub(super) struct Projection {
    pub(super) avro: bool,
    pub(super) trace: bool,
}

struct Claim<'a> {
    task: &'a str,
    run: &'a str,
    activity: &'a str,
    owner: &'a str,
    namespace: &'a str,
    queue: &'a str,
    delivery: &'a str,
    attempt: i64,
    deadline: DateTime<Utc>,
    provisional: bool,
}

impl<'a> Claim<'a> {
    fn from_response(answer: &'a Value) -> Option<Self> {
        if answer["poll_status"] != "leased" {
            return None;
        }
        let task = &answer["task"];
        Some(Self {
            task: task["task_id"].as_str()?,
            run: task["run_id"].as_str()?,
            activity: task["activity_execution_id"].as_str()?,
            owner: task["lease_owner"].as_str()?,
            namespace: task["namespace"].as_str()?,
            queue: task["task_queue"].as_str()?,
            delivery: task["activity_attempt_id"].as_str()?,
            attempt: task["attempt_number"].as_i64()?,
            deadline: DateTime::parse_from_rfc3339(task["lease_expires_at"].as_str()?)
                .ok()?
                .to_utc(),
            provisional: task["admission_required"] == true,
        })
    }
}

fn binary_arguments(answer: &Value, limit: usize) -> Option<&str> {
    let arguments = answer["task"]["arguments"].as_object()?;
    if arguments.len() != 2 || arguments.get("codec")?.as_str()? != "avro" {
        return None;
    }
    arguments
        .get("blob")?
        .as_str()
        .filter(|blob| blob.len() <= limit)
}

fn opted_in(capabilities: &Value) -> bool {
    capabilities
        .as_array()
        .is_some_and(|flags| flags.iter().any(is_flag))
}

struct Authority {
    avro: bool,
    origin: Option<String>,
}

store_methods! {
    // Both representations use the same snapshot of the lease and incarnation.
    // The read also checks the provisional delivery ID or the running attempt.
    async fn activity_response_authority(
        &self, claim: &Claim<'_>, token: &str, blob: Option<&str>, want_trace: bool,
    ) -> Result<Option<Authority>> {
        if claim.namespace != self.namespace.as_ref() { return Ok(None); }
        let row = Self::query(
            "SELECT t.lease_expires_at,t.attempt_count,t.payload,a.arguments,a.status AS activity_status,
                    p.id AS running_attempt,w.status,w.capabilities,w.last_heartbeat_at,o.trace_parent
             FROM workflow_tasks t
             JOIN workflow_runs r ON r.id=t.workflow_run_id AND r.namespace=t.namespace
             JOIN activity_executions a ON a.workflow_run_id=r.id
             JOIN workflow_worker_registrations w ON w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.task_queue=t.queue
             JOIN dw_worker_registration_incarnations i ON i.namespace=w.namespace AND i.worker_id=w.worker_id
             LEFT JOIN activity_attempts p ON p.id=a.current_attempt_id AND p.workflow_task_id=t.id
               AND p.activity_execution_id=a.id AND p.workflow_run_id=r.id AND p.lease_owner=t.lease_owner
               AND p.attempt_number=t.attempt_count AND p.status='running' AND p.lease_expires_at=t.lease_expires_at
             LEFT JOIN dw_run_trace_origins o ON o.workflow_run_id=r.id
             WHERE t.namespace=$1 AND t.id=$2 AND r.id=$3 AND t.lease_owner=$4
               AND a.id=$5 AND i.token=$6 AND i.status='active' AND t.queue=$7
               AND t.status='leased' AND t.task_type='activity'",
        ).bind(self.namespace.as_ref()).bind(claim.task).bind(claim.run).bind(claim.owner)
            .bind(claim.activity).bind(token).bind(claim.queue).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(None); };
        if !super::worker_poll_fence::WorkerPollFence::fresh::<DB>(&row, self.worker_stale_after_seconds)?
            || DB::optional_instant(&row, "lease_expires_at")? != Some(claim.deadline)
            || claim.deadline <= now()
        {
            return Ok(None);
        }
        let payload = DB::document_row(&row, "payload")?;
        let immutable = &payload[CLAIM_KEY];
        let attempt = DB::number(&row, "attempt_count")?;
        let status = DB::string(&row, "activity_status")?;
        let live = if claim.provisional {
            status == "pending" && attempt.checked_add(1) == Some(claim.attempt)
                && Delivery::read(&payload)?.is_some_and(|delivery| {
                    !delivery.admitted && delivery.attempt_id == claim.delivery && delivery.matches_registration(token)
                })
        } else {
            status == "running" && attempt == claim.attempt
                && DB::optional_string(&row, "running_attempt")?.as_deref() == Some(claim.delivery)
        };
        if !live || payload["activity_execution_id"] != claim.activity {
            return Ok(None);
        }
        let origin = if want_trace && immutable[observability_context::ACTIVITY_GRANT] == incarnation_digest(token) {
            DB::optional_string(&row, "trace_parent")?.filter(|parent| observability_context::valid_parent(parent))
        } else {
            None
        };
        let avro = claim.provisional && opted_in(&immutable["capabilities"])
            && DB::optional_document_row(&row, "capabilities")?.as_ref().is_some_and(opted_in)
            && DB::optional_string(&row, "arguments")?.as_deref() == blob;
        Ok(Some(Authority { avro, origin }))
    }

    pub(super) async fn project_activity_response(
        &self, answer: &Arc<Value>, token: &str, projection: Projection, codec: Arc<Semaphore>, budget: Budget,
    ) -> Option<Vec<u8>> {
        if !valid_registration_token(token) { return None; }
        let claim = Claim::from_response(answer)?;
        let claim = &claim;
        let authority = |blob, trace| async move {
            tokio::time::timeout(AUTHORITY_TIMEOUT, self.activity_response_authority(claim, token, blob, trace))
                .await.ok()?.ok()?
        };
        if projection.avro && claim.provisional
            && let Some(blob) = binary_arguments(answer, budget.binary_bytes)
            && authority(Some(blob), false).await.is_some_and(|active| active.avro)
            && let Ok(permit) = codec.clone().try_acquire_owned()
        {
            let response = Arc::clone(answer);
            let rendered = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                render(&response, binary_arguments(&response, budget.binary_bytes)?, budget, projection.trace)
            }).await.ok().flatten();
            #[cfg(test)]
            if let Ok((encoded, resume)) = AFTER_ENCODE.try_with(Clone::clone) {
                encoded.notify_one();
                resume.notified().await;
            }
            if let Some(mut bytes) = rendered
                && let Some(active) = authority(Some(blob), projection.trace).await.filter(|active| active.avro)
            {
                if let Some(parent) = active.origin {
                    append_origin(&mut bytes, &parent, budget.response_bytes);
                }
                return Some(bytes);
            }
        }
        if !projection.trace {
            return None;
        }
        // Encode the binary fallback before checking trace authority as well.
        let permit = codec.try_acquire_owned().ok()?;
        let response = Arc::clone(answer);
        let mut bytes = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            render_response(&response, &response["task"], budget.response_bytes, true)
        }).await.ok()??;
        let parent = authority(None, true).await?.origin?;
        append_origin(&mut bytes, &parent, budget.response_bytes).then_some(bytes)
    }

    /// Avro JSON arguments for a strict registration, or why none can be
    /// sent. Every path that would fall back to binary for an ordinary
    /// opted-in worker is a decline here.
    pub(super) async fn project_strict_activity_response(
        &self, answer: &Arc<Value>, token: &str, trace: bool, codec: Arc<Semaphore>, budget: Budget,
        response_growth: usize,
    ) -> std::result::Result<Vec<u8>, Decline> {
        if !valid_registration_token(token) { return Err(Decline::Transient); }
        let claim = Claim::from_response(answer).ok_or(Decline::Transient)?;
        if !claim.provisional { return Err(Decline::Transient); }
        let blob = binary_arguments(answer, usize::MAX);
        // An activity that was started without input has no arguments.
        if blob.is_none() && answer["task"].get("arguments").is_some() { return Err(Decline::Deterministic(Reason::NotInline)); }
        if blob.is_some_and(|blob| blob.len() > budget.binary_bytes) { return Err(Decline::Deterministic(Reason::ArgumentsOverBudget)); }
        let claim = &claim;
        let authority = |trace| async move {
            tokio::time::timeout(AUTHORITY_TIMEOUT, self.activity_response_authority(claim, token, blob, trace))
                .await.ok()?.ok()?
        };
        if !authority(false).await.is_some_and(|active| active.avro) {
            return Err(Decline::Transient);
        }
        let permit = codec.try_acquire_owned().map_err(|_| Decline::Transient)?;
        let response = Arc::clone(answer);
        let mut bytes = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            render_strict(&response, binary_arguments(&response, usize::MAX), budget, response_growth, trace)
        }).await.map_err(|_| Decline::Transient)??;
        #[cfg(test)]
        if let Ok((encoded, resume)) = AFTER_ENCODE.try_with(Clone::clone) {
            encoded.notify_one();
            resume.notified().await;
        }
        let active = authority(trace).await.filter(|active| active.avro).ok_or(Decline::Transient)?;
        if let Some(parent) = active.origin {
            append_origin(&mut bytes, &parent, budget.response_bytes);
        }
        Ok(bytes)
    }
}

/// A strict worker's response: the same projection, authority reads and
/// bounds, classified instead of falling back to binary (Server #1598). An
/// overrun that fits the payload ceiling but not the room the worker's
/// capability-digest headers leave is `response_over_budget`; any other
/// overrun is `arguments_over_budget`.
fn render_strict(
    answer: &Value, blob: Option<&str>, budget: Budget, response_growth: usize, trace: bool,
) -> std::result::Result<Vec<u8>, Decline> {
    let over = |fits_without_growth: bool| {
        Decline::Deterministic(if fits_without_growth && response_growth > 0 {
            Reason::ResponseOverBudget
        } else {
            Reason::ArgumentsOverBudget
        })
    };
    let ceiling = budget.response_bytes.saturating_add(response_growth);
    let Some(blob) = blob else {
        return render_response(answer, &answer["task"], budget.response_bytes, trace).ok_or_else(|| over(false));
    };
    let codec = ValueCodec::new().map_err(|_| Decline::Transient)?;
    codec.validate_inline_v1_structure(blob).map_err(|_| Decline::Deterministic(Reason::NotValue))?;
    let datum = codec.decode_ordered(blob).map_err(|_| Decline::Deterministic(Reason::NotValue))?;
    let envelope = bounded_json(
        &Envelope {
            codec: "avro-json",
            value: Datum(&datum),
        },
        budget.envelope_bytes,
    )
    .ok_or(Decline::Deterministic(Reason::ArgumentsOverBudget))?;
    if envelope.len() > budget.response_bytes {
        return Err(over(envelope.len() <= ceiling));
    }
    let envelope = String::from_utf8(envelope)
        .ok()
        .and_then(|text| RawValue::from_string(text).ok())
        .ok_or(Decline::Transient)?;
    let members = answer["task"].as_object().ok_or(Decline::Transient)?;
    let task = Replace {
        members,
        field: "arguments",
        value: &*envelope,
        last: false,
    };
    render_response(answer, &task, budget.response_bytes, trace)
        .ok_or_else(|| over(render_response(answer, &task, ceiling, trace).is_some()))
}

fn render(answer: &Value, blob: &str, budget: Budget, trace: bool) -> Option<Vec<u8>> {
    let codec = ValueCodec::new().ok()?;
    // Verify a complete inline Value before allocating its array/map representation.
    codec.validate_inline_v1_structure(blob).ok()?;
    let datum = codec.decode_ordered(blob).ok()?;
    let envelope = bounded_json(
        &Envelope {
            codec: "avro-json",
            value: Datum(&datum),
        },
        budget.envelope_bytes.min(budget.response_bytes),
    )?;
    let envelope = RawValue::from_string(String::from_utf8(envelope).ok()?).ok()?;
    let task = Replace {
        members: answer["task"].as_object()?,
        field: "arguments",
        value: &*envelope,
        last: false,
    };
    render_response(answer, &task, budget.response_bytes, trace)
}

fn render_response(
    answer: &Value,
    task: &impl Serialize,
    limit: usize,
    trace: bool,
) -> Option<Vec<u8>> {
    let members = answer.as_object()?;
    let task_members = members.get("task")?.as_object()?;
    if task_members.is_empty() || task_members.contains_key(observability_context::FIELD) {
        return None;
    }
    // Replace writes its selected field last, so the closing pair belongs to
    // the task map and the response map. Reserve the existing digest growth.
    bounded_json(
        &Replace {
            members,
            field: "task",
            value: task,
            last: trace,
        },
        limit,
    )
}

fn append_origin(bytes: &mut Vec<u8>, parent: &str, limit: usize) -> bool {
    const KEY: &[u8] = b",\"observability_context\":";
    let Ok(origin) = serde_json::to_vec(&observability_context::envelope(parent)) else {
        return false;
    };
    if !bytes.ends_with(b"}}") || KEY.len() + origin.len() > limit.saturating_sub(bytes.len()) {
        return false;
    }
    bytes.truncate(bytes.len() - 2);
    bytes.extend_from_slice(KEY);
    bytes.extend_from_slice(&origin);
    bytes.extend_from_slice(b"}}");
    true
}

#[derive(Serialize)]
pub(super) struct Envelope<'a> {
    codec: &'static str,
    value: Datum<'a>,
}

impl<'a> Envelope<'a> {
    pub(super) fn avro_json(datum: &'a OrderedValue) -> Self {
        Self { codec: "avro-json", value: Datum(datum) }
    }
}

struct Replace<'a, T: ?Sized> {
    members: &'a Map<String, Value>,
    field: &'static str,
    value: &'a T,
    last: bool,
}

impl<T: Serialize + ?Sized> Serialize for Replace<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.members.len()))?;
        for (key, value) in self.members {
            if key != self.field {
                // Measured as sent: a capabilities slot as its text (#1916).
                map.serialize_entry(key, &super::capabilities_digest::Spliced(value))?;
            } else if !self.last {
                map.serialize_entry(key, self.value)?;
            }
        }
        if self.last {
            map.serialize_entry(self.field, self.value)?;
        }
        map.end()
    }
}

struct Datum<'a>(&'a OrderedValue);
struct Union<'a>(&'a OrderedValue);
struct Member<'a, T: ?Sized>(&'static str, &'a T);

impl<T: Serialize + ?Sized> Serialize for Member<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(self.0, self.1)?;
        map.end()
    }
}

impl Serialize for Datum<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        Member("value", &Union(self.0)).serialize(serializer)
    }
}

impl Serialize for Union<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        macro_rules! branch {
            ($name:literal, $field:literal, $value:expr) => {
                Member(
                    concat!("durable_workflow.protocol.", $name),
                    &Member($field, $value),
                )
                .serialize(serializer)
            };
        }
        match self.0 {
            OrderedValue::Null => serializer.serialize_none(),
            OrderedValue::Boolean(value) => branch!("BooleanValue", "boolean", value),
            OrderedValue::Long(value) => branch!("LongValue", "long", value),
            OrderedValue::Double(value) => branch!("DoubleValue", "double", value),
            OrderedValue::Bytes(value) => {
                let text: String = value.iter().copied().map(char::from).collect();
                branch!("BytesValue", "bytes", &text)
            }
            OrderedValue::String(value) => branch!("StringValue", "string", value),
            OrderedValue::Array(value) => branch!("ArrayValue", "items", &Items(value)),
            OrderedValue::Map(value) => branch!("MapValue", "entries", &Entries(value)),
        }
    }
}

struct Items<'a>(&'a [OrderedValue]);
struct Entries<'a>(&'a [(String, OrderedValue)]);

impl Serialize for Items<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(Datum))
    }
}

impl Serialize for Entries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, Datum(value))))
    }
}

struct Output {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("Avro JSON response exceeds budget"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn bounded_json(body: &impl Serialize, limit: usize) -> Option<Vec<u8>> {
    let mut output = Output {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut output, body).ok()?;
    Some(output.bytes)
}

#[cfg(test)]
pub(crate) fn test_avro_json_text(datum: &OrderedValue) -> String {
    let envelope = serde_json::to_value(Envelope::avro_json(datum)).unwrap();
    assert_eq!(envelope["codec"], "avro-json");
    serde_json::to_string(&envelope["value"]).unwrap()
}

#[cfg(test)]
mod formal_vectors {
    use super::*;

    /// Server #1840: egress writes the Lean model's Avro JSON for every
    /// valid vector's frame, member order included. Both sides go through
    /// serde_json (which keeps member order) so string escapes and number
    /// spellings compare by value.
    #[test]
    fn egress_writes_the_models_avro_json() {
        let codec = crate::codec::ValueCodec::new().unwrap();
        let normalize = |text: &str| {
            let mut reader = serde_json::Deserializer::from_str(text);
            reader.disable_recursion_limit();
            serde_json::to_string(&<Value as serde::Deserialize>::deserialize(&mut reader).unwrap()).unwrap()
        };
        // Deep vectors get the stack the runtime's own threads have.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                for case in crate::codec::formal_vectors::vectors().valid {
                    let datum = codec.decode_ordered(&case.wire_base64).unwrap_or_else(|error| panic!("{}: {error}", case.id));
                    let envelope = serde_json::to_value(Envelope::avro_json(&datum)).unwrap();
                    assert_eq!(envelope["codec"], "avro-json", "{}", case.id);
                    let egress = serde_json::to_string(&envelope["value"]).unwrap();
                    assert_eq!(egress, normalize(&case.avro_json), "{}", case.id);
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{QueryTaskConfig, store::Store};
    use serde_json::json;
    use sqlx::Sqlite;
    use std::collections::BTreeMap;

    const TEST_BUDGET: Budget = Budget {
        binary_bytes: 16 * 1024,
        envelope_bytes: 16 * 1024,
        response_bytes: 32 * 1024,
    };

    type TestStore = Store<Sqlite>;

    fn poll_body(id: &str) -> Value {
        json!({
            "worker_id":"activity-worker", "task_queue":"egress",
            "timeout_seconds":0, "poll_request_id":id,
        })
    }

    async fn register(store: &TestStore, provisional: bool, avro_json: bool) -> String {
        let mut capabilities = Vec::new();
        if provisional {
            capabilities.push(super::super::activity_deliveries::CAPABILITY);
        }
        if avro_json {
            capabilities.push(CAPABILITY);
        }
        let registration = store
            .register(
                json!({
                    "worker_id":"activity-worker","task_queue":"egress","runtime":"rust",
                    "supported_workflow_types":["echo"],"supported_activity_types":["echo"],
                    "capabilities":capabilities,
                }),
                &QueryTaskConfig::default())
            .await
            .unwrap();
        registration["registration_token"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn schedule(store: &TestStore, workflow_id: &str, blob: &str) {
        let empty = ValueCodec::new()
            .unwrap()
            .encode_ordered_value(&OrderedValue::Array(vec![]))
            .unwrap();
        store
            .start(
                json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":"egress",
                "input":{"codec":"avro","blob":empty}}),
                BTreeMap::new(),
                None,
                None,
            )
            .await
            .unwrap();
        let workflow = store
            .poll(poll_body(workflow_id), "workflow", "1.20")
            .await
            .unwrap();
        let task = &workflow["task"];
        let command = json!({"type":"schedule_activity","activity_type":"echo",
            "arguments":{"codec":"avro","blob":blob},"schedule_to_start_timeout":600});
        let result = store.complete_or_checkpoint(
            task["task_id"].as_str().unwrap(),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"commands":[command]}),
            Arc::new(Semaphore::new(1)), Default::default(), None,
            super::super::carried_polls::Config {protocol:None,pages:Default::default(),default_wait:30},
            Default::default(), None).await.unwrap();
        assert_eq!(result["recorded"], true);
    }

    async fn activity_poll(store: &TestStore, id: &str) -> Arc<Value> {
        let answer = store.poll(poll_body(id), "activity", "1.20").await.unwrap();
        assert_eq!(answer["poll_status"], "leased");
        Arc::new(answer)
    }

    async fn response(
        store: &TestStore,
        binary: &Arc<Value>,
        token: Option<&str>,
        budget: Budget,
    ) -> Vec<u8> {
        let projected = if let Some(token) = token {
            store
                .project_activity_response(
                    binary,
                    token,
                    Projection {
                        avro: true,
                        trace: false,
                    },
                    Arc::new(Semaphore::new(1)),
                    budget,
                )
                .await
        } else {
            None
        };
        projected.unwrap_or_else(|| serde_json::to_vec(binary.as_ref()).unwrap())
    }

    #[test]
    fn trace_origin_fits_only_within_the_final_response_budget() {
        let parent = "00-741253e8cf144663995c41f074e0a112-5bd535fb17ed42af-01";
        let answer =
            json!({"task":{"arguments":{"codec":"avro","blob":"example"}},"server_time":"example"});
        let original =
            render_response(&answer, &answer["task"], TEST_BUDGET.response_bytes, true).unwrap();
        let mut traced = original.clone();
        assert!(append_origin(
            &mut traced,
            parent,
            TEST_BUDGET.response_bytes
        ));
        let mut exact = original.clone();
        assert!(append_origin(&mut exact, parent, traced.len()));
        assert_eq!(exact, traced);
        let mut too_small = original.clone();
        assert!(!append_origin(&mut too_small, parent, traced.len() - 1));
        assert_eq!(too_small, original);
        let mut expected = answer;
        expected["task"][observability_context::FIELD] = observability_context::envelope(parent);
        assert_eq!(serde_json::from_slice::<Value>(&traced).unwrap(), expected);
    }

    #[test]
    fn encodes_all_value_branches_with_the_existing_binary_type_semantics() {
        let codec = ValueCodec::new().unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/Fixtures/Codec/avro-json-value-v1.json"
        ))
        .unwrap();
        for case in fixture["valid"].as_array().unwrap() {
            let wire = case["wire_base64"].as_str().unwrap();
            let datum = codec.decode_ordered(wire).unwrap();
            let encoded = bounded_json(&Datum(&datum), TEST_BUDGET.envelope_bytes).unwrap();
            let canonical = codec
                .transcode_avro_json(&encoded, TEST_BUDGET.binary_bytes)
                .unwrap();
            assert_eq!(canonical, wire, "{}", case["id"]);
        }
    }

    /// Server #1598: every path that falls back to binary for an ordinary
    /// worker is a classified decline for a strict one, and a transient
    /// decline leaves the task available to the next poll.
    #[tokio::test]
    async fn strict_projection_declines_instead_of_falling_back_to_binary() {
        use super::super::avro_json_strict::{Limits, mark};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strict.sqlite");
        let store = TestStore::new(super::super::sqlite::open(path.to_str().unwrap()).await.unwrap());
        let token = register(&store, true, true).await;
        let codec = ValueCodec::new().unwrap();
        let blob = codec.encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Bytes(vec![0xff; 64])])).unwrap();
        schedule(&store, "strict", &blob).await;
        let first = activity_poll(&store, "strict-poll").await;
        let strict_grown = |answer: Arc<Value>, permits: usize, budget: Budget, growth: usize| {
            let store = &store;
            let token = token.clone();
            async move { store.project_strict_activity_response(&answer, &token, false, Arc::new(Semaphore::new(permits)), budget, growth).await }
        };
        let strict = |answer: Arc<Value>, permits: usize, budget: Budget| strict_grown(answer, permits, budget, 0);
        // Codec contention is transient.
        assert_eq!(strict(Arc::clone(&first), 0, TEST_BUDGET).await, Err(Decline::Transient));
        // A projection over any bound is deterministic.
        for budget in [
            Budget { binary_bytes: blob.len() - 1, ..TEST_BUDGET },
            Budget { envelope_bytes: 64, ..TEST_BUDGET },
            Budget { response_bytes: 512, ..TEST_BUDGET },
        ] {
            assert_eq!(strict(Arc::clone(&first), 1, budget).await, Err(Decline::Deterministic(Reason::ArgumentsOverBudget)));
        }
        // A non-inline envelope and a binary that is not a Value.
        let mut external = (*first).clone();
        external["task"]["arguments"] = serde_json::json!({"codec":"avro","external_payload":{"id":"x"}});
        assert_eq!(strict(Arc::new(external), 1, TEST_BUDGET).await, Err(Decline::Deterministic(Reason::NotInline)));
        let mut garbage = (*first).clone();
        garbage["task"]["arguments"]["blob"] = serde_json::json!("AAAA");
        assert_eq!(strict(Arc::new(garbage), 1, TEST_BUDGET).await, Err(Decline::Transient),
            "a blob other than the stored arguments fails the authority read");
        let projected = strict(Arc::clone(&first), 1, TEST_BUDGET).await.unwrap();
        // A response that fits the payload ceiling but not the room left by
        // the worker's capability-digest headers has its own reason.
        let tight = Budget { response_bytes: projected.len() - 1, ..TEST_BUDGET };
        assert_eq!(strict_grown(Arc::clone(&first), 1, tight, 1).await, Err(Decline::Deterministic(Reason::ResponseOverBudget)));
        assert_eq!(strict(Arc::clone(&first), 1, tight).await, Err(Decline::Deterministic(Reason::ArgumentsOverBudget)));
        // An overrun the digest headers do not explain stays an arguments overrun.
        let short = Budget { response_bytes: projected.len() - 64, ..TEST_BUDGET };
        assert_eq!(strict_grown(Arc::clone(&first), 1, short, 1).await, Err(Decline::Deterministic(Reason::ArgumentsOverBudget)));
        let projected: Value = serde_json::from_slice(&projected).unwrap();
        assert_eq!(projected["task"]["arguments"]["codec"], "avro-json");

        // A transient decline returns the delivery unmarked and forgets the
        // poll receipt: the same request ID polls afresh and claims it again.
        store.decline_strict_activity_delivery(&first["task"], &token, Some("strict-poll"), None).await.unwrap();
        let again = activity_poll(&store, "strict-poll").await;
        assert_eq!(again["task"]["task_id"], first["task"]["task_id"]);
        assert_ne!(again["task"]["activity_attempt_id"], first["task"]["activity_attempt_id"]);
        assert_eq!(again["task"]["attempt_number"], first["task"]["attempt_number"], "no attempt was spent");
        // A deterministic decline marks the task it returns.
        let limits = Limits::new(TEST_BUDGET.response_bytes, Some(TEST_BUDGET.binary_bytes));
        store.decline_strict_activity_delivery(&again["task"], &token, Some("strict-poll"),
            Some((super::super::avro_json_strict::MARK_KEY, mark(Reason::ArgumentsOverBudget, limits)))).await.unwrap();
        let marks = store.strict_marks(None, Some("egress")).await.unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].1[super::super::avro_json_strict::MARK_KEY]["reason"], "arguments_over_budget");
        assert!(super::super::avro_json_strict::skips(&marks[0].1, limits));
    }

    #[tokio::test]
    async fn projects_only_the_current_opted_in_provisional_activity_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.sqlite");
        let connection = super::super::sqlite::open(path.to_str().unwrap())
            .await
            .unwrap();
        let store = TestStore::new(connection);
        let original = register(&store, true, true).await;
        let values = OrderedValue::Array(vec![OrderedValue::Map(vec![
            ("z".into(), OrderedValue::Long(i64::MAX)),
            ("a".into(), OrderedValue::Double(-0.0)),
            (
                "bytes".into(),
                OrderedValue::Bytes(vec![0, 0x7f, 0x80, 0xff]),
            ),
        ])]);
        let codec = ValueCodec::new().unwrap();
        let blob = codec.encode_ordered_value(&values).unwrap();
        schedule(&store, "incarnation", &blob).await;

        let first = activity_poll(&store, "first").await;
        assert_eq!(first["task"]["admission_required"], true);
        let binary = serde_json::to_vec(first.as_ref()).unwrap();
        let projected = response(&store, &first, Some(&original), TEST_BUDGET).await;
        let mut json: Value = serde_json::from_slice(&projected).unwrap();
        assert_eq!(json["task"]["arguments"]["codec"], "avro-json");
        let encoded = serde_json::to_vec(&json["task"]["arguments"]["value"]).unwrap();
        let canonical = codec
            .transcode_avro_json(&encoded, TEST_BUDGET.binary_bytes)
            .unwrap();
        assert_eq!(
            codec.decode(&canonical).unwrap(),
            codec.decode(&blob).unwrap()
        );
        let items = &json["task"]["arguments"]["value"]["value"]["durable_workflow.protocol.ArrayValue"]
            ["items"];
        let entries = items[0]["value"]["durable_workflow.protocol.MapValue"]["entries"]
            .as_object()
            .unwrap();
        assert_eq!(
            entries.keys().map(String::as_str).collect::<Vec<_>>(),
            ["z", "a", "bytes"]
        );
        assert!(
            std::str::from_utf8(&projected)
                .unwrap()
                .contains("9223372036854775807")
        );
        assert!(std::str::from_utf8(&projected).unwrap().contains("-0.0"));
        json["task"]["arguments"] = first["task"]["arguments"].clone();
        // The projection writes the capabilities slot as its text (#1916).
        let sent = serde_json::to_vec(&super::super::capabilities_digest::Spliced(&first)).unwrap();
        assert_eq!(json, serde_json::from_slice::<Value>(&sent).unwrap());

        assert_eq!(response(&store, &first, None, TEST_BUDGET).await, binary);
        assert_eq!(
            response(
                &store,
                &first,
                Some("00000000000000000000000000000000"),
                TEST_BUDGET
            )
            .await,
            binary
        );
        let replay = activity_poll(&store, "first").await;
        assert_eq!(replay["task"], first["task"]);
        assert_eq!(replay["poll_status"], first["poll_status"]);
        let allowed_namespace = store.in_namespace("other");
        assert_eq!(
            response(&allowed_namespace, &first, Some(&original), TEST_BUDGET).await,
            binary
        );

        for (change, restore) in [
            (
                "UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00'",
                "UPDATE workflow_worker_registrations SET last_heartbeat_at=CURRENT_TIMESTAMP",
            ),
            (
                "UPDATE workflow_worker_registrations SET task_queue='changed'",
                "UPDATE workflow_worker_registrations SET task_queue='egress'",
            ),
            (
                "UPDATE dw_worker_registration_incarnations SET status='deregistered',finished_at=CURRENT_TIMESTAMP,recovered_workflow_task_count=0",
                "UPDATE dw_worker_registration_incarnations SET status='active',finished_at=NULL,recovered_workflow_task_count=NULL",
            ),
        ] {
            sqlx::query(change).execute(&store.pool).await.unwrap();
            assert_eq!(
                response(&store, &first, Some(&original), TEST_BUDGET).await,
                binary
            );
            sqlx::query(restore).execute(&store.pool).await.unwrap();
        }

        let replacement = register(&store, true, true).await;
        assert!(original != replacement);
        // A fresh registration with the same worker ID and routing does not
        // acquire the old delivery's authority before it polls.
        assert_eq!(
            response(&store, &first, Some(&original), TEST_BUDGET).await,
            binary
        );
        assert_eq!(
            response(&store, &first, Some(&replacement), TEST_BUDGET).await,
            binary
        );
        let second = activity_poll(&store, "second").await;
        assert_eq!(second["task"]["task_id"], first["task"]["task_id"]);
        assert_eq!(
            second["task"]["attempt_number"],
            first["task"]["attempt_number"]
        );
        assert_ne!(
            second["task"]["activity_attempt_id"],
            first["task"]["activity_attempt_id"]
        );
        let projected = response(&store, &second, Some(&replacement), TEST_BUDGET).await;
        let json: Value = serde_json::from_slice(&projected).unwrap();
        assert_eq!(json["task"]["arguments"]["codec"], "avro-json");
        assert_eq!(
            response(&store, &first, Some(&replacement), TEST_BUDGET).await,
            binary
        );

        let no_avro_json = register(&store, true, false).await;
        let third = activity_poll(&store, "third").await;
        assert_eq!(third["task"]["admission_required"], true);
        assert_eq!(
            response(&store, &third, Some(&no_avro_json), TEST_BUDGET).await,
            serde_json::to_vec(third.as_ref()).unwrap()
        );

        let legacy = register(&store, false, false).await;
        let fourth = activity_poll(&store, "fourth").await;
        assert!(fourth["task"].get("admission_required").is_none());
        assert_eq!(
            response(&store, &fourth, Some(&legacy), TEST_BUDGET).await,
            serde_json::to_vec(fourth.as_ref()).unwrap()
        );
        store.close().await;
    }

    #[tokio::test]
    async fn bounds_both_projected_envelope_and_response_and_preserves_the_binary_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.sqlite");
        let connection = super::super::sqlite::open(path.to_str().unwrap())
            .await
            .unwrap();
        let store = TestStore::new(connection);
        let token = register(&store, true, true).await;
        let blob = ValueCodec::new()
            .unwrap()
            .encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Bytes(vec![
                0;
                800
            ])]))
            .unwrap();
        schedule(&store, "budget", &blob).await;
        let first = activity_poll(&store, "budget-result").await;
        let binary = serde_json::to_vec(first.as_ref()).unwrap();
        let projected = response(&store, &first, Some(&token), TEST_BUDGET).await;
        let json: Value = serde_json::from_slice(&projected).unwrap();
        assert_eq!(json["task"]["arguments"]["codec"], "avro-json");
        let envelope_bytes = serde_json::to_vec(&json["task"]["arguments"])
            .unwrap()
            .len();
        assert!(envelope_bytes > blob.len());
        assert!(projected.len() > binary.len());

        let exact = Budget {
            binary_bytes: blob.len(),
            envelope_bytes,
            response_bytes: projected.len(),
        };
        assert_eq!(
            response(&store, &first, Some(&token), exact).await,
            projected
        );
        for too_small in [
            Budget {
                binary_bytes: exact.binary_bytes - 1,
                ..exact
            },
            Budget {
                envelope_bytes: exact.envelope_bytes - 1,
                ..exact
            },
            Budget {
                response_bytes: exact.response_bytes - 1,
                ..exact
            },
        ] {
            assert_eq!(
                response(&store, &first, Some(&token), too_small).await,
                binary
            );
        }
        let exhausted = Arc::new(Semaphore::new(0));
        assert!(
            store
                .project_activity_response(
                    &first,
                    &token,
                    Projection {
                        avro: true,
                        trace: false
                    },
                    exhausted,
                    exact
                )
                .await
                .is_none()
        );
        let replay = activity_poll(&store, "budget-result").await;
        assert_eq!(replay["task"], first["task"]);
        assert_eq!(replay["poll_status"], first["poll_status"]);

        let row: (String, i64) =
            sqlx::query_as("SELECT payload,attempt_count FROM workflow_tasks WHERE id=$1")
                .bind(first["task"]["task_id"].as_str().unwrap())
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(row.1, 0);
        assert!(!row.0.contains("avro-json"));
        let receipts: Vec<String> =
            sqlx::query_scalar("SELECT response FROM dw_poll_receipts WHERE task_id=$1")
                .bind(first["task"]["task_id"].as_str().unwrap())
                .fetch_all(&store.pool)
                .await
                .unwrap();
        assert_eq!(receipts.len(), 1);
        assert!(receipts[0].contains(&blob));
        assert!(!receipts[0].contains("avro-json"));
        store.close().await;
    }
}
