//! Conformance against the Lean model's codec vectors
//! (`formal/vectors/codec-value-v1.json`, Server #1840). The model proves
//! that its reader reads back exactly what its writer writes; these checks
//! hold the Server's codec to the same bytes and the same refusals.

use super::ValueCodec;
use base64::{Engine, engine::general_purpose::STANDARD};

const PAYLOAD_LIMIT: usize = 2 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    valid: Vec<Valid>,
    invalid: Vec<Invalid>,
    noncanonical: Vec<Noncanonical>,
}

#[derive(serde::Deserialize)]
struct Noncanonical {
    id: String,
    wire_base64: String,
    canonical_base64: String,
}

#[derive(serde::Deserialize)]
struct Valid {
    id: String,
    avro_json: String,
    wire_base64: String,
}

#[derive(serde::Deserialize)]
struct Invalid {
    id: String,
    wire_base64: String,
}

fn vectors() -> Vectors {
    let vectors: Vectors =
        serde_json::from_str(include_str!("../../formal/vectors/codec-value-v1.json")).unwrap();
    assert_eq!(
        vectors.fixture_schema,
        "durable-workflow.formal-codec-value/v1"
    );
    vectors
}

/// Avro JSON ingress writes the model's frame, and the ordered binary path
/// reads that frame and writes the same bytes back.
#[test]
fn the_server_writes_and_reads_the_models_frames() {
    // Deep vectors get the stack the runtime's own threads have.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(check_valid)
        .unwrap()
        .join()
        .unwrap();
}

fn check_valid() {
    let codec = ValueCodec::new().unwrap();
    let vectors = vectors();
    assert!(!vectors.valid.is_empty());
    for case in &vectors.valid {
        let transcoded = codec
            .transcode_avro_json(case.avro_json.as_bytes(), PAYLOAD_LIMIT)
            .unwrap_or_else(|error| panic!("{}: {error}", case.id));
        assert_eq!(
            transcoded, case.wire_base64,
            "{}: Avro JSON ingress",
            case.id
        );
        codec
            .decode(&case.wire_base64)
            .unwrap_or_else(|error| panic!("{}: {error}", case.id));
        let ordered = codec
            .decode_ordered(&case.wire_base64)
            .unwrap_or_else(|error| panic!("{}: {error}", case.id));
        assert_eq!(
            codec.encode_ordered_value(&ordered).unwrap(),
            case.wire_base64,
            "{}: ordered re-encoding",
            case.id
        );
    }
}

/// Every frame the model refuses, the Server refuses too.
#[test]
fn the_server_refuses_the_models_refusals() {
    let codec = ValueCodec::new().unwrap();
    let vectors = vectors();
    assert!(!vectors.invalid.is_empty());
    for case in &vectors.invalid {
        STANDARD
            .decode(&case.wire_base64)
            .unwrap_or_else(|error| panic!("{}: vector base64: {error}", case.id));
        assert!(
            codec.decode(&case.wire_base64).is_err(),
            "{}: decode accepted a refused frame",
            case.id
        );
        assert!(
            codec.decode_ordered(&case.wire_base64).is_err(),
            "{}: ordered decode accepted a refused frame",
            case.id
        );
    }
}

/// Frames the writer would not produce (a redundant varint byte, a second
/// array block, a repeated map key) read as the model reads them, and write
/// back in canonical form.
#[test]
fn the_server_reads_noncanonical_frames_as_the_model_does() {
    let codec = ValueCodec::new().unwrap();
    let vectors = vectors();
    assert!(!vectors.noncanonical.is_empty());
    for case in &vectors.noncanonical {
        let ordered = codec
            .decode_ordered(&case.wire_base64)
            .unwrap_or_else(|error| panic!("{}: {error}", case.id));
        assert_eq!(
            codec.encode_ordered_value(&ordered).unwrap(),
            case.canonical_base64,
            "{}",
            case.id
        );
    }
}
