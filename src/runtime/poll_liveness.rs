//! A poll that carries its worker's current registration token shows that the
//! worker is running, so an old heartbeat alone never answers it
//! `stale_worker_registration` (Server #2033). After an outage a worker's
//! first request is often a poll. Answering it stale makes the PHP and
//! TypeScript SDKs register again, and a registration that replaces another
//! takes back the activities the worker is still running.
//!
//! Only a poll already answered stale is looked at again, so other polls cost
//! nothing extra. If its token is the active registration's, the poll counts
//! as a heartbeat from the moment it arrived, and it runs again for the rest
//! of its wait. Counting from its arrival, not from now, keeps a poll whose
//! worker died while it was held from extending the registration.
//!
//! A registration that was replaced, or superseded because its workflow leases
//! were recovered, is never renewed: its poll stays stale. A registration that
//! is gone answers `worker_not_registered` (Server #2144).
use super::backend::Backend;
use super::worker_poll_fence::{FENCE_ROW, WorkerPollFence};
use super::worker_refusals::{NOT_REGISTERED, STALE};
use super::{Result, execution::Storage, refuse, store::now, text};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// How often one request is run again. Renewing from the arrival time takes
/// one repeat; the second covers a heartbeat racing the first.
const REPEATS: u8 = 2;

/// What became of the registration behind a poll answered stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Renewal {
    /// The token is not the active registration's: the poll is stale.
    Replaced,
    /// The Server has no record of the worker.
    Gone,
    /// The registration is current again, or already was.
    Fresh,
    /// The registration is the poll's own, but the poll arrived longer ago
    /// than the stale window. It ends empty, and the next poll renews.
    Aged,
}

/// Whether `row` (`FENCE_ROW`) is the active registration that `body` polls
/// for and whose token it carries. Without a token nothing says which process
/// polls.
fn owned<DB: Backend>(row: &DB::Row, body: &Value) -> Result<bool> {
    let Some(token) = body["registration_token"].as_str() else { return Ok(false); };
    Ok(DB::optional_string(row, "status")?.as_deref() == Some("active")
        && DB::optional_string(row, "task_queue")?.as_deref() == Some(text(body, "task_queue")?)
        && WorkerPollFence::snapshot::<DB>(row)?.owns_incarnation(token))
}

store_methods! {
    /// Whether a poll carries its worker's active registration token, however
    /// old the last heartbeat is.
    pub(super) async fn polls_as_active_registration(&self, body: &Value) -> Result<bool> {
        if !body["registration_token"].is_string() {
            return Ok(false);
        }
        let row = Self::query(FENCE_ROW).bind(self.namespace.as_ref()).bind(text(body, "worker_id")?)
            .fetch_optional(&self.pool).await?;
        row.map_or(Ok(false), |row| owned::<DB>(&row, body))
    }

    /// Counts a poll that arrived at `arrived` with its registration token as
    /// a heartbeat. It is decided under the write lock, so a recovery of the
    /// worker's leases or a replacement that committed first wins.
    pub(super) async fn renew_polling_registration(&self, body: &Value, arrived: DateTime<Utc>) -> Result<Renewal> {
        let worker_id = text(body, "worker_id")?;
        let mut tx = self.begin().await?;
        let row = Self::query(FENCE_ROW).bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&mut *tx).await?;
        let Some(row) = row else { return Ok(Renewal::Gone); };
        if !owned::<DB>(&row, body)? {
            return Ok(Renewal::Replaced);
        }
        let mut heard = DB::optional_instant(&row, "last_heartbeat_at")?;
        if heard.is_none_or(|heard| heard < arrived) {
            Self::query("UPDATE workflow_worker_registrations SET last_heartbeat_at=$1,updated_at=$2 WHERE namespace=$3 AND worker_id=$4")
                .bind(DB::bind_time(arrived)).bind(DB::bind_time(arrived))
                .bind(self.namespace.as_ref()).bind(worker_id).execute(&mut *tx).await?;
            heard = Some(arrived);
        }
        tx.commit().await?;
        let cutoff = now() - chrono::Duration::seconds(self.worker_stale_after_seconds);
        Ok(if heard.is_some_and(|heard| heard >= cutoff) { Renewal::Fresh } else { Renewal::Aged })
    }
}

/// An answer that can say its poll's registration is stale.
pub(super) trait PollAnswer {
    fn status(&mut self) -> Option<&mut Value>;
}

impl PollAnswer for Value {
    fn status(&mut self) -> Option<&mut Value> {
        self.get_mut("poll_status")
    }
}

/// One poll request's claim to its worker's registration.
pub(super) struct Liveness<'a> {
    storage: &'a Storage,
    body: Value,
    arrived: DateTime<Utc>,
    started: Instant,
    wait: u64,
    repeats: u8,
}

impl<'a> Liveness<'a> {
    /// `wait` is the poll's default wait.
    pub(super) fn of(storage: &'a Storage, body: &Value, wait: u64) -> Self {
        let wait = body.get("timeout_seconds").and_then(super::laravel_validation::integer)
            .and_then(|seconds| u64::try_from(seconds).ok()).unwrap_or(wait);
        Self { storage, body: body.clone(), arrived: now(), started: Instant::now(), wait, repeats: REPEATS }
    }

    /// After a stale answer: what the poll's token makes of the registration.
    pub(super) async fn renew(&mut self) -> Result<Renewal> {
        if self.repeats == 0 {
            return Ok(Renewal::Replaced);
        }
        self.repeats -= 1;
        match self.storage {
            Storage::Sqlite(store) => store.renew_polling_registration(&self.body, self.arrived).await,
            Storage::Postgres(store) => store.renew_polling_registration(&self.body, self.arrived).await,
            Storage::MySql(store) => store.renew_polling_registration(&self.body, self.arrived).await,
        }
    }

    /// The whole seconds left of the poll's wait.
    pub(super) fn left(&self) -> u64 {
        Duration::from_secs(self.wait).saturating_sub(self.started.elapsed()).as_secs()
    }
}

/// Runs a poll, and again if it was answered stale although its worker's
/// registration is current.
pub(super) async fn poll<Answer, F, Run>(storage: &Storage, body: Value, wait: u64, mut run: F) -> Result<Answer>
where
    Answer: PollAnswer,
    F: FnMut(Value) -> Run,
    Run: Future<Output = Result<Answer>>,
{
    let mut liveness = Liveness::of(storage, &body, wait);
    let mut request = body;
    loop {
        let mut answer = run(request.clone()).await?;
        let Some(status) = answer.status().filter(|status| **status == STALE) else { return Ok(answer); };
        match liveness.renew().await? {
            Renewal::Replaced => return Ok(answer),
            Renewal::Gone => return Err(refuse(StatusCode::CONFLICT, NOT_REGISTERED)),
            Renewal::Aged => {
                *status = json!("empty");
                return Ok(answer);
            }
            Renewal::Fresh => request["timeout_seconds"] = json!(liveness.left()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Runtime;

    // A poll counts from its arrival. One that was held for longer than the
    // stale window ends without renewing the registration into the present.
    #[tokio::test]
    async fn a_poll_renews_from_its_arrival_not_from_now() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.sqlite");
        let runtime = Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        let registered = runtime.register_unversioned(json!({"worker_id":"held","task_queue":"held","runtime":"php",
            "supported_workflow_types":["echo"],"supported_activity_types":[]})).await.unwrap();
        let body = json!({"worker_id":"held","task_queue":"held","registration_token":registered["registration_token"]});
        let Storage::Sqlite(store) = runtime.storage_for_tests() else { panic!("a SQLite runtime") };
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display())).await.unwrap();
        let ago = |seconds| now() - chrono::Duration::seconds(seconds);
        for (arrived, expected) in [(ago(45), Renewal::Aged), (ago(10), Renewal::Fresh)] {
            sqlx::query("UPDATE workflow_worker_registrations SET last_heartbeat_at='2000-01-01 00:00:00'").execute(&pool).await.unwrap();
            assert_eq!(store.renew_polling_registration(&body, arrived).await.unwrap(), expected);
            // A later heartbeat is never moved back.
            assert_eq!(store.renew_polling_registration(&body, now()).await.unwrap(), Renewal::Fresh);
            assert_eq!(store.renew_polling_registration(&body, ago(3600)).await.unwrap(), Renewal::Fresh);
        }
        pool.close().await;
        runtime.close().await;
    }
}
