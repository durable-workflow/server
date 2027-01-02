//! The Server's clock.
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicI64, Ordering};

pub(super) fn now() -> DateTime<Utc> {
    #[cfg(not(debug_assertions))]
    let millis = Utc::now().timestamp_millis();
    #[cfg(debug_assertions)]
    let millis = super::simulation::clock_us().div_euclid(1000);
    DateTime::from_timestamp_millis(millis).expect("current timestamp")
}

/// Says when a run's last event lies well ahead of this Server's clock: then
/// everything that the run records waits for the faster one. Once a minute is
/// enough, because it's about the Servers' clocks and not about the run.
pub(super) fn compare(run_id: &str, last_event: DateTime<Utc>) {
    const AHEAD_MS: i64 = 5_000;
    static SAID: AtomicI64 = AtomicI64::new(i64::MIN);
    let now = now().timestamp_millis();
    let ahead = last_event.timestamp_millis() - now;
    if ahead > AHEAD_MS && SAID.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |said| (now > said.saturating_add(60_000)).then_some(now)).is_ok() {
        eprintln!("{}", serde_json::json!({"event": "clock_behind_history", "level": "warning", "run_id": run_id, "ahead_ms": ahead,
            "message": "Another Server's clock is ahead of this one's. The run's next events get its time, and timers run out later."}));
    }
}
