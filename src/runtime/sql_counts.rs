//! Test-only counts of prepared statements in one measured async operation.
//! SQL templates are counted before binding. No values or payloads are kept.
use std::{cell::RefCell, collections::BTreeMap, future::Future};

#[derive(Default)]
pub(super) struct Counts(BTreeMap<&'static str, usize>, Locked);

/// Server #1683: the statements counted while this task held the writer
/// lock, that is while a transition's transaction it opened was live.
#[derive(Default)]
struct Locked {
    open: usize,
    counts: BTreeMap<&'static str, usize>,
}

impl Counts {
    pub(super) fn total(&self) -> usize { self.0.values().sum() }
    pub(super) fn count(&self, sql: &'static str) -> usize { self.0.get(sql).copied().unwrap_or(0) }
    /// How often `sql` ran while the measured task held the writer lock.
    pub(super) fn locked(&self, sql: &'static str) -> usize { self.1.counts.get(sql).copied().unwrap_or(0) }
    /// Every counted template with its count, for a failure message.
    pub(super) fn entries(&self) -> Vec<(&'static str, usize)> { self.0.iter().map(|(sql, count)| (*sql, *count)).collect() }
    pub(super) fn count_prefix(&self, prefix: &str) -> usize {
        self.0.iter().filter(|(sql,_)| sql.starts_with(prefix)).map(|(_,count)| count).sum()
    }
}

tokio::task_local! { static COUNTS: RefCell<Counts>; }

pub(super) fn record(sql: &'static str) {
    let _ = COUNTS.try_with(|counts| {
        let mut counts = counts.borrow_mut();
        *counts.0.entry(sql).or_default() += 1;
        if counts.1.open > 0 {
            *counts.1.counts.entry(sql).or_default() += 1;
        }
    });
}

/// Held by a transition's transaction from the moment it holds the writer
/// lock until the transaction ends.
pub(super) struct WriterLock(());

impl WriterLock {
    pub(super) fn held() -> Self {
        let _ = COUNTS.try_with(|counts| counts.borrow_mut().1.open += 1);
        Self(())
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        let _ = COUNTS.try_with(|counts| {
            let mut counts = counts.borrow_mut();
            counts.1.open = counts.1.open.saturating_sub(1);
        });
    }
}

/// Runs `future` with a fresh count and returns its output with the count.
///
/// Not an `async fn`: the measured future and the task-local scope are boxed
/// here, so neither the caller's poll frame nor this scope's holds them
/// inline (Server #1995). A debug poll frame reserves room for every future
/// it awaits, so an inline measured transition cost its callers over 1 MiB of
/// a test thread's 2 MiB stack.
pub(super) fn measure<F: Future>(future: F) -> impl Future<Output = (F::Output, Counts)> {
    let future = Box::pin(future);
    Box::pin(COUNTS.scope(RefCell::new(Counts::default()), async move {
        let result = future.await;
        (result, COUNTS.with(|counts| counts.replace(Counts::default())))
    }))
}
