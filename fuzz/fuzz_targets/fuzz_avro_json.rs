#![no_main]

use durable_workflow_server::codec::ValueCodec;
use libfuzzer_sys::fuzz_target;
use std::sync::LazyLock;

const PAYLOAD_LIMIT: usize = 256 * 1024;

static CODEC: LazyLock<ValueCodec> = LazyLock::new(|| ValueCodec::new().expect("ValueCodec"));

fuzz_target!(|data: &[u8]| {
    if let Ok(wire_base64) = CODEC.transcode_avro_json(data, PAYLOAD_LIMIT) {
        assert!(
            wire_base64.len() <= PAYLOAD_LIMIT,
            "transcoded base64 exceeded payload limit"
        );
        let ordered = CODEC
            .decode_ordered(&wire_base64)
            .expect("transcoded Avro JSON frame must decode cleanly");
        let reencoded = CODEC
            .encode_ordered_value(&ordered)
            .expect("decoded OrderedValue must re-encode cleanly");
        assert_eq!(reencoded, wire_base64, "transcoded frame must be canonical");
    }
});
