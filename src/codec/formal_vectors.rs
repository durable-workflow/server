//! Conformance against the Lean model's codec vectors
//! (`formal/vectors/codec-value-v1.json`, Server #1840). The model proves
//! that its reader reads back exactly what its writer writes; these checks
//! hold the Server's codec to the same bytes and the same refusals.

use super::ValueCodec;
use base64::{Engine, engine::general_purpose::STANDARD};

const PAYLOAD_LIMIT: usize = 2 * 1024 * 1024;

#[derive(serde::Deserialize)]
pub(crate) struct Vectors {
    fixture_schema: String,
    pub(crate) valid: Vec<Valid>,
    invalid: Vec<Invalid>,
    base64_strict_invalid: Vec<Invalid>,
    noncanonical: Vec<Noncanonical>,
    avro_json_ingress: Vec<Valid>,
    avro_json_invalid: Vec<JsonRefusal>,
}

#[derive(serde::Deserialize)]
struct JsonRefusal {
    id: String,
    avro_json: String,
    limit: usize,
    error: String,
}

#[derive(serde::Deserialize)]
struct Noncanonical {
    id: String,
    wire_base64: String,
    canonical_base64: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct Valid {
    pub(crate) id: String,
    pub(crate) avro_json: String,
    pub(crate) wire_base64: String,
}

#[derive(serde::Deserialize)]
struct Invalid {
    id: String,
    wire_base64: String,
}

pub(crate) fn vectors() -> Vectors {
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
        .stack_size(64 * 1024 * 1024)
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

/// Every non-canonical or malformed base64 vector is refused by strict RFC 4648
/// decoding (`STANDARD`), aligned with durable-workflow/.github#822 and #824.
#[test]
fn strict_base64_refuses_noncanonical_spellings() {
    let vectors = vectors();
    assert!(!vectors.base64_strict_invalid.is_empty());
    for case in &vectors.base64_strict_invalid {
        assert!(
            STANDARD.decode(&case.wire_base64).is_err(),
            "{}: strict RFC 4648 base64 accepted a refusal vector",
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

/// Avro JSON the writer never produces (another spelling of a number, a
/// member order other than sorted) is stored as the model reads it.
#[test]
fn the_server_reads_other_avro_json_spellings_as_the_model_does() {
    let codec = ValueCodec::new().unwrap();
    let vectors = vectors();
    assert!(!vectors.avro_json_ingress.is_empty());
    for case in &vectors.avro_json_ingress {
        let transcoded = codec
            .transcode_avro_json(case.avro_json.as_bytes(), PAYLOAD_LIMIT)
            .unwrap_or_else(|error| panic!("{}: {error}", case.id));
        assert_eq!(transcoded, case.wire_base64, "{}", case.id);
    }
}

/// The Server refuses what the model refuses, with the same error: the
/// model checks depth, then the value budget, then shape, member by member.
#[test]
fn the_server_refuses_avro_json_with_the_models_errors() {
    use super::avro_json::AvroJsonError;
    let codec = ValueCodec::new().unwrap();
    let vectors = vectors();
    assert!(!vectors.avro_json_invalid.is_empty());
    for case in &vectors.avro_json_invalid {
        let expected = match case.error.as_str() {
            "invalid_datum" => AvroJsonError::InvalidDatum,
            "duplicate_map_key" => AvroJsonError::DuplicateMapKey,
            "invalid_long" => AvroJsonError::InvalidLong,
            "invalid_double" => AvroJsonError::InvalidDouble,
            "invalid_bytes" => AvroJsonError::InvalidBytes,
            "depth_limit" => AvroJsonError::DepthLimit,
            "value_limit" => AvroJsonError::ValueLimit,
            "input_size" => AvroJsonError::InputSize,
            "output_size" => AvroJsonError::OutputSize,
            other => panic!("{}: unknown vector error {other}", case.id),
        };
        let actual = codec.transcode_avro_json(case.avro_json.as_bytes(), case.limit);
        assert_eq!(actual, Err(expected), "{}", case.id);
    }
}
