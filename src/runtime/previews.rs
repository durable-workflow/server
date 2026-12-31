//! Payloads shown as JSON; Avro envelopes remain authoritative.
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
        Payload::Map(values) => Value::Object(values.into_iter().map(|(key, value)| (key, project(value))).collect()),
    }
}

/// [`project`], unless the value nests deeper than readers of JSON go: 128
/// levels for some, and a payload may have 1,024 (Server #2360).
pub(super) fn shown(value: Payload) -> Option<Value> {
    Some(project(value)).filter(super::json_levels::storable)
}

/// The JSON `result` for a `result_envelope` (Server #1701): a query a worker
/// answered only with its envelope, as a Go worker does, or a completed
/// update, whose result is stored only as its envelope. It follows the run
/// description's preview rules: an inline Value-schema frame is [`project`]ed
/// and a protected frame becomes its marker. A frame that does not decode, an
/// external reference, a value that isn't [`shown`], or a blob or projection
/// over the query result budget stays `null`. The envelope is returned
/// unchanged beside it.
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
    shown(value)
        .filter(|value| serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= budget))
        .unwrap_or(Value::Null)
}

/// A query or update response's `result`, and its control-plane copy, when
/// the worker supplied only the envelope ([`envelope_result`]) or its JSON
/// nests too deep to be read.
pub(super) async fn answer_result(semaphore: Arc<Semaphore>, answer: &mut Value) {
    let readable = !answer["result"].is_null() && super::json_levels::storable(&answer["result"]);
    if readable || !answer["result_envelope"].is_object() {
        return;
    }
    let result = envelope_result(semaphore, &answer["result_envelope"]).await;
    if result.is_null() && answer["result"].is_null() {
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
            let shown = shown(value);
            if shown.is_none() {
                description["payload_previews"][format!("{field}_omitted")] = json!(true);
            }
            description[field] = shown.unwrap_or(Value::Null);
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
    fn json_preview_preserves_int64_binary_and_maps() {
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
            "empty":{},"numeric":{"0":"λ"}})
        );
    }
}
