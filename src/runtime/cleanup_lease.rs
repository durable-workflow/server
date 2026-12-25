//! The lease of a task in a cancelled run (Server #2199).
use chrono::{DateTime, Duration, Utc};

/// How long a worker may hold a task of a cancelled run without renewing it:
/// long enough for a database that hangs, and short enough that another worker
/// can still finish the cleanup after this one is lost.
pub(super) const SECONDS: i64 = 60;

/// The same for a workflow task that its worker had before the request. A
/// worker can give it up without a word, to get the cancellation with the next
/// one, and the run waits for that until the lease ends.
pub(super) const BEFORE_REQUEST_SECONDS: i64 = 10;

/// When a lease given at `at` ends: never after the cleanup's deadline, nor
/// after a shorter ordinary lease.
pub(super) fn expiry(at: DateTime<Utc>, deadline: DateTime<Utc>, ordinary: i64) -> DateTime<Utc> {
    deadline.min(at + Duration::seconds(ordinary.min(SECONDS)))
}

/// The same for a workflow task: at most a third of the time that is left, but
/// at least ten seconds. So if its worker is lost, another one can still clean
/// up, also when the cleanup time is short.
pub(super) fn workflow_task(at: DateTime<Utc>, deadline: DateTime<Utc>, ordinary: i64) -> DateTime<Utc> {
    expiry(at, deadline, ordinary.min(((deadline - at).num_seconds() / 3).max(10)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortest_limit_counts() {
        let at = Utc::now();
        let lease = |left: i64, ordinary: i64| (expiry(at, at + Duration::seconds(left), ordinary) - at).num_seconds();
        assert_eq!([lease(600, 300), lease(600, 30), lease(20, 300), lease(-5, 300)], [60, 30, 20, -5]);
    }

    #[test]
    fn a_workflow_task_leaves_time_for_another_worker() {
        let at = Utc::now();
        let lease = |left: i64, ordinary: i64| (workflow_task(at, at + Duration::seconds(left), ordinary) - at).num_seconds();
        assert_eq!([lease(600, 60), lease(180, 60), lease(60, 60), lease(30, 60), lease(12, 60), lease(8, 60)], [60, 60, 20, 10, 10, 8]);
        assert_eq!([lease(600, 5), lease(600, BEFORE_REQUEST_SECONDS), lease(-5, 60)], [5, 10, -5]);
    }
}
