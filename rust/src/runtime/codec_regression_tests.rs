use super::{Runtime, RuntimeError, bundle_verifier::hex, envelope, router};
use crate::codec::{OrderedValue, ValueCodec, ingress_diagnosis};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, path::Path};
use tower::ServiceExt;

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

async fn workflow_request(
    app: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .header("x-durable-workflow-control-plane-version", "2")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn assert_public_boundary(
    id: &str,
    digest: Option<&str>,
    assertion: &str,
    matches: bool,
    observed: impl std::fmt::Debug,
) {
    if let Some(digest) = digest {
        let outcome = if matches { "pass" } else { "fail" };
        println!(
            "\ndurable-workflow-native-codec-assertion/v1:{id}:{digest}:{assertion}:{outcome}"
        );
    }
    assert!(matches, "{id}: {assertion} failed: {observed:?}");
}

#[tokio::test]
async fn native_executes_the_versioned_server_codec_corpus() {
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
    let proof_fixture = std::env::var_os("DW_NATIVE_CODEC_PROOF_FIXTURE");
    if let Some(fixture) = &proof_fixture {
        let fixture = root.join(fixture);
        fixtures.retain(|path| *path == fixture);
        assert_eq!(
            fixtures.len(),
            1,
            "proof fixture is missing from the corpus"
        );
    }
    assert!(!fixtures.is_empty());

    let directory = tempfile::tempdir().unwrap();
    let runtime = Runtime::open(
        directory
            .path()
            .join("codec-corpus.sqlite")
            .to_str()
            .unwrap(),
        "test-token".into(),
    )
    .await
    .unwrap();
    let app = router(runtime.clone());
    let codec = ValueCodec::new().unwrap();
    for (number, path) in fixtures.into_iter().enumerate() {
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
        let wire = json!({"codec": protocol["codec"], "blob": blob});

        let workflow_id = format!("codec-regression-{number}");
        let (status, response) = workflow_request(
            &app,
            Method::POST,
            "/api/workflows",
            Some(
                json!({"workflow_id":workflow_id,"workflow_type":"codec-regression",
                "task_queue":"codec-regression","input":wire}),
            ),
        )
        .await;
        let (describe_status, description) = workflow_request(
            &app,
            Method::GET,
            &format!("/api/workflows/{workflow_id}"),
            None,
        )
        .await;
        let digest = proof_fixture
            .as_ref()
            .map(|_| hex(&Sha256::digest(STANDARD.decode(blob).unwrap())));
        let observed = (status, &response, describe_status, &description);
        if failure["operation"] == "round_trip" {
            let accepted = status == StatusCode::CREATED
                && describe_status == StatusCode::OK
                && description["input_envelope"] == wire;
            assert_public_boundary(
                id,
                digest.as_deref(),
                "workflow_input_envelope",
                accepted,
                observed,
            );
        } else {
            let field = if fixture["framing"]["encoding"] == "utf8-json" {
                "input.codec"
            } else {
                "input.blob"
            };
            let reason = format!("{}:", failure["error"].as_str().unwrap());
            let refused = status == StatusCode::UNPROCESSABLE_ENTITY
                && response["reason"] == "validation_failed"
                && describe_status == StatusCode::NOT_FOUND
                && response["errors"][field][0]
                    .as_str()
                    .is_some_and(|error| error.contains(&reason));
            assert_public_boundary(
                id,
                digest.as_deref(),
                "workflow_input_refusal",
                refused,
                observed,
            );
        }

        let payload = json!({"payload": wire});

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
    runtime.close().await;
}
