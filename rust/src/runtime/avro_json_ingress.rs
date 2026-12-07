//! Ingress qualification from raw requests through the existing runtime paths.
//! This module is compiled only for tests while HTTP admission is gated.

use super::{
    Result, Runtime, RuntimeError, command_payloads, http::ObjectMembers, json_body,
    payload_limits, refuse,
};
use crate::codec::{AvroJsonError, ValueCodec};
use axum::http::StatusCode;
use serde_json::{Map, Value, json, value::RawValue};

#[derive(Clone, Copy)]
enum Route {
    ControlInput,
    WorkflowCompletion,
}

async fn prepare(runtime: &Runtime, route: Route, bytes: Vec<u8>) -> Result<Value> {
    let payload_limit = payload_limits::max_payload_bytes();
    let (gate, request_limit) = match route {
        Route::ControlInput => (runtime.signal_codec.clone(), payload_limit),
        Route::WorkflowCompletion => (
            runtime.transition_codec.clone(),
            payload_limits::max_completion_bytes(),
        ),
    };
    if bytes.len() > request_limit {
        return Err(oversized());
    }
    let permit = gate.acquire_owned().await.map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        normalize(route, &bytes, request_limit, payload_limit)
    })
    .await
    .map_err(|_| unavailable())?
}

fn oversized() -> RuntimeError {
    refuse(StatusCode::PAYLOAD_TOO_LARGE, "avro_json_request_too_large")
}

fn unavailable() -> RuntimeError {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "avro_json_codec_unavailable",
    )
}

fn invalid_body() -> RuntimeError {
    refuse(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_avro_json_request",
    )
}

fn normalize(
    route: Route,
    bytes: &[u8],
    request_limit: usize,
    payload_limit: usize,
) -> Result<Value> {
    if bytes.len() > request_limit {
        return Err(oversized());
    }
    if payload_limits::depth(bytes) > json_body::PHP_MAX_DEPTH {
        return Err(invalid_body());
    }
    let codec = ValueCodec::new().map_err(|_| unavailable())?;
    let ObjectMembers(body) =
        serde_json::from_slice::<ObjectMembers<'_>>(bytes).map_err(|_| invalid_body())?;
    render_object(body, |name, raw| match (route, name) {
        (Route::ControlInput, "input") => payload(raw, "input", &codec, payload_limit),
        (Route::WorkflowCompletion, "commands") if raw.get().starts_with('[') => {
            let commands =
                serde_json::from_str::<Vec<&RawValue>>(raw.get()).map_err(|_| invalid_body())?;
            commands
                .into_iter()
                .enumerate()
                .map(|(index, raw)| completion_command(index, raw, &codec, payload_limit))
                .collect::<Result<Vec<_>>>()
                .map(Value::Array)
        }
        _ => ordinary(raw),
    })
}

fn completion_command(
    index: usize,
    raw: &RawValue,
    codec: &ValueCodec,
    payload_limit: usize,
) -> Result<Value> {
    if !raw.get().starts_with('{') {
        return ordinary(raw);
    }
    let ObjectMembers(command) =
        serde_json::from_str::<ObjectMembers<'_>>(raw.get()).map_err(|_| invalid_body())?;
    let kind = command
        .iter()
        .find(|(name, _)| name == "type")
        .and_then(|(_, raw)| serde_json::from_str::<String>(raw.get()).ok());
    let fields = command_payloads::FIELDS
        .iter()
        .find(|(name, _)| Some(*name) == kind.as_deref())
        .map_or(&[][..], |(_, fields)| *fields);
    render_object(command, |name, raw| {
        if fields.contains(&name) {
            payload(
                raw,
                &format!("commands.{index}.{name}"),
                codec,
                payload_limit,
            )
        } else {
            ordinary(raw)
        }
    })
}

fn render_object(
    members: Vec<(String, &RawValue)>,
    mut render: impl FnMut(&str, &RawValue) -> Result<Value>,
) -> Result<Value> {
    let mut object = Map::new();
    for (name, raw) in members {
        if object.contains_key(&name) {
            return Err(invalid_body());
        }
        let value = render(&name, raw)?;
        object.insert(name, value);
    }
    Ok(Value::Object(object))
}

fn ordinary(raw: &RawValue) -> Result<Value> {
    json_body::from_slice(raw.get().as_bytes()).map_err(|_| invalid_body())
}

fn payload(raw: &RawValue, path: &str, codec: &ValueCodec, payload_limit: usize) -> Result<Value> {
    if !raw.get().starts_with('{') {
        return ordinary(raw);
    }
    let ObjectMembers(fields) =
        serde_json::from_str::<ObjectMembers<'_>>(raw.get()).map_err(|_| invalid_body())?;
    let avro_json = |name: &str, raw: &RawValue| {
        name == "codec"
            && serde_json::from_str::<String>(raw.get()).is_ok_and(|codec| codec == "avro-json")
    };
    if !fields.iter().any(|(name, raw)| avro_json(name, raw)) {
        return ordinary(raw);
    }
    let datum = match fields.as_slice() {
        [(tag, kind), (name, value)] if name == "value" && avro_json(tag, kind) => *value,
        [(name, value), (tag, kind)] if name == "value" && avro_json(tag, kind) => *value,
        _ => {
            return Err(command_payloads::invalid(
                path,
                "Avro JSON requires exactly the codec and value fields.",
            ));
        }
    };
    let blob = codec
        .transcode_avro_json(datum.get().as_bytes(), payload_limit)
        .map_err(|error| match error {
            AvroJsonError::InputSize | AvroJsonError::OutputSize => {
                refuse(StatusCode::PAYLOAD_TOO_LARGE, "avro_json_payload_too_large")
            }
            AvroJsonError::Encode => unavailable(),
            _ => command_payloads::invalid(path, &error.to_string()),
        })?;
    Ok(json!({"codec":"avro","blob":blob}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::OrderedValue;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
    use std::path::Path;

    // Published PHP 2.11.8 wrote these frames for the same map in two wire orders.
    const SORTED: &str = "wwHioz3/VYAiNw4EAmEEAgJiBAQA";
    const REVERSED: &str = "wwHioz3/VYAiNw4EAmIEBAJhBAIA";
    const A: &str = r#""a":{"value":{"durable_workflow.protocol.LongValue":{"long":1}}}"#;
    const B: &str = r#""b":{"value":{"durable_workflow.protocol.LongValue":{"long":2}}}"#;
    const DB_NAME: &str = "ingress.sqlite";

    fn map(a: &str, b: &str) -> String {
        format!(r#"{{"value":{{"durable_workflow.protocol.MapValue":{{"entries":{{{a},{b}}}}}}}}}"#)
    }

    fn json_envelope(datum: &str) -> String {
        format!(r#"{{"codec":"avro-json","value":{datum}}}"#)
    }

    fn binary_envelope(blob: &str) -> String {
        json!({"codec":"avro","blob":blob}).to_string()
    }

    fn input(name: &str, id: &str, envelope: &str) -> Vec<u8> {
        format!(r#"{{"{name}":"{id}","input":{envelope}}}"#).into_bytes()
    }

    fn completion(task: &Value, commands: &str) -> Vec<u8> {
        let attempt = &task["workflow_task_attempt"];
        let owner = &task["lease_owner"];
        format!(
            r#"{{"lease_owner":{owner},"workflow_task_attempt":{attempt},"commands":[{commands}]}}"#
        )
        .into_bytes()
    }

    async fn runtime(dir: &Path) -> Runtime {
        let runtime = Runtime::open(dir.join(DB_NAME).to_str().unwrap(), "test-token".into())
            .await
            .unwrap();
        let map_parameter = json!([{"name":"value","type":"array","required":true,
            "variadic":false,"default_available":false,"allows_null":false}]);
        runtime.register(json!({
            "worker_id":"ingress-worker","task_queue":"ingress","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[],
            "capabilities":["workflow_updates","message_streams"],
            "capability_manifest":{
                "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"}
            },
            "workflow_command_contracts":{"echo":{
                "signals":["notify"],"signal_contracts":[{"name":"notify","parameters":map_parameter}],
                "updates":["revise"],"update_validators":[],
                "update_contracts":[{"name":"revise","parameters":map_parameter}]
            }}
        }), Some("1.20")).await.unwrap();
        runtime
    }

    async fn db(dir: &Path) -> SqliteConnection {
        SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(dir.join(DB_NAME))
                .read_only(true),
        )
        .await
        .unwrap()
    }

    async fn start(runtime: &Runtime, workflow_id: &str) {
        runtime
            .start(
                json!({"workflow_id":workflow_id,"workflow_type":"echo",
            "task_queue":"ingress","input":[]}),
                None,
            )
            .await
            .unwrap();
    }

    async fn poll(runtime: &Runtime) -> Value {
        let answer = runtime
            .poll(
                json!({"worker_id":"ingress-worker","task_queue":"ingress","timeout_seconds":0}),
                "workflow",
                "1.20",
            )
            .await
            .unwrap();
        assert!(answer["task"].is_object(), "{answer}");
        answer["task"].clone()
    }

    #[test]
    fn retains_raw_numbers_and_rejects_ambiguous_envelopes_before_projection() {
        let convert = |raw: &[u8]| normalize(Route::ControlInput, raw, 4096, 2048);
        let datum =
            r#"{"value":{"durable_workflow.protocol.LongValue":{"long":9007199254740993}}}"#;
        let forward = input("message_id", "exact", &json_envelope(datum));
        let reverse = input(
            "message_id",
            "exact",
            &format!(r#"{{"value":{datum},"codec":"avro-json"}}"#),
        );
        let normalized = convert(&forward).unwrap();
        assert_eq!(convert(&reverse).unwrap(), normalized);
        let blob = normalized["input"]["blob"].as_str().unwrap();
        assert_eq!(
            ValueCodec::new().unwrap().decode(blob).unwrap(),
            crate::codec::Value::Long(9007199254740993)
        );
        for raw in [
            br#"{"input":{"codec":"avro-json","value":{"value":null},"value":{"value":null}}}"#.as_slice(),
            br#"{"input":{"codec":"avro-json","co\u0064ec":"avro","value":{"value":null}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null,"val\u0075e":null}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null},"external_payload":{}}}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":null}},"inp\u0075t":[]}"#,
            br#"{"input":{"codec":"avro-json","value":{"value":{"durable_workflow.protocol.LongValue":{"long":1e0}}}}}"#,
        ] {
            assert!(convert(raw).is_err());
        }
        for legacy in [
            br#"{"codec":"avro","blob":"cGFkZA=="}"#.as_slice(),
            br#"{"codec":"avro","external_payload":{"id":"external-example"}}"#,
        ] {
            let expected: Value = serde_json::from_slice(legacy).unwrap();
            let raw = format!(r#"{{"input":{}}}"#, std::str::from_utf8(legacy).unwrap());
            assert_eq!(convert(raw.as_bytes()).unwrap()["input"], expected);
        }
    }

    #[test]
    fn keeps_protected_frames_opaque_and_limits_conversion_to_selected_fields() {
        use apache_avro::{GenericSingleObjectWriter, Schema, types::Value as Datum};
        let schema = Schema::parse_str(include_str!(
            "../../schema/durable_workflow.protocol.ProtectedValue.v1.avsc"
        ))
        .unwrap();
        let datum = Datum::Record(vec![
            ("dw_protected".into(), Datum::Int(1)),
            ("alg".into(), Datum::String("xchacha20poly1305-ietf".into())),
            ("key_id".into(), Datum::String("fixture.v1".into())),
            ("nonce".into(), Datum::Bytes(vec![0; 24])),
            ("ciphertext".into(), Datum::Bytes(vec![0; 16])),
        ]);
        let mut frame = Vec::new();
        GenericSingleObjectWriter::new_with_capacity(&schema, 0)
            .unwrap()
            .write_value_ref(&datum, &mut frame)
            .unwrap();
        let blob = STANDARD.encode(frame);
        crate::codec::protected_frame(&blob).unwrap().unwrap();
        let envelope = binary_envelope(&blob);
        let tagged = json_envelope(r#"{"value":null}"#);
        let raw = format!(r#"{{"input":{envelope},"context":{{"ordinary":{tagged}}}}}"#);
        let normalized = normalize(Route::ControlInput, raw.as_bytes(), raw.len(), 2048).unwrap();
        assert_eq!(normalized["input"], json!({"codec":"avro","blob":blob}));
        assert_eq!(normalized["context"]["ordinary"]["codec"], "avro-json");
        assert!(matches!(
            normalize(Route::ControlInput, raw.as_bytes(), raw.len() - 1, 2048),
            Err(RuntimeError::Refused {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn stream_receipts_keep_the_first_wire_identity_and_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "stream-identity").await;
        let (json_a, json_b) = (json_envelope(&map(A, B)), json_envelope(&map(B, A)));
        let (sorted, reversed) = (binary_envelope(SORTED), binary_envelope(REVERSED));
        let alternate_base64 = binary_envelope(&format!("{}\n{}", &SORTED[..8], &SORTED[8..]));

        for (id, envelope, status, position) in [
            ("one", &json_a, StatusCode::ACCEPTED, 1),
            ("one", &json_b, StatusCode::OK, 1),
            ("one", &sorted, StatusCode::OK, 1),
            ("one", &reversed, StatusCode::CONFLICT, 1),
            ("one", &alternate_base64, StatusCode::CONFLICT, 1),
            ("two", &reversed, StatusCode::ACCEPTED, 2),
            ("two", &json_b, StatusCode::CONFLICT, 2),
        ] {
            let body = prepare(
                &runtime,
                Route::ControlInput,
                input("message_id", id, envelope),
            )
            .await
            .unwrap();
            let actual = runtime
                .append_message("stream-identity", "inbox", body, json!({}))
                .await
                .unwrap();
            assert_eq!(actual.0, status, "{}", actual.1);
            assert_eq!(actual.1["position"], position);
            if status == StatusCode::CONFLICT {
                assert_eq!(actual.1["reason"], "message_identity_conflict");
            }
        }
        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT position,payload_codec,payload_blob FROM workflow_inbound_stream_items ORDER BY position",
        ).fetch_all(&mut db(dir.path()).await).await.unwrap();
        assert_eq!(
            rows,
            [
                (1, "avro".into(), SORTED.into()),
                (2, "avro".into(), REVERSED.into())
            ]
        );
        let deliveries: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workflow_signal_records")
            .fetch_one(&mut db(dir.path()).await)
            .await
            .unwrap();
        assert_eq!(deliveries, 2);
        runtime.close().await;
    }

    #[tokio::test]
    async fn completion_normalizes_all_commands_before_receipt_history_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "completion-identity").await;
        let task = poll(&runtime).await;
        let task_id = task["task_id"].as_str().unwrap();
        let run_id = task["run_id"].as_str().unwrap();
        let (json_a, json_b) = (json_envelope(&map(A, B)), json_envelope(&map(B, A)));
        let (sorted, reversed) = (binary_envelope(SORTED), binary_envelope(REVERSED));
        let commands = |side_effect: &str, result: &str| {
            format!(
                r#"{{"type":"record_side_effect","result":{side_effect}}},{{"type":"complete_workflow","result":{result}}}"#
            )
        };
        let mut conn = db(dir.path()).await;
        let event_count = "SELECT COUNT(*) FROM workflow_history_events";
        let before: i64 = sqlx::query_scalar(event_count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let invalid = completion(
            &task,
            &commands(
                &json_a,
                r#"{"codec":"avro-json","value":{"value":null,"value":null}}"#,
            ),
        );
        assert!(
            prepare(&runtime, Route::WorkflowCompletion, invalid)
                .await
                .is_err()
        );
        let after: i64 = sqlx::query_scalar(event_count)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(after, before);
        let claim: (String, Option<String>) = sqlx::query_as(
            "SELECT status,(SELECT receipt FROM dw_task_completions c WHERE c.task_id=t.id) FROM workflow_tasks t WHERE id=$1",
        ).bind(task_id).fetch_one(&mut conn).await.unwrap();
        assert_eq!(claim, ("leased".into(), None));

        for (envelope, recorded) in [(&json_a, true), (&json_b, false), (&sorted, false)] {
            let body = prepare(
                &runtime,
                Route::WorkflowCompletion,
                completion(&task, &commands(envelope, envelope)),
            )
            .await
            .unwrap();
            let answer = runtime
                .complete_workflow(task_id, body, None, Some("1.20"))
                .await
                .unwrap();
            assert_eq!(answer["recorded"], recorded, "{answer}");
            if !recorded {
                assert_eq!(answer["reason"], "already_completed");
            }
        }
        let different = prepare(
            &runtime,
            Route::WorkflowCompletion,
            completion(&task, &commands(&sorted, &reversed)),
        )
        .await
        .unwrap();
        assert!(matches!(
            runtime.complete_workflow(task_id, different, None, Some("1.20")).await,
            Err(RuntimeError::Protocol {status: StatusCode::CONFLICT, response}) if response["recorded"] == false
        ));
        let outputs: Vec<(String,)> =
            sqlx::query_as("SELECT output FROM workflow_runs WHERE id=$1")
                .bind(run_id)
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(outputs, [(SORTED.into(),)]);
        let bundle = runtime
            .history_export("completion-identity", run_id, None)
            .await
            .unwrap()
            .to_string();
        assert!(bundle.contains(SORTED), "{bundle}");
        assert!(!bundle.contains(REVERSED) && !bundle.contains("avro-json"));
        runtime.close().await;
    }

    #[tokio::test]
    async fn keyed_signals_and_updates_reuse_the_retained_typed_intent() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime(dir.path()).await;
        start(&runtime, "typed-identity").await;
        let _ = poll(&runtime).await;
        let args = |map: &str| {
            format!(r#"{{"value":{{"durable_workflow.protocol.ArrayValue":{{"items":[{map}]}}}}}}"#)
        };
        let (json_a, json_b) = (
            json_envelope(&args(&map(A, B))),
            json_envelope(&args(&map(B, A))),
        );
        let codec = ValueCodec::new().unwrap();
        let sorted = codec
            .transcode_avro_json(args(&map(A, B)).as_bytes(), 2048)
            .unwrap();
        let reversed = codec
            .encode_ordered_value(&OrderedValue::Array(vec![OrderedValue::Map(vec![
                ("b".into(), OrderedValue::Long(2)),
                ("a".into(), OrderedValue::Long(1)),
            ])]))
            .unwrap();
        assert_ne!(sorted, reversed);
        let sorted_wire = binary_envelope(&sorted);
        let reversed_wire = binary_envelope(&reversed);

        let mut ids = None;
        for envelope in [&reversed_wire, &json_a, &json_b, &sorted_wire] {
            let signal = prepare(
                &runtime,
                Route::ControlInput,
                input("request_id", "same-signal", envelope),
            )
            .await
            .unwrap();
            let update = prepare(
                &runtime,
                Route::ControlInput,
                input("request_id", "same-update", envelope),
            )
            .await
            .unwrap();
            let signal = runtime
                .signal("typed-identity", None, "notify", signal, None)
                .await
                .unwrap();
            let (_, update) = runtime
                .update_workflow("typed-identity", None, "revise", update, None, None)
                .await
                .unwrap();
            let pair = (
                signal["command_id"].as_str().unwrap().to_owned(),
                update["update_id"].as_str().unwrap().to_owned(),
            );
            if let Some(expected) = &ids {
                assert_eq!(&pair, expected);
                assert_eq!(update["retained"], true);
            } else {
                assert_eq!(update["update_status"], "accepted", "{update}");
                ids = Some(pair);
            }
        }
        let different = json_envelope(&args(&map(
            r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":1.0}}}"#,
            B,
        )));
        let signal = prepare(
            &runtime,
            Route::ControlInput,
            input("request_id", "same-signal", &different),
        )
        .await
        .unwrap();
        let update = prepare(
            &runtime,
            Route::ControlInput,
            input("request_id", "same-update", &different),
        )
        .await
        .unwrap();
        assert!(
            matches!(runtime.signal("typed-identity", None, "notify", signal, None).await,
            Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict")
        );
        assert!(
            matches!(runtime.update_workflow("typed-identity", None, "revise", update, None, None).await,
            Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict")
        );
        let mut conn = db(dir.path()).await;
        for query in [
            "SELECT payload_codec,arguments FROM workflow_signal_records",
            "SELECT payload_codec,arguments FROM workflow_updates",
        ] {
            let rows: Vec<(String, String)> =
                sqlx::query_as(query).fetch_all(&mut conn).await.unwrap();
            assert_eq!(rows, [("avro".into(), reversed.clone())]);
        }

        for (id, first, changed) in [
            (
                "signed-zero",
                r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":0.0}}}"#,
                r#""a":{"value":{"durable_workflow.protocol.DoubleValue":{"double":-0.0}}}"#,
            ),
            (
                "unicode-spelling",
                r#""a":{"value":{"durable_workflow.protocol.StringValue":{"string":"\u00e9"}}}"#,
                r#""a":{"value":{"durable_workflow.protocol.StringValue":{"string":"e\u0301"}}}"#,
            ),
        ] {
            let first = json_envelope(&args(&map(first, B)));
            let changed = json_envelope(&args(&map(changed, B)));
            let prepare_case = |envelope| {
                prepare(
                    &runtime,
                    Route::ControlInput,
                    input("request_id", id, envelope),
                )
            };
            let first = prepare_case(&first).await.unwrap();
            let changed = prepare_case(&changed).await.unwrap();
            runtime
                .signal("typed-identity", None, "notify", first.clone(), None)
                .await
                .unwrap();
            let (_, update) = runtime
                .update_workflow("typed-identity", None, "revise", first, None, None)
                .await
                .unwrap();
            assert_eq!(update["update_status"], "accepted", "{update}");
            assert!(matches!(
                runtime.signal("typed-identity", None, "notify", changed.clone(), None).await,
                Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict"
            ));
            assert!(matches!(
                runtime.update_workflow("typed-identity", None, "revise", changed, None, None).await,
                Err(RuntimeError::Protocol {status: StatusCode::CONFLICT,response}) if response["reason"] == "request_id_conflict"
            ));
        }

        runtime.close().await;
    }
}
