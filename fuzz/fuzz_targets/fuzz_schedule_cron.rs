#![no_main]

use durable_workflow_server::runtime::fuzz_schedule_cron;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(expr) = std::str::from_utf8(data) {
        fuzz_schedule_cron(expr);
    }
});
