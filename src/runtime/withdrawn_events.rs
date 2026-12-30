//! The events that no longer count in a run's history (Server #2331).
//!
//! A signal that the workflow couldn't read is withdrawn (`arrivals/withdrawal.rs`).
//! History only grows, so the signal's `SignalRejected` lists the events that
//! went with it. Everyone who reads what a run has done leaves them out.
use serde_json::Value;
use std::collections::HashSet;

/// The reason in a worker's report that a signal doesn't fit, and the reason
/// for which the signal is then rejected.
pub(super) const UNFIT: &str = "invalid_signal_arguments";
pub(super) const WITHDRAWN: &str = "withdrawn_history_sequences";

/// The sequences of the events that no longer count.
pub(super) fn withdrawn<'a>(events: impl IntoIterator<Item = (&'a str, &'a Value)>) -> HashSet<i64> {
    events.into_iter().filter(|(kind, _)| *kind == "SignalRejected")
        .flat_map(|(_, payload)| payload[WITHDRAWN].as_array().into_iter().flatten().filter_map(Value::as_i64)).collect()
}
