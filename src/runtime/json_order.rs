//! Native's JSON objects keep their keys in document order (`serde_json`
//! with `preserve_order`), as PHP's arrays keep theirs. A digest that must
//! not depend on the order a client or database wrote the keys in hashes this
//! form instead, which is what native hashed before objects kept their order.
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use crate::external_payload::STORED_PREFIX;

/// The value with every object's keys in byte order, recursively.
pub(super) fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            Value::Object(entries.into_iter().map(|(key, value)| (key.clone(), sorted_keys(value))).collect::<Map<_, _>>())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// The fields that hold a payload also without an envelope: its blob, or the
/// reference that the Server stores for it.
const PAYLOADS: [&str; 3] = ["arguments", "result", "request_payload"];

/// The SHA-256 by which a repeated request is recognized. A payload counts by
/// its content, so a worker may send it inline one time and by reference the
/// other (Server #2370).
pub(super) fn request_digest(request: &Value) -> String {
    // A `Value` always serializes.
    hex(&serde_json::to_vec(&by_content("", request)).unwrap_or_default())
}

fn by_content(field: &str, value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            if map.len() == 2 && let Some(codec) = map.get("codec").and_then(Value::as_str) {
                if let Some(blob) = map.get("blob").and_then(Value::as_str) {
                    return json!({"codec": codec, "sha256": hex(blob.as_bytes())});
                }
                if let Some(sha256) = map.get("external_payload").and_then(|reference| reference["sha256"].as_str()) {
                    return json!({"codec": codec, "sha256": sha256});
                }
            }
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            Value::Object(entries.into_iter().map(|(key, value)| (key.clone(), by_content(key, value))).collect::<Map<_, _>>())
        }
        Value::Array(items) => Value::Array(items.iter().map(|item| by_content("", item)).collect()),
        Value::String(stored) if PAYLOADS.contains(&field) => {
            let reference = stored.strip_prefix(STORED_PREFIX).and_then(|reference| serde_json::from_str::<Value>(reference).ok());
            let sha256 = reference.and_then(|reference| Some(reference["sha256"].as_str()?.to_owned()));
            json!({"codec": "avro", "sha256": sha256.unwrap_or_else(|| hex(stored.as_bytes()))})
        }
        other => other.clone(),
    }
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_counts_by_its_content_in_every_form() {
        let sha256 = hex(b"blob");
        let reference = json!({"schema": "s", "reference_id": "r", "codec": "avro", "size_bytes": 4, "sha256": sha256});
        let forms = [json!("blob"), json!({"codec": "avro", "blob": "blob"}), json!({"external_payload": reference, "codec": "avro"}),
            json!(format!("{STORED_PREFIX}{reference}"))];
        let command = |form: &Value| json!([{"type": "record_side_effect", "result": form}]);
        for form in &forms {
            assert_eq!(request_digest(&command(form)), request_digest(&command(&forms[0])), "{form}");
        }
        for other in [json!("blab"), json!({"codec": "avro", "blob": "blab"}), json!({"codec": "json", "blob": "blob"}), json!(null)] {
            assert_ne!(request_digest(&command(&other)), request_digest(&command(&forms[0])), "{other}");
        }
        assert_ne!(request_digest(&json!({"activity_type": "blob"})), request_digest(&json!({"activity_type": forms[1]})));
        assert_eq!(request_digest(&json!({"a": 1, "b": 2.0})), request_digest(&json!({"b": 2.0, "a": 1})));
        assert_ne!(request_digest(&json!({"b": 2.0})), request_digest(&json!({"b": 2})));
    }

    #[test]
    fn keys_sort_recursively_and_lists_keep_their_order() {
        let value: Value = serde_json::from_str(r#"{"z":{"b":1,"a":2},"a":[{"y":1,"x":2},3]}"#).unwrap();
        assert_eq!(serde_json::to_string(&sorted_keys(&value)).unwrap(), r#"{"a":[{"x":2,"y":1},3],"z":{"a":2,"b":1}}"#);
        assert_eq!(serde_json::to_string(&value).unwrap(), r#"{"z":{"b":1,"a":2},"a":[{"y":1,"x":2},3]}"#);
    }
}
