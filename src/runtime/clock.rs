//! The Server's clock.
use chrono::{DateTime, Utc};

pub(super) fn now() -> DateTime<Utc> {
    #[cfg(not(debug_assertions))]
    let millis = Utc::now().timestamp_millis();
    #[cfg(debug_assertions)]
    let millis = super::simulation::clock_us().div_euclid(1000);
    DateTime::from_timestamp_millis(millis).expect("current timestamp")
}
