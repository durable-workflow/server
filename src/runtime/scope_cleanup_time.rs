//! A cancelled scope's times (Server #2054). A delivery is never too late:
//! the request records a far date, which released SDKs read as the end of the
//! cleanup time and as the last moment of a delivery. The cleanup time itself
//! starts when a worker prepares the delivery, and only the Server applies it:
//! to the child workflows that the scope cancels, and to the wait for a
//! `wait_cancellation_completed` activity to stop.
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

/// How far away the date in a request is. MySQL and MariaDB store the dates
/// that follow from it as `timestamp`, which ends in January 2038.
const FAR_DAYS: i64 = 365;

/// The request's field with the cleanup time as the workflow asked for it.
pub(super) const TIMEOUT: &str = "cleanup_timeout_seconds";
/// The end of the cleanup time, in the prepared and the delivered event.
pub(super) const ENDS: &str = "cleanup_ends_at";
/// What a worker sends to get [`ENDS`]. A worker that doesn't know the field
/// works out the remaining time from the far date. If its successor found the
/// real end in the same history, a timer set from it would differ in a replay.
pub(super) const ACCEPTS: &str = "accepts_cleanup_ends_at";

/// Whether a worker asks for [`ENDS`].
pub(super) fn accepted_by(body: &Value) -> bool {
    body[ACCEPTS] == true
}

/// The date a request records at `at`: the run's own deadline, if that is
/// earlier than the far date.
pub(super) fn far(at: DateTime<Utc>, run: [Option<DateTime<Utc>>; 2]) -> DateTime<Utc> {
    after(at, run.into_iter().flatten().fold(at + Duration::days(FAR_DAYS), DateTime::min))
}

/// A cleanup's `deadline` in a request of `at`. If a Server with a faster
/// clock wrote the run's last event, `at` can be later than the run's time
/// limit, and the SDKs refuse a deadline that isn't after its request. The run
/// still ends at its limit.
pub(super) fn after(at: DateTime<Utc>, deadline: DateTime<Utc>) -> DateTime<Utc> {
    if deadline > at { deadline } else { at + Duration::seconds(1) }
}

/// The cleanup time of a recorded request. A request from an older Server, or
/// one the run's own cancellation brought, has only its two dates.
pub(super) fn timeout(request: &Value) -> Duration {
    if let Some(seconds) = request[TIMEOUT].as_i64() {
        return Duration::seconds(seconds);
    }
    let root = &request["cancellation"]["root_context"];
    match (date(&root["requested_at"]), date(&root["cleanup_deadline_at"])) {
        (Some(from), Some(to)) => (to - from).max(Duration::zero()),
        _ => Duration::zero(),
    }
}

/// When the cleanup time that starts at `from` ends: with the run's time at
/// the latest.
pub(super) fn end(request: &Value, from: DateTime<Utc>, run_ends: Option<DateTime<Utc>>) -> DateTime<Utc> {
    let end = from + timeout(request);
    run_ends.map_or(end, |run_ends| end.min(run_ends))
}

fn date(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|at| at.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_request_reaches_as_far_as_its_run_and_its_cleanup_time_starts_later() {
        let at = |text: &str| date(&json!(text)).unwrap();
        let start = at("2026-12-25T06:00:00Z");
        assert_eq!(far(start, [None, None]), at("2027-12-25T06:00:00Z"));
        assert_eq!(far(start, [Some(at("2026-12-26T06:00:00Z")), Some(at("2026-12-25T07:00:00Z"))]), at("2026-12-25T07:00:00Z"));

        let request = json!({"cleanup_timeout_seconds": 30});
        let late = at("2026-12-25T09:00:00Z");
        assert_eq!(end(&request, late, None), at("2026-12-25T09:00:30Z"));
        assert_eq!(end(&request, late, Some(at("2026-12-25T09:00:10Z"))), at("2026-12-25T09:00:10Z"));

        // From a Server that recorded only the two dates.
        let older = json!({"cancellation": {"root_context": {"requested_at": "2026-12-25T06:00:00.000000Z",
            "cleanup_deadline_at": "2026-12-25T06:00:45.000000Z"}}});
        assert_eq!(end(&older, late, None), at("2026-12-25T09:00:45Z"));
        assert_eq!(timeout(&json!({})), Duration::zero());
        assert!(accepted_by(&json!({"accepts_cleanup_ends_at": true})) && !accepted_by(&json!({"accepts_cleanup_ends_at": "yes"})));
    }
}
