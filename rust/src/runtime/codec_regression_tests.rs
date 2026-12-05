use super::{RuntimeError, envelope};
use crate::codec::{OrderedValue, ValueCodec, ingress_diagnosis};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs, path::Path};

fn tagged(value: &Value) -> OrderedValue {
    match value["type"].as_str().expect("tagged Value type") {
        "null" => OrderedValue::Null,
        "boolean" => OrderedValue::Boolean(value["value"].as_bool().unwrap()),
        "long" => OrderedValue::Long(
            value["value"]
                .as_i64()
                .or_else(|| value["value"].as_str()?.parse().ok())
                .expect("signed long"),
        ),
        "double" => OrderedValue::Double(
            value["value"]
                .as_f64()
                .or_else(|| value["value"].as_str()?.parse().ok())
                .expect("double"),
        ),
        "bytes" => OrderedValue::Bytes(STANDARD.decode(value["base64"].as_str().unwrap()).unwrap()),
        "string" => OrderedValue::String(value["value"].as_str().unwrap().to_owned()),
        "array" => OrderedValue::Array(
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(tagged)
                .collect(),
        ),
        "map" => OrderedValue::Map(
            value["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| {
                    (
                        entry["key"].as_str().unwrap().to_owned(),
                        tagged(&entry["value"]),
                    )
                })
                .collect(),
        ),
        unknown => panic!("unknown tagged Value type: {unknown}"),
    }
}

#[test]
fn native_executes_the_versioned_server_codec_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let policy: Value = serde_json::from_str(
        &fs::read_to_string(root.join("regression-corpus-policy.json")).unwrap(),
    )
    .unwrap();
    let selectors = policy["categories"]["codec"]["fixtures"]
        .as_array()
        .unwrap();
    let mut fixtures = BTreeSet::new();
    for selector in selectors {
        assert_eq!(selector["format"], "codec-regression-v1");
        let glob = selector["glob"].as_str().unwrap();
        if let Some(directory) = glob.strip_suffix("/*.json") {
            for entry in fs::read_dir(root.join(directory)).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                let name = name.to_str().unwrap();
                if !name.starts_with('.') && name.ends_with(".json") {
                    assert!(
                        fixtures.insert(entry.path()),
                        "duplicate fixture {directory}/{name}"
                    );
                }
            }
        } else {
            assert!(
                !glob.contains('*'),
                "unsupported codec fixture selector: {glob}"
            );
            assert!(fixtures.insert(root.join(glob)), "duplicate fixture {glob}");
        }
    }
    assert!(!fixtures.is_empty());

    let codec = ValueCodec::new().unwrap();
    for path in fixtures {
        let fixture: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(
            fixture["fixture_schema"],
            "durable-workflow.codec-regression/v1"
        );
        let id = fixture["id"].as_str().unwrap();
        let blob = fixture["framing"]["wire_base64"].as_str().unwrap();
        let protocol = &fixture["protocol"];
        let failure = &fixture["failure_policy"];
        let payload = json!({"payload": {"codec": protocol["codec"], "blob": blob}});

        match (
            failure["operation"].as_str(),
            fixture["framing"]["encoding"].as_str(),
        ) {
            (Some("round_trip"), Some("avro-single-object")) => {
                let blob = envelope(&payload, "payload").unwrap();
                let expected = tagged(&fixture["value"]);
                assert_eq!(codec.decode_ordered(&blob).unwrap(), expected, "{id}");
                assert_eq!(codec.encode_ordered_value(&expected).unwrap(), blob, "{id}");
            }
            (Some("decode_reject"), Some("utf8-json")) => {
                let error = envelope(&payload, "payload").unwrap_err();
                let RuntimeError::Refused { reason, .. } = error else {
                    panic!("{id}: expected a codec refusal, got {error:?}");
                };
                assert_eq!(reason, failure["error"].as_str().unwrap(), "{id}");
            }
            (Some("decode_reject"), Some("avro-single-object")) => {
                let blob = envelope(&payload, "payload").unwrap();
                let error = codec.decode_ordered(&blob).unwrap_err();
                let reason = format!("{}:", failure["error"].as_str().unwrap());
                assert!(
                    ingress_diagnosis(&blob, &error).starts_with(&reason),
                    "{id}: {error}"
                );
            }
            unsupported => {
                panic!("{id}: unsupported fixture operation and framing {unsupported:?}")
            }
        }
    }
}
