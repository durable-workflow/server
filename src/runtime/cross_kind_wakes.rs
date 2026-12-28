//! Remembers each opting-in worker's last observed cross-kind ready set per
//! registration so a task that becomes ready in the gap between two polls wakes
//! the next poll immediately without spinning on still-unclaimed tasks
//! (Server #2087).
use std::collections::HashMap;
use std::sync::Mutex;

const MAX_REMEMBERED_POLLERS: usize = 4096;

#[derive(Clone)]
pub(super) struct PollWakeSnapshot {
    pub(super) registration: String,
    pub(super) ready: Vec<String>,
}

#[derive(Default)]
pub(super) struct CrossKindWakes {
    snapshots: Mutex<HashMap<(String, String, String, String), PollWakeSnapshot>>,
}

impl CrossKindWakes {
    fn key(namespace: &str, worker_id: &str, queue: &str, kind: &str) -> (String, String, String, String) {
        (namespace.to_owned(), worker_id.to_owned(), queue.to_owned(), kind.to_owned())
    }

    pub(super) fn baseline(
        &self,
        namespace: &str,
        worker_id: &str,
        queue: &str,
        kind: &str,
        current: PollWakeSnapshot,
    ) -> PollWakeSnapshot {
        let key = Self::key(namespace, worker_id, queue, kind);
        let mut guard = self.snapshots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = guard.get(&key)
            && previous.registration == current.registration
        {
            return previous.clone();
        }
        if !guard.contains_key(&key) && guard.len() >= MAX_REMEMBERED_POLLERS {
            guard.clear();
        }
        guard.insert(key, current.clone());
        current
    }

    pub(super) fn remember(
        &self,
        namespace: &str,
        worker_id: &str,
        queue: &str,
        kind: &str,
        snapshot: PollWakeSnapshot,
    ) {
        let key = Self::key(namespace, worker_id, queue, kind);
        let mut guard = self.snapshots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.contains_key(&key) && guard.len() >= MAX_REMEMBERED_POLLERS {
            guard.clear();
        }
        guard.insert(key, snapshot);
    }

    pub(super) fn forget_claimed(&self, namespace: &str, worker_id: &str, queue: &str, ready_id: &str) {
        let mut guard = self.snapshots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for ((ns, worker, q, _), snapshot) in guard.iter_mut() {
            if ns == namespace && worker == worker_id && q == queue {
                snapshot.ready.retain(|id| id != ready_id);
            }
        }
    }
}
