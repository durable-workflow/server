//! The lease of a task in a cancelled run (Server #2199).
use chrono::{DateTime, Duration, Utc};

/// How long a worker may hold a task of a cancelled run without renewing it:
/// long enough for a database that hangs, and short enough that another worker
/// can still finish the cleanup after this one is lost.
pub(super) const SECONDS: i64 = 60;

/// The shortest lease that every worker can keep. **Don't shorten it:** while a
/// local activity runs, SDK PHP up to 3.70.0 renews its workflow task 10 seconds
/// after the last answer, whatever the lease is. With less than 15 seconds, a
/// worker that is alive loses its task, and the local activity runs twice.
/// Python renews at least every 5 seconds, Go, Rust and TypeScript every second.
/// For activities, all five go by the lease that they were given. Only a shorter
/// `DW_WORKFLOW_TASK_TIMEOUT` or the end of the cleanup time gives less.
///
/// A workflow task that its worker had before the request gets this lease,
/// because a worker can give it up without a word, to get the cancellation with
/// the next one, as SDK Go up to 1.28.0 does.
pub(super) const SHORTEST_SECONDS: i64 = 15;

/// How long a worker of a cancelled run may take to confirm an activity.
const RESERVATION_SECONDS: i64 = 10;

/// When a lease given at `at` ends. It takes at most a third of the time that is
/// left for the cleanup, but at least [`SHORTEST_SECONDS`], so that another worker can
/// also finish a short cleanup. It never lasts longer than the cleanup, nor than
/// a shorter ordinary lease.
pub(super) fn expiry(at: DateTime<Utc>, deadline: DateTime<Utc>, ordinary: i64) -> DateTime<Utc> {
    let share = ((deadline - at).num_seconds() / 3).clamp(SHORTEST_SECONDS, SECONDS);
    deadline.min(at + Duration::seconds(ordinary.min(share)))
}

/// When a reservation ends that a worker takes at `at` and doesn't confirm. A
/// worker confirms as soon as it has the answer to its poll. If it's gone, a
/// second and a third worker still have time, also in a cleanup of 30 seconds.
/// One that confirms too late starts nothing, so no step runs twice.
pub(super) fn reservation(at: DateTime<Utc>, deadline: DateTime<Utc>) -> DateTime<Utc> {
    at + ((deadline - at).max(Duration::zero()) / 3).min(Duration::seconds(RESERVATION_SECONDS))
}

/// Until when a cancellation waits for a step that it stopped at `begun`, if
/// the step's end never comes: a third of the time that is left for the
/// cleanup, but at least [`SHORTEST_SECONDS`], and never more than half of it.
/// So the workflow has at least half of that time to clean up.
pub(super) fn wait_limit(begun: DateTime<Utc>, deadline: DateTime<Utc>) -> DateTime<Utc> {
    let left = (deadline - begun).max(Duration::zero());
    begun + (left / 3).max(Duration::seconds(SHORTEST_SECONDS)).min(left / 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortest_limit_counts() {
        let at = Utc::now();
        let lease = |left: i64, ordinary: i64| (expiry(at, at + Duration::seconds(left), ordinary) - at).num_seconds();
        assert_eq!([lease(600, 300), lease(180, 300), lease(60, 300), lease(30, 300), lease(12, 300), lease(8, 300)], [60, 60, 20, 15, 12, 8]);
        let reserved = |left: i64| (reservation(at, at + Duration::seconds(left)) - at).num_seconds();
        assert_eq!([reserved(600), reserved(30), reserved(18), reserved(6), reserved(-5)], [10, 10, 6, 2, 0]);
        let wait = |left: i64| (wait_limit(at, at + Duration::seconds(left)) - at).num_seconds();
        assert_eq!([wait(600), wait(60), wait(30), wait(10), wait(-5)], [200, 20, 15, 5, 0]);
        assert_eq!([lease(600, 30), lease(600, 10), lease(-5, 300)], [30, 10, -5], "a shorter setting or the cleanup's end counts");
    }
}
