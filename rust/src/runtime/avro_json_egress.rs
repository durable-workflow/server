//! Optional projection of a provisional activity poll's inline arguments.
//! The lease and its stored poll receipt remain in the binary representation.

use super::{Result, activity_deliveries::Delivery, cooperative::CLAIM_KEY, store::now};
use crate::codec::{OrderedValue, ValueCodec};
use chrono::{DateTime, Utc};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value, value::RawValue};
use std::{io, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

// Registration opt-in for the default-off activity-poll response projection.
pub(super) const CAPABILITY: &str = "avro_json_activity_arguments_v1";
const AUTHORITY_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) fn advertise(capabilities: &mut Value) {
    capabilities[CAPABILITY] = serde_json::json!({"supported": true, "version": 1});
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
    blob: &'a str,
}

impl<'a> Claim<'a> {
    fn from_response(answer: &'a Value, binary_bytes: usize) -> Option<Self> {
        let task = &answer["task"];
        if answer["poll_status"] != "leased" || task["admission_required"] != true {
            return None;
        }
        let arguments = task["arguments"].as_object()?;
        if arguments.len() != 2 || arguments.get("codec")?.as_str()? != "avro" {
            return None;
        }
        let blob = arguments.get("blob")?.as_str()?;
        if blob.len() > binary_bytes {
            return None;
        }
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
            blob,
        })
    }
}

fn opted_in(capabilities: &Value) -> bool {
    capabilities
        .as_array()
        .is_some_and(|flags| flags.iter().any(|flag| flag == CAPABILITY))
}

store_methods! {
    /// A replacement can take over the same task and provisional attempt
    /// number. Match both its unique delivery ID and its granting incarnation.
    async fn live_avro_json_delivery(&self, claim: &Claim<'_>, token: &str) -> Result<bool> {
        if claim.namespace != self.namespace.as_ref() { return Ok(false); }
        let row = Self::query(
            "SELECT t.lease_expires_at,t.attempt_count,t.payload,a.arguments,w.status,w.capabilities,w.last_heartbeat_at
             FROM workflow_tasks t
             JOIN activity_executions a ON a.workflow_run_id=t.workflow_run_id
             JOIN workflow_worker_registrations w ON w.namespace=t.namespace AND w.worker_id=t.lease_owner AND w.task_queue=t.queue
             JOIN dw_worker_registration_incarnations i ON i.namespace=w.namespace AND i.worker_id=w.worker_id
             WHERE t.namespace=$1 AND t.id=$2 AND t.workflow_run_id=$3 AND t.lease_owner=$4
               AND a.id=$5 AND i.token=$6 AND i.status='active' AND t.queue=$7
               AND t.status='leased' AND t.task_type='activity' AND a.status='pending'",
        ).bind(self.namespace.as_ref()).bind(claim.task).bind(claim.run).bind(claim.owner)
            .bind(claim.activity).bind(token).bind(claim.queue).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(false); };
        if !super::worker_poll_fence::WorkerPollFence::fresh::<DB>(&row, self.worker_stale_after_seconds)?
            || DB::optional_instant(&row, "lease_expires_at")? != Some(claim.deadline)
            || claim.deadline <= now()
            || DB::number(&row, "attempt_count")?.checked_add(1) != Some(claim.attempt)
            || DB::optional_string(&row, "arguments")?.as_deref() != Some(claim.blob)
            || !DB::optional_document_row(&row, "capabilities")?.as_ref().is_some_and(opted_in)
        {
            return Ok(false);
        }

        let payload = DB::document_row(&row, "payload")?;
        Ok(payload["activity_execution_id"] == claim.activity
            && opted_in(&payload[CLAIM_KEY]["capabilities"])
            && Delivery::read(&payload)?.is_some_and(|delivery| {
                !delivery.admitted
                    && delivery.attempt_id == claim.delivery
                    && delivery.matches_registration(token)
            }))
    }

    /// Return a bounded alternate response. The caller retains its binary
    /// response and uses it when no alternate representation is available.
    pub(super) async fn project_avro_json_activity_arguments(
        &self, answer: &Arc<Value>, token: Option<&str>, codec: Arc<Semaphore>, budget: Budget,
    ) -> Option<Vec<u8>> {
        let token = token.filter(|token| valid_registration_token(token))?;
        let claim = Claim::from_response(answer, budget.binary_bytes)?;
        let live = || tokio::time::timeout(AUTHORITY_TIMEOUT, self.live_avro_json_delivery(&claim, token));
        if !matches!(live().await, Ok(Ok(true))) {
            return None;
        }

        let permit = codec.try_acquire_owned().ok()?;
        let response = Arc::clone(answer);
        let projected = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let claim = Claim::from_response(&response, budget.binary_bytes)?;
            render(&response, claim.blob, budget)
        }).await.ok()??;

        #[cfg(test)]
        if let Ok((encoded, resume)) = AFTER_ENCODE.try_with(Clone::clone) {
            encoded.notify_one();
            resume.notified().await;
        }
        // Re-read authority after encoding, before returning projected bytes.
        matches!(live().await, Ok(Ok(true))).then_some(projected)
    }
}

fn render(answer: &Value, blob: &str, budget: Budget) -> Option<Vec<u8>> {
    let codec = ValueCodec::new().ok()?;
    // Verify a complete inline Value within logical limits before allocating
    // its array/map representation. Protected frames and references stay opaque.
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
    };
    bounded_json(
        &Replace {
            members: answer.as_object()?,
            field: "task",
            value: &task,
        },
        budget.response_bytes,
    )
}

#[derive(Serialize)]
struct Envelope<'a> {
    codec: &'static str,
    value: Datum<'a>,
}

struct Replace<'a, T: ?Sized> {
    members: &'a Map<String, Value>,
    field: &'static str,
    value: &'a T,
}

impl<T: Serialize + ?Sized> Serialize for Replace<'_, T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.members.len()))?;
        for (key, value) in self.members {
            if key == self.field {
                map.serialize_entry(key, self.value)?;
            } else {
                map.serialize_entry(key, value)?;
            }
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

fn bounded_json(body: &impl Serialize, limit: usize) -> Option<Vec<u8>> {
    let mut output = Output {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut output, body).ok()?;
    Some(output.bytes)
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
                &QueryTaskConfig::default(),
                Some("1.20"),
            )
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
            Arc::new(Semaphore::new(1)), BTreeMap::new(), None,
            super::super::carried_polls::Config {protocol:None,pages:Default::default(),default_wait:30},
            Default::default(), None, None,
        ).await.unwrap();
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
        store
            .project_avro_json_activity_arguments(
                binary,
                token,
                Arc::new(Semaphore::new(1)),
                budget,
            )
            .await
            .unwrap_or_else(|| serde_json::to_vec(binary.as_ref()).unwrap())
    }

    #[test]
    fn encodes_all_value_branches_with_the_existing_binary_type_semantics() {
        let codec = ValueCodec::new().unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../tests/Fixtures/ServerParity/Codec/avro-json-value-v1.json"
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
        assert_eq!(json, *first);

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
                .project_avro_json_activity_arguments(&first, Some(&token), exhausted, exact)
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
