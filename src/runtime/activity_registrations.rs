//! Which registration an activity attempt belongs to (Server #2033).
//!
//! A worker that registers its ID again may be a new process, or the same one
//! coming back after an outage with its activities still running. The Server
//! can't tell whether the earlier process is dead, and that is what the lease
//! is for: a started attempt keeps its lease across a registration, and when
//! the lease ends without a result the activity's retry policy decides.
//!
//! Until then the attempt is reported with either of two tokens. The one that
//! started it, because a replaced process still holds that one and the PHP
//! SDK's lease keeper is started with it. Or the worker's current one, because
//! an SDK that registered again sends its new token with everything. The
//! request must also name the task, its owner and the attempt.
//!
//! The starting token opens nothing else. Workflow tasks and deliveries that
//! were never admitted go back to the queue at the registration, and a result
//! reported with a replaced token never carries a poll.
use super::backend::Backend;
use super::cooperative::CLAIM_KEY;
use super::transaction::Transaction;
use super::worker_sessions::incarnation_digest;
use super::{Result, carried_polls, store::now, text};
use serde_json::Value;

/// The claim's field for the digest of the registration token that started
/// the attempt. The token itself is never stored with the task. Claims made
/// before the field existed have none, and accept only the current token.
pub(super) const STARTED_BY: &str = "registration_digest";

/// Whose token reported an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reporter {
    /// The worker's current registration, or a worker that needs no token.
    Current,
    /// The earlier registration that started the attempt.
    Replaced,
}

fn started_by(payload: &Value) -> Option<&str> {
    payload[CLAIM_KEY][STARTED_BY].as_str()
}

fn matches(digest: &str, token: &str) -> bool {
    super::constant_time::eq_str(digest, &incarnation_digest(token))
}

/// Whether the task's claim names a registration other than `token`'s. A
/// claim without one can't show that it is another's.
pub(super) fn started_by_another(payload: &Value, token: &str) -> bool {
    started_by(payload).is_some_and(|digest| !matches(digest, token))
}

store_methods! {
    /// [`Store::fence`] for an activity's own lease, then whose it is.
    pub(super) async fn fence_activity(tx: &mut Transaction<'_, DB>, task: &DB::Row, body: &Value) -> Result<Reporter> {
        Self::fence(task, body)?;
        Self::verify_activity_credential(tx, &DB::string(task, "namespace")?, &DB::string(task, "id")?, text(body, "lease_owner")?, body).await
    }

    /// Refuses unless `body.registration_token` is the lease owner's current
    /// token, or the one that claimed `task_id` for that owner. Runs inside
    /// the caller's transaction, beside its owner and attempt checks.
    pub(super) async fn verify_activity_credential(
        tx: &mut Transaction<'_, DB>, namespace: &str, task_id: &str, owner: &str, body: &Value,
    ) -> Result<Reporter> {
        let refused = match Self::verify_lease_credential(tx, namespace, owner, body).await {
            Ok(()) => return Ok(Reporter::Current),
            Err(error @ super::RuntimeError::Refused { .. }) => error,
            Err(error) => return Err(error),
        };
        let Some(token) = body["registration_token"].as_str().filter(|token| !token.is_empty()) else {
            return Err(refused);
        };
        let task = Self::query("SELECT payload FROM workflow_tasks WHERE id=$1 AND namespace=$2 AND task_type='activity'")
            .bind(task_id).bind(namespace).fetch_optional(&mut **tx).await?;
        let payload = task.map(|task| DB::optional_document_row(&task, "payload")).transpose()?.flatten().unwrap_or(Value::Null);
        if payload[CLAIM_KEY]["lease_owner"].as_str() == Some(owner)
            && started_by(&payload).is_some_and(|digest| matches(digest, token))
        {
            return Ok(Reporter::Replaced);
        }
        Err(refused)
    }

    /// A worker ID registers again: what its earlier process was handed but
    /// never started returns to the queue, with no attempt used. Started
    /// attempts keep their leases.
    pub(super) async fn return_unadmitted_activity_deliveries(
        tx: &mut Transaction<'_, DB>, namespace: &str, worker_id: &str,
    ) -> Result<()> {
        let tasks = Self::query("SELECT * FROM workflow_tasks WHERE namespace=$1 AND task_type='activity' AND status='leased' AND lease_owner=$2 ORDER BY id")
            .bind(namespace).bind(worker_id).fetch_all(&mut **tx).await?;
        for task in tasks {
            let payload = DB::optional_document_row(&task, "payload")?.unwrap_or(Value::Null);
            if let Some(delivery) = super::activity_deliveries::Delivery::read(&payload)?
                && !delivery.admitted
            {
                Self::return_activity_delivery(tx, &task, payload, &delivery, "deregistered", now()).await?;
            }
        }
        Ok(())
    }

    /// Whether a leased activity task was started by an earlier registration
    /// of its owner.
    pub(super) async fn replaced_attempt(&self, tx: &mut Transaction<'_, DB>, task: &DB::Row) -> Result<bool> {
        let Some(owner) = DB::optional_string(task, "lease_owner")? else { return Ok(false); };
        Ok(self.current_attempts(tx, &owner, std::slice::from_ref(task)).await? == 0)
    }

    /// How many of `owner`'s leased activity tasks its current registration
    /// may be running: all but those an earlier one started.
    pub(super) async fn current_attempts(&self, tx: &mut Transaction<'_, DB>, owner: &str, tasks: &[DB::Row]) -> Result<i64> {
        if tasks.is_empty() {
            return Ok(0);
        }
        let current = Self::current_incarnation_token(tx, self.namespace.as_ref(), owner).await?;
        let mut count = 0;
        for task in tasks {
            let payload = DB::optional_document_row(task, "payload")?.unwrap_or(Value::Null);
            if !current.as_deref().is_some_and(|token| started_by_another(&payload, token)) {
                count += 1;
            }
        }
        Ok(count)
    }

    /// A worker's activity slots its current registration occupies.
    pub(super) async fn occupied_activity_slots(&self, tx: &mut Transaction<'_, DB>, owner: &str) -> Result<i64> {
        let leased = Self::query(carried_polls::leased_activity_payloads_sql(DB::PHP_CONNECTION))
            .bind(self.namespace.as_ref()).bind(owner).bind(DB::bind_time(now())).fetch_all(&mut **tx).await?;
        self.current_attempts(tx, owner, &leased).await
    }
}
