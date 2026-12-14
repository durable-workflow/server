//! The writer FIFO used while MySQL group commit is on (Server #1683,
//! `docs/design/mysql-group-commit.md`). Every writer in the process enters
//! it. The head collects the joinable members already waiting directly behind
//! it, never waiting for more, and an exclusive writer is a barrier.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
};
use tokio::{sync::Notify, time::{Instant, timeout_at}};

pub(super) struct Queue<T> {
    entries: Mutex<VecDeque<Entry<T>>>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self { entries: Mutex::default() }
    }
}

struct Entry<T> {
    signal: Arc<Signal>,
    deadline: Instant,
    work: Option<T>,
}

#[derive(Default)]
struct Signal {
    changed: Notify,
    joined: AtomicBool,
}

/// A queue position, which a leader keeps to put retries directly behind it.
#[derive(Clone)]
pub(super) struct Anchor(Arc<Signal>);

pub(super) struct Ticket<T> {
    queue: Arc<Queue<T>>,
    signal: Arc<Signal>,
    deadline: Instant,
}

pub(super) enum Admission<T> {
    Owner { ticket: Ticket<T>, work: Vec<T> },
    Joined,
}

impl<T> Queue<T> {
    #[cfg(test)]
    pub(super) fn pending(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    pub(super) fn enqueue(self: &Arc<Self>, work: Option<T>, deadline: Instant) -> Ticket<T> {
        let signal = Arc::new(Signal::default());
        self.entries.lock().unwrap().push_back(Entry { signal: signal.clone(), deadline, work });
        Ticket { queue: self.clone(), signal, deadline }
    }

    /// An exclusive entry directly behind `anchor`, ahead of everything that
    /// queued after it (a group member retried alone keeps its place). If
    /// the anchor has already left, the entry queues at the back.
    pub(super) fn enqueue_behind(self: &Arc<Self>, anchor: &Anchor, deadline: Instant) -> Ticket<T> {
        let signal = Arc::new(Signal::default());
        let mut entries = self.entries.lock().unwrap();
        let entry = Entry { signal: signal.clone(), deadline, work: None };
        match entries.iter().position(|entry| Arc::ptr_eq(&entry.signal, &anchor.0)) {
            Some(index) => entries.insert(index + 1, entry),
            None => entries.push_back(entry),
        }
        drop(entries);
        Ticket { queue: self.clone(), signal, deadline }
    }
}

impl<T> Ticket<T> {
    pub(super) fn anchor(&self) -> Anchor {
        Anchor(self.signal.clone())
    }

    pub(super) async fn enter(
        self,
        limit: usize,
        compatible: impl Fn(&T, &T) -> bool,
    ) -> Option<Admission<T>> {
        loop {
            let changed = self.signal.changed.notified();
            let admitted = {
                let mut entries = self.queue.entries.lock().unwrap();
                if self.signal.joined.load(Ordering::Relaxed) {
                    return Some(Admission::Joined);
                }
                if Instant::now() >= self.deadline {
                    return None;
                }
                if entries.front().is_some_and(|entry| Arc::ptr_eq(&entry.signal, &self.signal)) {
                    let mut work: Vec<_> = entries.front_mut().and_then(|entry| entry.work.take()).into_iter().collect();
                    while work.len() < limit && entries.get(1).is_some_and(|next| {
                        next.deadline > Instant::now()
                            && work.first().zip(next.work.as_ref()).is_some_and(|(first, next)| compatible(first, next))
                    }) {
                        let next = entries.remove(1).expect("adjacent member");
                        work.push(next.work.expect("eligible member"));
                        next.signal.joined.store(true, Ordering::Relaxed);
                        next.signal.changed.notify_one();
                    }
                    Some(work)
                } else {
                    None
                }
            };
            if let Some(work) = admitted {
                drop(changed);
                return Some(Admission::Owner { ticket: self, work });
            }
            // Recheck under the queue lock after a deadline so a successfully
            // joined member retains its response.
            let _ = timeout_at(self.deadline, changed).await;
        }
    }
}

impl<T> Drop for Ticket<T> {
    fn drop(&mut self) {
        let mut entries = self.queue.entries.lock().unwrap();
        if let Some(index) = entries.iter().position(|entry| Arc::ptr_eq(&entry.signal, &self.signal)) {
            entries.remove(index);
            if index == 0 && let Some(next) = entries.front() {
                next.signal.changed.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn groups_only_consecutive_compatible_waiters_up_to_its_limit() {
        let queue = Arc::new(Queue::default());
        let until = Instant::now() + Duration::from_secs(3);
        let Admission::Owner { ticket: active, work } =
            queue.enqueue(None, until).enter(4, |_: &&str, _| true).await.unwrap()
        else { panic!("idle writer owns the queue"); };
        assert!(work.is_empty());

        let first = queue.enqueue(Some("same"), until);
        let peer = queue.enqueue(Some("same"), until);
        let leftover = queue.enqueue(Some("same"), until);
        let barrier = queue.enqueue(None, until);
        let after = queue.enqueue(Some("same"), until);
        drop(active);

        let Admission::Owner { ticket, work } = first.enter(2, |a, b| a == b).await.unwrap()
        else { panic!("first queued writer owns the group"); };
        assert_eq!(work, ["same", "same"]);
        assert!(matches!(peer.enter(2, |a, b| a == b).await, Some(Admission::Joined)));
        drop(ticket);

        let Admission::Owner { ticket, work } = leftover.enter(4, |a, b| a == b).await.unwrap()
        else { panic!("leftover retains its original turn"); };
        assert_eq!(work, ["same"]);
        drop(ticket);
        let Admission::Owner { ticket, work } = barrier.enter(4, |a, b| a == b).await.unwrap()
        else { panic!("exclusive writer keeps its place"); };
        assert!(work.is_empty());
        drop(ticket);
        assert!(matches!(after.enter(4, |a, b| a == b).await, Some(Admission::Owner { .. })));
    }

    #[tokio::test]
    async fn a_retry_queued_behind_its_leader_keeps_its_place() {
        let queue = Arc::new(Queue::default());
        let until = Instant::now() + Duration::from_secs(3);
        let Admission::Owner { ticket: leader, .. } = queue.enqueue(None, until).enter(4, |_: &&str, _| true).await.unwrap()
        else { panic!("idle writer owns the queue"); };
        let later = queue.enqueue(Some("later"), until);
        let mut anchor = leader.anchor();
        let first = queue.enqueue_behind(&anchor, until);
        anchor = first.anchor();
        let second = queue.enqueue_behind(&anchor, until);
        assert_eq!(queue.pending(), 4);
        drop(leader);
        assert!(matches!(first.enter(1, |_, _| false).await, Some(Admission::Owner { .. })), "first retry is next");
        let Admission::Owner { ticket, work } = second.enter(1, |_, _| false).await.unwrap()
        else { panic!("second retry follows the first"); };
        assert!(work.is_empty(), "a retry is exclusive");
        drop(ticket);
        let Admission::Owner { work, .. } = later.enter(4, |_, _| true).await.unwrap()
        else { panic!("the later writer runs after both retries"); };
        assert_eq!(work, ["later"]);
    }

    #[tokio::test]
    async fn timed_out_and_dropped_waiters_cannot_take_or_hold_a_turn() {
        let queue = Arc::new(Queue::default());
        let until = Instant::now() + Duration::from_secs(3);
        let owner = queue.enqueue(None, until).enter(4, |_: &&str, _| true).await.unwrap();
        let timed_out = queue.enqueue(Some("expired"), Instant::now());
        let dropped = queue.enqueue(Some("dropped"), until);
        let live = queue.enqueue(Some("live"), until);
        assert!(timed_out.enter(4, |_, _| true).await.is_none());
        drop(dropped);
        drop(owner);
        let Admission::Owner { work, .. } = live.enter(4, |_, _| true).await.unwrap()
        else { panic!("live waiter owns the turn"); };
        assert_eq!(work, ["live"]);
    }
}
