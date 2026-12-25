//! The lease of a task in a cancelled run (Server #2199).
use chrono::{DateTime, Duration, Utc};

/// How long a worker may hold a task of a cancelled run without renewing it:
/// long enough for a database that hangs, and short enough that another worker
/// can still finish the cleanup after this one is lost.
pub(super) const SECONDS: i64 = 60;

/// When a lease given at `at` ends: never after the cleanup's deadline, nor
/// after a shorter ordinary lease.
pub(super) fn expiry(at: DateTime<Utc>, deadline: DateTime<Utc>, ordinary: i64) -> DateTime<Utc> {
    deadline.min(at + Duration::seconds(ordinary.min(SECONDS)))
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
}
