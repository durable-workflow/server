//! In-process deterministic simulation hooks around the transition lock and
//! Server clock (Server #1960).
//!
//! Compiled only under `#[cfg(debug_assertions)]` so release binaries incur
//! zero overhead and expose no fault-injection or clock-skew surface.

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

static CLOCK_OFFSET_MS: AtomicI64 = AtomicI64::new(0);
static CLOCK_LIMIT_MS: AtomicI64 = AtomicI64::new(i64::MAX);
static TRANSITION_FAULTS_REMAINING: AtomicUsize = AtomicUsize::new(0);
static TRANSITION_COUNT: AtomicU64 = AtomicU64::new(0);

/// Sets the simulated clock offset (in milliseconds) added to `store::now()`.
pub fn set_clock_offset_ms(offset_ms: i64) {
    CLOCK_OFFSET_MS.store(offset_ms, Ordering::SeqCst);
}

/// The simulated time in microseconds: the machine's clock and the offset, but
/// no later than the limit.
pub fn clock_us() -> i64 {
    let limit = CLOCK_LIMIT_MS.load(Ordering::SeqCst);
    let at = chrono::Utc::now().timestamp_micros().saturating_add(CLOCK_OFFSET_MS.load(Ordering::SeqCst).saturating_mul(1000));
    at.min(limit.saturating_mul(1000))
}

/// Lets the clock go on from where it stands, for at most `ms`. A machine that
/// stalls then ends no pause and no lease.
pub fn limit_clock_ms(ms: i64) {
    let at = clock_us().div_euclid(1000);
    let ahead = chrono::Utc::now().timestamp_millis().saturating_add(clock_offset_ms()) - at;
    CLOCK_OFFSET_MS.fetch_sub(ahead.max(0), Ordering::SeqCst);
    CLOCK_LIMIT_MS.store(at.saturating_add(ms), Ordering::SeqCst);
}

/// Advances the simulated clock offset by `delta_ms` and returns the new offset.
pub fn advance_clock_ms(delta_ms: i64) -> i64 {
    let _ = CLOCK_LIMIT_MS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |limit| Some(limit.saturating_add(delta_ms)));
    CLOCK_OFFSET_MS.fetch_add(delta_ms, Ordering::SeqCst).saturating_add(delta_ms)
}

/// Returns the current simulated clock offset in milliseconds.
pub fn clock_offset_ms() -> i64 {
    CLOCK_OFFSET_MS.load(Ordering::Relaxed)
}

/// Arms the next `count` transition-lock acquisitions to fail with
/// `RuntimeError::TransitionQueueTimeout`, simulating transient write-path
/// unavailability at the transition lock boundary.
pub fn arm_transition_faults(count: usize) {
    TRANSITION_FAULTS_REMAINING.store(count, Ordering::SeqCst);
}

/// Disarms any pending transition-lock fault injections.
pub fn clear_transition_faults() {
    TRANSITION_FAULTS_REMAINING.store(0, Ordering::SeqCst);
}

/// Consumes one armed transition fault if any remain.
pub(crate) fn take_transition_fault() -> bool {
    let mut current = TRANSITION_FAULTS_REMAINING.load(Ordering::SeqCst);
    while current > 0 {
        match TRANSITION_FAULTS_REMAINING.compare_exchange_weak(
            current,
            current - 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

/// Records a transition-lock acquisition for deterministic schedule reporting.
pub(crate) fn record_transition() {
    TRANSITION_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Returns the total transition-lock acquisitions observed since the last reset.
pub fn transition_count() -> u64 {
    TRANSITION_COUNT.load(Ordering::Relaxed)
}

/// Resets the simulated clock's offset and limit, armed faults, and transition counter.
pub fn reset() {
    CLOCK_LIMIT_MS.store(i64::MAX, Ordering::SeqCst);
    CLOCK_OFFSET_MS.store(0, Ordering::SeqCst);
    TRANSITION_FAULTS_REMAINING.store(0, Ordering::SeqCst);
    TRANSITION_COUNT.store(0, Ordering::SeqCst);
}
