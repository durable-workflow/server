//! A FIFO for the experimental continuation group-commit path. A leader
//! collects already waiting compatible members without delaying an idle turn.
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
};
use tokio::{sync::Notify, time::{Instant, timeout_at}};

pub(super) const MAX_GROUP_TURNS: usize = 4;

pub(super) struct Queue<T> {
    entries: Mutex<VecDeque<Entry<T>>>,
    committed: Mutex<BTreeMap<Arc<str>, [u64; MAX_GROUP_TURNS]>>,
}

impl<T> Default for Queue<T> {
    fn default() -> Self {
        Self { entries: Mutex::default(), committed: Mutex::default() }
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

    pub(super) fn record_commit(&self, namespace: &Arc<str>, members: usize) {
        if members > 0 {
            let mut committed = self.committed.lock().unwrap();
            let counts = committed.entry(namespace.clone()).or_default();
            counts[members - 1] = counts[members - 1].saturating_add(1);
        }
    }

    pub(super) fn committed_groups(&self, namespace: &str) -> [u64; MAX_GROUP_TURNS] {
        self.committed.lock().unwrap().get(namespace).copied().unwrap_or_default()
    }

    pub(super) fn enqueue(self: &Arc<Self>, work: Option<T>, deadline: Instant) -> Ticket<T> {
        let signal = Arc::new(Signal::default());
        self.entries.lock().unwrap().push_back(Entry { signal: signal.clone(), deadline, work });
        Ticket { queue: self.clone(), signal, deadline }
    }
}

impl<T> Ticket<T> {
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
