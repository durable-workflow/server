//! What a worker's silence means (Server #2264).
//!
//! A worker that sends no heartbeat for `DW_WORKER_STALE_AFTER_SECONDS` counts
//! as gone, and others take over its work. That is wrong in two cases, both
//! after an outage:
//!
//! - The worker itself sends the request. With its current registration token
//!   it's plainly there, however old its last heartbeat is, so the request
//!   counts as one (`Store::hear`). The lease alone decides about a result.
//! - The Server couldn't hear anybody, because the database, the network or the
//!   Server itself was away. Then every worker looks silent, and the first one
//!   back would take the others' leases. Silence counts again once the workers
//!   have had one stale window to be heard (`Store::silence_counts`). Until
//!   then a lease of a worker that did die runs out as any other.
//!
//! The Server knows of an outage from a database that doesn't answer, from old
//! heartbeats when it starts, and from a worker that comes back.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A database that takes this long to begin a transaction was away.
pub(super) const STALLED: Duration = Duration::from_secs(5);

/// When this Server last couldn't hear its workers, shared by the stores of
/// all its namespaces.
#[derive(Clone, Default)]
pub(super) struct Deaf(Arc<Mutex<Option<Instant>>>);

impl Deaf {
    pub(super) fn note(&self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = Some(Instant::now());
    }

    pub(super) fn within(&self, window: Duration) -> bool {
        self.0.lock().unwrap_or_else(|error| error.into_inner()).is_some_and(|at| at.elapsed() < window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_counts_again_after_the_window() {
        let deaf = Deaf::default();
        let namespace = deaf.clone();
        assert!(!namespace.within(Duration::from_secs(60)));
        deaf.note();
        assert!(namespace.within(Duration::from_secs(60)));
        assert!(!namespace.within(Duration::ZERO));
    }
}
