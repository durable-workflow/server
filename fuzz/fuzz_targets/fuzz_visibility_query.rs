#![no_main]

use durable_workflow_server::runtime::fuzz_visibility_query;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(query) = std::str::from_utf8(data) {
        fuzz_visibility_query(query);
    }
});
