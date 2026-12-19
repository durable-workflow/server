#![no_main]

use base64::{Engine, engine::general_purpose::STANDARD};
use durable_workflow_server::codec::fuzz_protected_envelope;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Exercise both raw bytes (malformed base64) and valid base64 wrapping arbitrary frames.
    fuzz_protected_envelope(data);
    let encoded = STANDARD.encode(data);
    fuzz_protected_envelope(encoded.as_bytes());
});
