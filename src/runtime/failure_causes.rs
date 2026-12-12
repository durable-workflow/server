//! Server #1477: the portable v1 cause chain on a remote activity failure
//! report. [Contract](../../docs/contracts/activity-failure-cause-chain.md)
//!
//! A report may carry `failure.causes`, an ordered list of `{type, message}`
//! records, immediate cause first. Admission is strict and happens before any
//! durable write: the whole report must be free of duplicate object members,
//! and the semantic list must be in canonical form and within the published
//! bounds. Nothing is truncated, trimmed or coerced. A refusal names the rule
//! and a structural path built from indices and protocol field names only;
//! it never echoes cause text or a caller-supplied member name.
use axum::http::StatusCode;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;

/// The flat worker registration capability a workflow reader declares when
/// it preserves the chain through live history, queries and validation.
pub(super) const READER_CAPABILITY: &str = "activity_failure_cause_chain_reader";
pub(super) const MAX_CAUSES: usize = 8;
pub(super) const MAX_ENCODED_BYTES: usize = 16_384;
pub(super) const MAX_TYPE_BYTES: usize = 128;
pub(super) const MAX_MESSAGE_BYTES: usize = 2_048;
/// The events that retain an admitted chain at `payload.exception.causes`.
pub(super) const EVENTS: [&str; 2] = ["ActivityRetryScheduled", "ActivityFailed"];

/// The `worker_protocol.server_capabilities` member that tells a producer
/// it may send a v1 list. Advertised only while admission is on.
pub(super) const CAPABILITY: &str = "activity_failure_cause_chain";

/// The agreed v1 discovery descriptor: the version and the bounds.
pub(super) fn descriptor() -> Value {
    json!({"version": 1, "max_causes": MAX_CAUSES, "max_encoded_bytes": MAX_ENCODED_BYTES,
        "max_type_bytes": MAX_TYPE_BYTES, "max_message_bytes": MAX_MESSAGE_BYTES})
}

/// Adds the descriptor to `capabilities` when the runtime admits lists.
pub(super) fn advertise(runtime: &super::execution::Runtime, capabilities: &mut Value) {
    if runtime.activity_failure_causes_enabled() {
        capabilities[CAPABILITY] = descriptor();
    }
}

pub(super) const INVALID: &str = "invalid_activity_failure_causes";
pub(super) const READER_UNAVAILABLE: &str = "activity_failure_causes_reader_unavailable";
pub(super) const READER_REQUIRED: &str = "activity_failure_causes_reader_required";
pub(super) const ENVELOPE_REQUIRED: &str = "history_export_portable_envelope_required";

/// Why a cause list or the report around it was refused.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) rule: &'static str,
    pub(super) path: String,
}

impl Refusal {
    fn at(rule: &'static str, path: impl Into<String>) -> Self {
        Self { rule, path: path.into() }
    }

    /// The typed 422 a worker receives. The message is fixed per rule.
    pub(super) fn into_error(self) -> super::RuntimeError {
        super::RuntimeError::Protocol {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            response: json!({"reason": INVALID, "rule": self.rule, "path": self.path,
                "message": message(self.rule), "recorded": false}),
        }
    }
}

fn message(rule: &str) -> &'static str {
    match rule {
        "duplicate_key" => "The failure report repeats a JSON object member. A report that carries causes must not repeat members anywhere.",
        "not_a_list" => "Causes must be a JSON array of cause records.",
        "empty" => "An empty cause list must be omitted.",
        "too_many" => "The cause list exceeds the maximum number of causes.",
        "entry_shape" => "Each cause must be an object with exactly the members type and message.",
        "not_a_string" => "A cause type and message must be JSON strings.",
        "blank" => "A cause type and message must not be empty or only whitespace.",
        "nul_character" => "A cause type or message must not contain U+0000.",
        "type_too_long" => "A cause type exceeds the maximum UTF-8 length.",
        "message_too_long" => "A cause message exceeds the maximum UTF-8 length.",
        "encoded_too_large" => "The compact JSON encoding of the cause list exceeds the maximum size.",
        _ => "The cause list is invalid.",
    }
}

/// Whether a registration's flat `capabilities` declare the v1 reader.
pub(super) fn declares_reader(capabilities: &Option<Value>) -> bool {
    capabilities.as_ref().and_then(Value::as_array)
        .is_some_and(|flags| flags.iter().any(|flag| flag.as_str() == Some(READER_CAPABILITY)))
}

/// Whether presented history events carry a chain that only a registered
/// reader may receive. This matches `FAILURE_CAUSE_READER_SQL`.
pub(super) fn events_require_reader(events: &[Value]) -> bool {
    events.iter().any(|event| {
        // History pages name the type `event_type`; export bundles, `type`.
        event["event_type"].as_str().or_else(|| event["type"].as_str()).is_some_and(|kind| EVENTS.contains(&kind))
            && event["payload"]["exception"]["causes"].is_array()
    })
}

/// Whether `value` is a list a v1 writer could have admitted. Presentation
/// shows only such a list on `ActivityFailed`, so a list some earlier import
/// copied without validation keeps the meaning it had before.
pub(super) fn is_admissible(value: &Value) -> bool {
    admit(value, "causes").is_ok()
}

/// The admitted list: its records, rebuilt in canonical member order from
/// the semantic strings, and its compact UTF-8 JSON size.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Causes {
    pub(super) list: Value,
    pub(super) encoded_bytes: usize,
}

/// Validates `value`, found at `path`, as a v1 cause list.
pub(super) fn admit(value: &Value, path: &str) -> Result<Causes, Refusal> {
    let entries = value.as_array().ok_or_else(|| Refusal::at("not_a_list", path))?;
    if entries.is_empty() {
        return Err(Refusal::at("empty", path));
    }
    if entries.len() > MAX_CAUSES {
        return Err(Refusal::at("too_many", path));
    }
    let mut list = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let at = format!("{path}.{index}");
        let fields = entry.as_object().filter(|fields| {
            fields.len() == 2 && fields.contains_key("type") && fields.contains_key("message")
        });
        let Some(fields) = fields else {
            return Err(Refusal::at("entry_shape", at));
        };
        let mut record = serde_json::Map::new();
        for (field, limit, too_long) in [("type", MAX_TYPE_BYTES, "type_too_long"), ("message", MAX_MESSAGE_BYTES, "message_too_long")] {
            let at = format!("{at}.{field}");
            let text = fields[field].as_str().ok_or_else(|| Refusal::at("not_a_string", at.as_str()))?;
            if super::laravel_validation::laravel_trim(text).is_empty() {
                return Err(Refusal::at("blank", at));
            }
            if text.contains('\0') {
                return Err(Refusal::at("nul_character", at));
            }
            if text.len() > limit {
                return Err(Refusal::at(too_long, at));
            }
            record.insert(field.to_owned(), json!(text));
        }
        list.push(Value::Object(record));
    }
    let list = Value::Array(list);
    let encoded_bytes = encoded_len(&list);
    if encoded_bytes > MAX_ENCODED_BYTES {
        return Err(Refusal::at("encoded_too_large", path));
    }
    Ok(Causes { list, encoded_bytes })
}

/// The compact JSON size the contract bounds: literal non-ASCII text and
/// solidus, with only the escapes JSON requires.
pub(super) fn encoded_len(list: &Value) -> usize {
    serde_json::to_vec(list).expect("JSON values serialize").len()
}

/// Under the enabled switch, the exact request body must not repeat an
/// object member anywhere.
pub(super) fn refuse_duplicate_members(raw: &[u8]) -> super::Result<()> {
    if has_duplicate_member(raw) {
        return Err(Refusal::at("duplicate_key", "").into_error());
    }
    Ok(())
}

/// The cause list of a failure report under the enabled switch: absent or
/// null means none; anything else must be admitted.
pub(super) fn from_report(body: &Value) -> super::Result<Option<Causes>> {
    match body.get("failure").and_then(|failure| failure.get("causes")) {
        None | Some(Value::Null) => Ok(None),
        Some(causes) => admit(causes, "failure.causes").map(Some).map_err(Refusal::into_error),
    }
}

/// Whether any JSON object in `raw` repeats a member name, comparing names
/// after unescaping. A document that does not parse is reported as having
/// none; the ordinary parse refuses it before this runs.
pub(super) fn has_duplicate_member(raw: &[u8]) -> bool {
    let mut deserializer = serde_json::Deserializer::from_slice(raw);
    deserializer.disable_recursion_limit();
    match Strict.deserialize(&mut deserializer).and_then(|()| deserializer.end()) {
        Ok(()) => false,
        Err(error) => error.to_string().starts_with(DUPLICATE),
    }
}

const DUPLICATE: &str = "duplicate object member";

struct Strict;

impl<'de> DeserializeSeed<'de> for Strict {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> { Ok(()) }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> { Ok(()) }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> { Ok(()) }
    fn visit_i128<E>(self, _: i128) -> Result<(), E> { Ok(()) }
    fn visit_u128<E>(self, _: u128) -> Result<(), E> { Ok(()) }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> { Ok(()) }
    fn visit_str<E>(self, _: &str) -> Result<(), E> { Ok(()) }
    fn visit_unit<E>(self) -> Result<(), E> { Ok(()) }
    fn visit_none<E>(self) -> Result<(), E> { Ok(()) }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while seq.next_element_seed(Strict)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key) {
                return Err(de::Error::custom(DUPLICATE));
            }
            map.next_value_seed(Strict)?;
        }
        Ok(())
    }
}

store_methods! {
    /// Whether the run's history through `cutoff` retains a cause chain.
    pub(super) async fn requires_cause_reader_through(
        connection: &mut DB::Connection, run_id: &str, cutoff: i64,
    ) -> super::Result<bool> {
        Ok(Self::query(DB::FAILURE_CAUSE_READER_SQL)
            .bind(run_id).bind(cutoff).fetch_optional(connection).await?.is_some())
    }

    /// Whether `worker`'s live registration in `namespace` declares the
    /// reader. A missing registration declares nothing.
    pub(super) async fn registered_cause_reader(
        connection: &mut DB::Connection, namespace: &str, worker: &str,
    ) -> super::Result<bool> {
        let row = Self::query("SELECT capabilities FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(namespace).bind(worker).fetch_optional(connection).await?;
        match row {
            Some(row) => Ok(declares_reader(&DB::optional_document_row(&row, "capabilities")?)),
            None => Ok(false),
        }
    }
}

/// The typed refusal for a history read by a worker that has not
/// registered the reader. Nothing in the read is returned.
pub(super) fn reader_required() -> super::RuntimeError {
    super::RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"reason": READER_REQUIRED,
            "message": "This workflow history retains activity failure causes. Register activity_failure_cause_chain_reader to read it."}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_fixture() -> Value {
        json!([
            {"type": "ledger.storage_busy", "message": "Storage busy at \"café/账本\"."},
            {"type": "ledger.connection_reset", "message": "Connection reset at worker\\pool.\nRetry later."}
        ])
    }

    #[test]
    fn the_shared_two_cause_vector_measures_173_bytes() {
        // durable-workflow/.github conformance/failures/activity-failure-causes-v1.json
        let admitted = admit(&shared_fixture(), "failure.causes").unwrap();
        assert_eq!(admitted.encoded_bytes, 173);
        assert_eq!(admitted.list, shared_fixture());
    }

    #[test]
    fn equivalent_escapes_admit_the_same_value_and_size() {
        let escaped: Value = serde_json::from_str(
            r#"[{"message":"Storage busy at \"café\/账本\".","type":"ledger.storage_busy"},
                {"type":"ledger.connection_reset","message":"Connection reset at worker\\pool.\u000aRetry later."}]"#,
        ).unwrap();
        let admitted = admit(&escaped, "failure.causes").unwrap();
        assert_eq!(admitted.list, shared_fixture());
        assert_eq!(admitted.encoded_bytes, 173);
        // The member order is canonical regardless of the report's order.
        assert_eq!(serde_json::to_string(&admitted.list[0]).unwrap().find("\"type\""), Some(1));
    }

    #[test]
    fn each_rule_refuses_with_a_structural_path() {
        let long_type = "t".repeat(MAX_TYPE_BYTES + 1);
        let long_message = "m".repeat(MAX_MESSAGE_BYTES + 1);
        let nine: Vec<Value> = (0..9).map(|i| json!({"type": format!("t{i}"), "message": "m"})).collect();
        let cases = [
            (json!({"type": "t", "message": "m"}), "not_a_list", "failure.causes"),
            (json!({"0": {"type": "t", "message": "m"}}), "not_a_list", "failure.causes"),
            (json!([]), "empty", "failure.causes"),
            (json!(nine), "too_many", "failure.causes"),
            (json!(["text"]), "entry_shape", "failure.causes.0"),
            (json!([{"type": "t"}]), "entry_shape", "failure.causes.0"),
            (json!([{"type": "t", "message": "m", "class": "C"}]), "entry_shape", "failure.causes.0"),
            (json!([{"type": "t", "message": "m"}, {"type": 7, "message": "m"}]), "not_a_string", "failure.causes.1.type"),
            (json!([{"type": "t", "message": null}]), "not_a_string", "failure.causes.0.message"),
            (json!([{"type": "", "message": "m"}]), "blank", "failure.causes.0.type"),
            (json!([{"type": "t", "message": " \u{feff}\n"}]), "blank", "failure.causes.0.message"),
            (json!([{"type": "t", "message": "a\u{0}b"}]), "nul_character", "failure.causes.0.message"),
            (json!([{"type": long_type, "message": "m"}]), "type_too_long", "failure.causes.0.type"),
            (json!([{"type": "t", "message": long_message}]), "message_too_long", "failure.causes.0.message"),
        ];
        for (value, rule, path) in cases {
            assert_eq!(admit(&value, "failure.causes"), Err(Refusal::at(rule, path)), "{value}");
        }
    }

    #[test]
    fn bounds_are_inclusive_and_measured_in_utf8_bytes() {
        // 'é' is two UTF-8 bytes: 64 of them fill the type exactly.
        let at_type = json!([{"type": "é".repeat(64), "message": "m"}]);
        assert!(admit(&at_type, "c").is_ok());
        let over_type = json!([{"type": format!("{}x", "é".repeat(64)), "message": "m"}]);
        assert_eq!(admit(&over_type, "c").unwrap_err().rule, "type_too_long");
        // Eight messages of 2,048 bytes cannot fit 16 KiB once framed.
        let full: Vec<Value> = (0..8).map(|_| json!({"type": "t", "message": "m".repeat(MAX_MESSAGE_BYTES)})).collect();
        assert_eq!(admit(&json!(full), "c").unwrap_err().rule, "encoded_too_large");
        // Find the largest admissible list of eight and step one byte past it.
        let framing = encoded_len(&json!((0..8).map(|_| json!({"type": "t", "message": ""})).collect::<Vec<_>>()));
        let budget = MAX_ENCODED_BYTES - framing;
        let mut sizes = vec![budget / 8; 8];
        sizes[7] += budget % 8;
        let exact: Vec<Value> = sizes.iter().map(|n| json!({"type": "t", "message": "m".repeat(*n)})).collect();
        assert_eq!(admit(&json!(exact), "c").unwrap().encoded_bytes, MAX_ENCODED_BYTES);
        sizes[0] += 1;
        let over: Vec<Value> = sizes.iter().map(|n| json!({"type": "t", "message": "m".repeat(*n)})).collect();
        assert_eq!(admit(&json!(over), "c").unwrap_err(), Refusal::at("encoded_too_large", "c"));
        // A control character counts as its JSON escape.
        let controls = admit(&json!([{"type": "t", "message": "\u{1}\n"}]), "c").unwrap();
        assert_eq!(controls.encoded_bytes, r#"[{"type":"t","message":"\u0001\n"}]"#.len());
    }

    #[test]
    fn duplicate_members_are_found_anywhere_after_unescaping() {
        assert!(!has_duplicate_member(br#"{"failure":{"message":"m","causes":[{"type":"t","message":"m"}]}}"#));
        for raw in [
            r#"{"failure":{"causes":[{"type":"a","type":"b","message":"m"}]}}"#,
            r#"{"failure":{"causes":[{"type":"a","type":"b","message":"m"}]}}"#,
            r#"{"failure":{"message":"m","causes":[],"causes":[{"type":"t","message":"m"}]}}"#,
            r#"{"failure":{"message":"m"},"failure":{"message":"n"}}"#,
            r#"{"failure":{"details":{"k":1,"k":2}}}"#,
        ] {
            assert!(has_duplicate_member(raw.as_bytes()), "{raw}");
        }
        // A body that does not parse is the ordinary parser's to refuse.
        assert!(!has_duplicate_member(b"{\"a\":"));
    }

    #[test]
    fn a_report_reads_absence_and_null_as_no_causes() {
        assert!(from_report(&json!({"failure":{"message":"m"}})).unwrap().is_none());
        assert!(from_report(&json!({"failure":{"message":"m","causes":null}})).unwrap().is_none());
        assert!(refuse_duplicate_members(br#"{"failure":{"message":"m"}}"#).is_ok());
        assert!(refuse_duplicate_members(br#"{"a":1,"a":1}"#).is_err());
        let refused = from_report(&json!({"failure":{"message":"m","causes":[]}})).unwrap_err();
        let super::super::RuntimeError::Protocol { status, response } = refused else { panic!("typed refusal") };
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(response, json!({"reason": INVALID, "rule": "empty", "path": "failure.causes",
            "message": "An empty cause list must be omitted.", "recorded": false}));
    }

    #[test]
    fn refusals_never_echo_cause_text_or_member_names() {
        let secret = "secret-cause-text";
        for value in [
            json!([{"type": secret, "message": secret, secret: 1}]),
            json!([{"type": secret, "message": "m".repeat(MAX_MESSAGE_BYTES + 1)}]),
        ] {
            let super::super::RuntimeError::Protocol { response, .. } = admit(&value, "failure.causes").unwrap_err().into_error() else {
                panic!("typed refusal")
            };
            assert!(!response.to_string().contains(secret), "{response}");
        }
    }
}
