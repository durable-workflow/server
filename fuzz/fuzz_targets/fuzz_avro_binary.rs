#![no_main]

use base64::{Engine, engine::general_purpose::STANDARD};
use durable_workflow_server::codec::ValueCodec;
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

static CODEC: LazyLock<ValueCodec> = LazyLock::new(|| ValueCodec::new().expect("ValueCodec"));

fuzz_target!(|data: &[u8]| {
    // 1. Treat input as raw bytes wrapped in canonical base64.
    let encoded = STANDARD.encode(data);
    let _ = CODEC.validate_stored_inline(&encoded);
    let _ = CODEC.validate_inline_v1_structure(&encoded);
    if let Ok(value) = CODEC.decode(&encoded) {
        let canonical = CODEC.encode(&value).expect("valid decoded Value must re-encode");
        let reparsed = CODEC.decode(&canonical).expect("canonical frame must re-decode");
        assert_eq!(value, reparsed, "canonical binary round-trip mismatch");
    }
    if let Ok(ordered) = CODEC.decode_ordered(&encoded) {
        let canonical = CODEC
            .encode_ordered_value(&ordered)
            .expect("valid OrderedValue must re-encode");
        let reparsed = CODEC
            .decode_ordered(&canonical)
            .expect("canonical ordered frame must re-decode");
        assert_eq!(
            CODEC.encode_ordered_value(&reparsed).unwrap(),
            canonical,
            "ordered re-encoding must be idempotent"
        );
    }

    // 2. Also treat input directly as a base64 text blob if valid UTF-8.
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = CODEC.decode(text);
        let _ = CODEC.decode_ordered(text);
    }
});
