//! Why a worker's request is refused when its registration can't act.

/// The registration was replaced, or its last heartbeat is too old.
pub(super) const STALE: &str = "stale_worker_registration";

/// The reason when the Server has no record of the worker: it was deleted, or
/// the database is a new one. Nobody else holds the ID then, so the worker can
/// register again (Server #2144).
pub(super) const NOT_REGISTERED: &str = "worker_not_registered";
