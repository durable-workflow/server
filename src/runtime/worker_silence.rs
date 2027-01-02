//! What a worker's silence means (Server #2264).
//!
//! A worker that sends no heartbeat for `DW_WORKER_STALE_AFTER_SECONDS` counts
//! as gone, and others take over its work. That is wrong in two cases, both
//! after an outage:
//!
//! - The worker itself sends the request. With its current registration token
//!   it's plainly there, however old its last heartbeat is, so the request
//!   counts as one (`Store::hears_again`). So a worker that only renews its
//!   tasks keeps them. The lease alone decides about a result.
//! - The Server couldn't hear anybody, because the database, the network or the
//!   Server itself was away. Then every worker looks silent, and the first one
//!   back would take the others' leases. Silence counts again once the workers
//!   have had one stale window to be heard (`Store::silence_counts`). Until
//!   then a lease of a worker that did die runs out as any other.
//!
//! The Server knows of an outage from a database that doesn't answer, from its
//! own sleep that takes too long (`Deaf::watch`), from old heartbeats when it
//! starts, and from a worker that comes back.
//!
//! An activity's deadlines follow the same rule (Server #2318), and shorter
//! pauses matter there:
//!
//! - A report counts from its arrival (`arrived`), however long it then waits
//!   for the database.
//! - Deadlines are judged by the start of the maintenance pass before the last
//!   one (`Deaf::judged`). After a pause of the whole Server, the reports that
//!   came in meanwhile so get their turn first.
//! - A `heartbeat_timeout` counts again once the worker has had that long to be
//!   heard after a pause (`Deaf::paused_within`).
use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A database that takes this long to begin a transaction was away.
const STALLED: Duration = Duration::from_secs(5);
/// A pause that a heartbeat may have fallen into.
const PAUSED: Duration = Duration::from_secs(1);

tokio::task_local! { static ARRIVED: DateTime<Utc>; }

/// When the request that this task answers arrived. Without one, now.
pub(super) fn arrived() -> DateTime<Utc> {
    ARRIVED.try_with(|at| *at).unwrap_or_else(|_| super::clock::now())
}

/// Runs `work` for a request that arrived at `at`.
pub(super) fn for_arrival<F: Future>(at: DateTime<Utc>, work: F) -> impl Future<Output = F::Output> {
    ARRIVED.scope(at, work)
}

/// When this Server last couldn't hear its workers, shared by the stores of
/// all its namespaces.
#[derive(Clone)]
pub(super) struct Deaf(Arc<Mutex<Pauses>>);

struct Pauses {
    /// The end of the last outage.
    away: Option<Instant>,
    /// The end of the last pause, short or long.
    paused: Option<Instant>,
    /// When the last two maintenance passes started.
    passes: [DateTime<Utc>; 2],
}

impl Default for Deaf {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Pauses { away: None, paused: None, passes: [super::clock::now(); 2] })))
    }
}

impl Deaf {
    fn pauses(&self) -> MutexGuard<'_, Pauses> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn note(&self) {
        self.waited(STALLED);
    }

    /// The Server stood still for `pause`, and it's over.
    pub(super) fn waited(&self, pause: Duration) {
        let mut pauses = self.pauses();
        if pause >= PAUSED {
            pauses.paused = Some(Instant::now());
        }
        if pause >= STALLED {
            pauses.away = Some(Instant::now());
        }
    }

    /// Notices when the whole process stands still, by a sleep that takes too
    /// long. It runs beside the maintenance passes, so a slow one is no pause.
    pub(super) async fn watch(&self) {
        const NAP: Duration = Duration::from_millis(250);
        loop {
            let started = Instant::now();
            tokio::time::sleep(NAP).await;
            self.waited(started.elapsed().saturating_sub(NAP));
        }
    }

    pub(super) fn within(&self, window: Duration) -> bool {
        self.pauses().away.is_some_and(|at| at.elapsed() < window)
    }

    pub(super) fn paused_within(&self, window: Duration) -> bool {
        self.pauses().paused.is_some_and(|at| at.elapsed() < window)
    }

    /// A maintenance pass starts at `at`.
    pub(super) fn pass(&self, at: DateTime<Utc>) {
        let passes = &mut self.pauses().passes;
        *passes = [passes[1], at];
    }

    /// The time up to which reports have had their turn.
    pub(super) fn judged(&self) -> DateTime<Utc> {
        self.pauses().passes[0]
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

    #[test]
    fn a_short_pause_matters_to_heartbeats_alone() {
        let deaf = Deaf::default();
        let minute = Duration::from_secs(60);
        deaf.waited(Duration::from_millis(900));
        assert!(!deaf.paused_within(minute));
        deaf.waited(Duration::from_secs(2));
        assert_eq!((deaf.paused_within(minute), deaf.within(minute)), (true, false));
        deaf.waited(STALLED);
        assert_eq!((deaf.paused_within(minute), deaf.within(minute)), (true, true));
        assert!(!deaf.paused_within(Duration::ZERO));
    }

    // The first pass after a pause still judges by the time before it.
    #[test]
    fn deadlines_are_judged_one_pass_behind() {
        let deaf = Deaf::default();
        let start = deaf.judged();
        let [last, after] = [250, 5000].map(|ms| start + chrono::Duration::milliseconds(ms));
        deaf.pass(last);
        assert_eq!(deaf.judged(), start);
        deaf.pass(after);
        assert_eq!(deaf.judged(), last);
        deaf.pass(after + chrono::Duration::milliseconds(250));
        assert_eq!(deaf.judged(), after);
    }
}
