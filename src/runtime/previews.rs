//! JSON display projection matching frozen PHP; Avro envelopes remain authoritative.
use super::{Result, refuse};
use crate::codec::{Value as Payload, ValueCodec, protected_frame};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub(super) fn project(value: Payload) -> Value {
    match value {
        Payload::Null => Value::Null,
        Payload::Boolean(value) => json!(value),
        Payload::Long(value) => json!(value),
        Payload::Double(value) => json!(value),
        Payload::String(value) => json!(value),
        Payload::Bytes(value) => json!({"$type":"bytes","base64":STANDARD.encode(value)}),
        Payload::Array(values) => Value::Array(values.into_iter().map(project).collect()),
        Payload::Map(values) => {
            // PHP converts canonical signed integer string keys to integer
            // keys. Its Avro adapter keeps those maps, and empty maps, explicit.
            let explicit = values.is_empty()
                || values.keys().any(|key| {
                    key.parse::<i64>()
                        .is_ok_and(|number| number.to_string() == *key)
                });
            if explicit {
                json!({"$type":"map","entries":values.into_iter().map(|(key,value)| json!({"key":key,"value":project(value)})).collect::<Vec<_>>()})
            } else {
                Value::Object(
                    values
                        .into_iter()
                        .map(|(key, value)| (key, project(value)))
                        .collect(),
                )
            }
        }
    }
}

/// The JSON `result` for a `result_envelope` (Server #1701): a query a worker
/// answered only with its envelope, as a Go worker does, or a completed
/// update, whose result is stored only as its envelope. It follows the run
/// description's preview rules: an inline Value-schema frame is [`project`]ed
/// and a protected frame becomes its marker. A frame that does not decode, an
/// external reference, or a blob or projection over the query result budget
/// stays `null`. The envelope is returned unchanged beside it.
async fn envelope_result(semaphore: Arc<Semaphore>, envelope: &Value) -> Value {
    if envelope["codec"] != "avro" || !envelope["blob"].is_string() {
        return Value::Null;
    }
    let Ok(permit) = semaphore.acquire_owned().await else {
        return Value::Null;
    };
    let envelope = envelope.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        project_blob(envelope["blob"].as_str().unwrap_or_default(), super::queries::RESULT_BYTES)
    })
    .await
    .unwrap_or(Value::Null)
}

fn project_blob(blob: &str, budget: usize) -> Value {
    if blob.len() > budget {
        return Value::Null;
    }
    if let Some(frame) = protected_frame(blob) {
        return if frame.is_ok() { json!({"$type":"protected","version":1}) } else { Value::Null };
    }
    let Ok(value) = ValueCodec::new().and_then(|codec| codec.decode(blob)) else {
        return Value::Null;
    };
    let projected = project(value);
    if serde_json::to_vec(&projected).map_or(true, |bytes| bytes.len() > budget) {
        return Value::Null;
    }
    projected
}

/// A query or update response's `result`, and its control-plane copy, when
/// the worker supplied only the envelope ([`envelope_result`]).
pub(super) async fn answer_result(semaphore: Arc<Semaphore>, answer: &mut Value) {
    if !answer["result"].is_null() || !answer["result_envelope"].is_object() {
        return;
    }
    let result = envelope_result(semaphore, &answer["result_envelope"]).await;
    if result.is_null() {
        return;
    }
    if answer["control_plane"].get("result").is_some() {
        answer["control_plane"]["result"] = result.clone();
    }
    answer["result"] = result;
}

pub(super) async fn describe(semaphore: Arc<Semaphore>, mut description: Value) -> Result<Value> {
    let permit = semaphore.acquire_owned().await.map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "description_codec_unavailable",
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = ValueCodec::new().map_err(|_| {
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "description_codec_unavailable",
            )
        })?;
        for (field, envelope) in [("input", "input_envelope"), ("output", "output_envelope")] {
            let Some(blob) = description[envelope]["blob"].as_str() else {
                continue;
            };
            if blob.len() > 2 * 1024 * 1024 {
                return Err(refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "stored_payload_exceeds_preview_budget",
                ));
            }
            if let Some(frame) = protected_frame(blob) {
                frame.map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "invalid_stored_payload"))?;
                description[field] = json!({"$type":"protected","version":1});
                continue;
            }
            let value = codec
                .decode(blob)
                .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "invalid_stored_payload"))?;
            description[field] = project(value);
        }
        Ok(description)
    })
    .await
    .map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "description_codec_unavailable",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn an_envelope_result_projects_only_a_whole_frame_within_its_budget() {
        let blob = ValueCodec::new().unwrap().encode(&Payload::String("widget".into())).unwrap();
        assert_eq!(project_blob(&blob, blob.len()), json!("widget"));
        assert_eq!(project_blob(&blob, blob.len() - 1), Value::Null, "blob over budget");
        let escaped = ValueCodec::new().unwrap().encode(&Payload::String("\u{1}".repeat(64))).unwrap();
        assert!(escaped.len() < 6 * 64);
        assert_eq!(project_blob(&escaped, escaped.len()), Value::Null, "projection over budget");
        assert_eq!(project_blob("not-avro", 1024), Value::Null);
        assert_eq!(project_blob(&blob[..blob.len() - 4], 1024), Value::Null, "truncated frame");
    }

    #[test]
    fn json_preview_preserves_int64_binary_and_explicit_php_maps() {
        let value = Payload::Map(BTreeMap::from([
            ("count".into(), Payload::Long(9007199254740993)),
            ("bytes".into(), Payload::Bytes(vec![0, 255])),
            ("empty".into(), Payload::Map(BTreeMap::new())),
            (
                "numeric".into(),
                Payload::Map(BTreeMap::from([("0".into(), Payload::String("λ".into()))])),
            ),
        ]));
        assert_eq!(
            project(value),
            json!({"count":9007199254740993i64,"bytes":{"$type":"bytes","base64":"AP8="},
            "empty":{"$type":"map","entries":[]},"numeric":{"$type":"map","entries":[{"key":"0","value":"λ"}]}})
        );
        for key in ["01", "+1", "-0", "9223372036854775808"] {
            let projected = project(Payload::Map(BTreeMap::from([(
                key.to_owned(),
                Payload::Null,
            )])));
            assert_eq!(
                projected,
                json!({key:null}),
                "PHP retains this string key: {key}"
            );
        }
    }
}
