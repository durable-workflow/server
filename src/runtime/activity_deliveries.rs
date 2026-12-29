//! A negotiated activity delivery reserves the queue slot without starting
//! an application attempt. Only admission commits ActivityStarted.

use super::activity_deadlines;
use super::backend::Backend;
use super::transaction::Transaction;
use super::{Result, refuse, store, text};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub(super) const CAPABILITY: &str = "activity_delivery_release_v1";
pub(super) const DELIVERY_KEY: &str = "_native_activity_delivery";
/// How long an unadmitted activity reservation lasts before returning to the
/// queue without consuming an attempt (Server #2238). Confirmation (`admit`)
/// grants the activity's ordinary lease.
pub(super) const RESERVATION_LEASE_SECONDS: i64 = 30;

pub(super) fn reservation_expiry(at: DateTime<Utc>) -> DateTime<Utc> {
    at + chrono::Duration::seconds(RESERVATION_LEASE_SECONDS)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) attempt_id: String,
    registration_digest: [u8; 32],
    pub(super) admitted: bool,
    /// Whether the poll that created this reservation proved the active
    /// registration's token. A verified reservation belongs to that active
    /// process and is never cancelled by an old token's refusal; an unverified
    /// poll (no token or a replaced token) may have gone to a replaced process,
    /// so an unadmitted mismatch returns the activity to the queue at once
    /// (Server #2201).
    #[serde(default)]
    poll_verified: bool,
}

pub(super) struct Start<'a> {
    pub(super) attempt_id: &'a str,
    pub(super) attempt: i64,
    pub(super) worker_id: &'a str,
    pub(super) leased_at: DateTime<Utc>,
    pub(super) expires: DateTime<Utc>,
    pub(super) started_at: DateTime<Utc>,
}

fn registration_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl Delivery {
    pub(super) fn for_registration<DB: Backend>(
        worker: &DB::Row,
        polled_token: Option<&str>,
    ) -> Result<Option<Self>> {
        let supported = DB::optional_document_row(worker, "capabilities")?
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|flags| flags.iter().any(|flag| flag == CAPABILITY));
        if !supported {
            return Ok(None);
        }
        Ok(
            DB::optional_string(worker, "incarnation_token")?.map(|token| Self {
                attempt_id: store::id(),
                registration_digest: registration_digest(&token),
                admitted: false,
                poll_verified: polled_token
                    .is_some_and(|supplied| super::constant_time::eq_str(&token, supplied)),
            }),
        )
    }

    pub(super) fn read(payload: &Value) -> Result<Option<Self>> {
        payload
            .get(DELIVERY_KEY)
            .map(|value| {
                serde_json::from_value(value.clone()).map_err(|_| {
                    refuse(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid_activity_delivery",
                    )
                })
            })
            .transpose()
    }

    pub(super) fn matches_registration(&self, token: &str) -> bool {
        bool::from(self.registration_digest.ct_eq(&registration_digest(token)))
    }
}

const RECEIPT_PREFIX: &str = "dw-native-activity-release:";
const RECEIPT_RETENTION_SECONDS: i64 = 600;

/// Whether a worker may start its reserved activity.
enum Admission<R> {
    Open { activity: R, run: std::sync::Arc<R>, closed: bool },
    /// Not any more, and the reservation goes back to the queue.
    Refused(&'static str),
}

/// Whether an activity delivery request passed its registration fence.
enum Fenced<R> {
    Ready(R, Value, Delivery),
    /// Server #2201: the reservation is still unadmitted, and the process that
    /// received it can neither admit nor release it under another registration.
    ReturnToQueue { task: R, payload: Value, delivery: Delivery, reason: &'static str },
}

struct Request<'a> {
    attempt_id: &'a str,
    owner: &'a str,
    registration_token: &'a str,
}

impl<'a> Request<'a> {
    fn parse(body: &'a Value) -> Result<Self> {
        let attempt_id = text(body, "activity_attempt_id")?;
        let registration_token = text(body, "registration_token")?;
        if ulid::Ulid::from_string(attempt_id).is_err()
            || registration_token.len() != 32
            || !registration_token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_activity_delivery_fence",
            ));
        }
        Ok(Self {
            attempt_id,
            owner: text(body, "lease_owner")?,
            registration_token,
        })
    }
}

fn stale_delivery() -> super::RuntimeError {
    refuse(StatusCode::CONFLICT, "stale_activity_delivery")
}

fn receipt_key(id: &str) -> String {
    format!("{RECEIPT_PREFIX}{id}")
}

/// A still-leased task may have kept the same attempt number through multiple
/// reservations. Cached responses must also match its unique delivery ID.
pub(super) fn poll_receipt_matches<DB: Backend>(
    row: &DB::Row,
    response: &Value,
    allow_provisional: bool,
) -> Result<bool> {
    let payload = DB::optional_document_row(row, "delivery_task_payload")?.unwrap_or(Value::Null);
    let delivery = Delivery::read(&payload)?;
    if response["admission_required"] == true || delivery.is_some() {
        return Ok(allow_provisional
            && response["admission_required"] == true
            && delivery
                .as_ref()
                .is_some_and(|delivery| response["activity_attempt_id"] == delivery.attempt_id));
    }
    Ok(DB::number(row, "attempt")? == DB::number(row, "attempt_count")?)
}

pub(super) fn capability() -> Value {
    json!({"version": 1, "supported": true, "receipt_retention_seconds": RECEIPT_RETENTION_SECONDS})
}

store_methods! {
    async fn fenced_activity_delivery(
        &self, tx: &mut Transaction<'_, DB>, task_id: &str, body: &Value, request: &Request<'_>,
    ) -> Result<Fenced<DB::Row>> {
        let task = self.task_row(tx, task_id).await?;
        if DB::string(&task, "task_type")? != "activity" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        let payload = DB::document_row(&task, "payload")?;
        let delivery = Delivery::read(&payload)?.ok_or_else(stale_delivery)?;
        if delivery.attempt_id != request.attempt_id {
            return Err(stale_delivery());
        }
        let matches_registration = delivery.matches_registration(request.registration_token);
        if let Err(error) = Self::fence(&task, body) {
            return Err(if matches_registration { error } else { stale_delivery() });
        }
        if !matches_registration {
            return if delivery.admitted || delivery.poll_verified {
                Err(stale_delivery())
            } else {
                Ok(Fenced::ReturnToQueue {
                    task,
                    payload,
                    delivery,
                    reason: "stale_activity_delivery",
                })
            };
        }
        let registration = Self::query("SELECT token FROM dw_worker_registration_incarnations WHERE namespace=$1 AND worker_id=$2 AND token=$3 AND status='active'")
            .bind(self.namespace.as_ref()).bind(request.owner).bind(request.registration_token)
            .fetch_optional(&mut **tx).await?;
        if registration.is_none() {
            let reason = Self::registration_refusal(&mut **tx, self.namespace.as_ref(), request.owner, super::worker_refusals::STALE).await?;
            return if delivery.admitted {
                Err(refuse(StatusCode::CONFLICT, reason))
            } else {
                Ok(Fenced::ReturnToQueue {
                    task,
                    payload,
                    delivery,
                    reason,
                })
            };
        }
        Ok(Fenced::Ready(task, payload, delivery))
    }

    async fn return_refused_delivery<T>(
        &self, mut tx: Transaction<'_, DB>, task: &DB::Row, payload: Value, delivery: &Delivery,
        at: DateTime<Utc>, reason: &'static str,
    ) -> Result<T> {
        Self::return_activity_delivery(&mut tx, task, payload, delivery, "released", at).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Err(refuse(StatusCode::CONFLICT, reason))
    }

    async fn delivery_activity(
        tx: &mut Transaction<'_, DB>, task: &DB::Row, payload: &Value, at: DateTime<Utc>, delivery: &Delivery,
    ) -> Result<Admission<DB::Row>> {
        let activity_id = text(payload, "activity_execution_id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let activity = Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
            .bind(activity_id).bind(&run_id).fetch_optional(&mut **tx).await?.ok_or_else(stale_delivery)?;
        let (run, closed) = Self::activity_run(tx, &run_id, &activity).await?;
        let expected = if delivery.admitted { "running" } else { "pending" };
        if DB::string(&activity, "status")? != expected {
            return Err(stale_delivery());
        }
        if activity_deadlines::expired_kind::<DB>(&activity, at)?.is_some() {
            return Ok(Admission::Refused("activity_deadline_expired"));
        }
        if !delivery.admitted && Self::cancellation_may_end(tx, &run, &activity).await? {
            return Ok(Admission::Refused("activity_delivery_cancelled"));
        }
        Ok(Admission::Open { activity, run, closed })
    }

    pub(crate) async fn admit_activity_delivery(&self, task_id: &str, body: Value) -> Result<Value> {
        let request = Request::parse(&body)?;
        let mut tx = self.begin().await?;
        let at = store::now();
        let (task, mut payload, mut delivery) = match self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await? {
            Fenced::Ready(task, payload, delivery) => (task, payload, delivery),
            Fenced::ReturnToQueue { task, payload, delivery, reason } => {
                return self.return_refused_delivery(tx, &task, payload, &delivery, at, reason).await;
            }
        };
        let (activity, run, closed) = match Self::delivery_activity(&mut tx, &task, &payload, at, &delivery).await? {
            Admission::Open { activity, run, closed } => (activity, run, closed),
            // The worker won't start it, so it keeps nothing.
            Admission::Refused(reason) => {
                if !delivery.admitted {
                    return self.return_refused_delivery(tx, &task, payload, &delivery, at, reason).await;
                }
                return Err(refuse(StatusCode::CONFLICT, reason));
            }
        };
        let (attempt, expires, deadlines) = if delivery.admitted {
            if DB::optional_string(&activity, "current_attempt_id")?.as_deref() != Some(request.attempt_id) {
                return Err(stale_delivery());
            }
            (DB::number(&task, "attempt_count")?, DB::instant(&task, "lease_expires_at")?,
                activity_deadlines::deadlines_view::<DB>(&activity, None)?)
        } else {
            let attempt = DB::number(&task, "attempt_count")?.checked_add(1)
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "task_attempt_exhausted"))?;
            let leased_at = DB::instant(&task, "leased_at")?;
            let expires = self.activity_lease(&run, closed, leased_at)?;
            let start = Start {
                attempt_id: request.attempt_id, attempt, worker_id: request.owner,
                leased_at, expires, started_at: at,
            };
            let deadlines = Self::start_activity_attempt(&mut tx, &task, &activity, start).await?;
            delivery.admitted = true;
            payload[DELIVERY_KEY] = serde_json::to_value(delivery)?;
            Self::query("UPDATE workflow_tasks SET attempt_count=$1,lease_expires_at=$2,payload=$3 WHERE id=$4")
                .bind(attempt).bind(DB::bind_time(expires)).bind(DB::document(&payload)).bind(task_id)
                .execute(&mut *tx).await?;
            tx.summary_changed(&DB::string(&task, "workflow_run_id")?);
            (attempt, expires, activity_deadlines::deadlines_view::<DB>(&activity, Some(deadlines))?)
        };
        tx.commit().await?;
        // The grant's `deadlines` is always an object, which released SDKs
        // require. Native gives each activity it schedules an attempt
        // timeout; one imported without timeouts has none (Server #2037).
        let deadlines = if deadlines.is_null() { json!({}) } else { deadlines };
        Ok(json!({"task_id":task_id,"activity_attempt_id":request.attempt_id,"lease_owner":request.owner,
            "attempt_number":attempt,"outcome":"admitted","lease_expires_at":super::cooperative::timestamp(expires),
            "deadlines":deadlines}))
    }

    pub(crate) async fn release_activity_delivery(&self, task_id: &str, body: Value) -> Result<Value> {
        let request = Request::parse(&body)?;
        let mut tx = self.begin().await?;
        let key = receipt_key(request.attempt_id);
        let response = json!({"task_id":task_id,"activity_attempt_id":request.attempt_id,
            "lease_owner":request.owner,"outcome":"released"});
        let receipt = json!({"namespace":self.namespace.as_ref(),
            "registration_digest":registration_digest(request.registration_token),"response":response});
        if let Some(previous) = Self::query(DB::QUERY_CACHE_GET).bind(&key).fetch_optional(&mut *tx).await?
            && DB::number(&previous, "expiration")? > store::now().timestamp()
        {
            let stored: Value = serde_json::from_str(&DB::string(&previous, "value")?)?;
            if stored != receipt {
                return Err(stale_delivery());
            }
            tx.commit().await?;
            return Ok(response);
        }
        let (task, payload, delivery) = match self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await? {
            Fenced::Ready(task, payload, delivery) => (task, payload, delivery),
            Fenced::ReturnToQueue { task, payload, delivery, reason } => {
                return self.return_refused_delivery(tx, &task, payload, &delivery, store::now(), reason).await;
            }
        };
        if delivery.admitted {
            return Err(refuse(StatusCode::CONFLICT, "activity_delivery_admitted"));
        }
        // Whatever became of the activity, a worker can give it back.
        Self::return_activity_delivery(&mut tx, &task, payload, &delivery, "released", store::now()).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(response)
    }

    /// Server #1598: return a strict worker's undeliverable delivery to its
    /// queue exactly as `release` does, discard the poll's receipt so a retry
    /// with the same request ID polls afresh, and mark the task when the
    /// decline is deterministic. The worker was sent nothing.
    pub(crate) async fn decline_strict_activity_delivery(
        &self, task: &Value, token: &str, poll_request_id: Option<&str>, mark: Option<(&'static str, Value)>,
    ) -> Result<()> {
        let task_id = text(task, "task_id")?;
        let body = json!({"activity_attempt_id": task["activity_attempt_id"], "lease_owner": task["lease_owner"],
            "registration_token": token});
        let request = Request::parse(&body)?;
        let mut tx = self.begin().await?;
        let (row, mut payload, delivery) = match self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await? {
            Fenced::Ready(row, payload, delivery) => (row, payload, delivery),
            Fenced::ReturnToQueue { task, payload, delivery, reason } => {
                return self.return_refused_delivery(tx, &task, payload, &delivery, store::now(), reason).await;
            }
        };
        if delivery.admitted {
            return Err(refuse(StatusCode::CONFLICT, "activity_delivery_admitted"));
        }
        if let Some((key, mark)) = mark {
            payload[key] = mark;
        }
        Self::return_activity_delivery(&mut tx, &row, payload, &delivery, "released", store::now()).await?;
        if let Some(request_id) = poll_request_id {
            Self::query("DELETE FROM dw_poll_receipts WHERE worker_id=$1 AND kind='activity' AND request_id=$2 AND namespace=$3")
                .bind(request.owner).bind(request_id).bind(self.namespace.as_ref()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(())
    }

    pub(super) async fn return_activity_delivery(
        tx: &mut Transaction<'_, DB>, task: &DB::Row, mut payload: Value,
        delivery: &Delivery, outcome: &str, at: DateTime<Utc>,
    ) -> Result<()> {
        let task_id = DB::string(task, "id")?;
        let response = json!({"task_id":task_id, "activity_attempt_id":delivery.attempt_id,
            "lease_owner":DB::string(task, "lease_owner")?, "outcome":outcome});
        let receipt = json!({"namespace":DB::string(task, "namespace")?,
            "registration_digest":delivery.registration_digest, "response":response});
        let map = payload.as_object_mut().ok_or_else(stale_delivery)?;
        map.remove(DELIVERY_KEY);
        map.remove(super::cooperative::CLAIM_KEY);
        Self::query("UPDATE workflow_tasks SET status='ready',lease_owner=NULL,leased_at=NULL,lease_expires_at=NULL,payload=$1 WHERE id=$2")
            .bind(DB::document(&payload)).bind(&task_id).execute(&mut **tx).await?;
        let expired = Self::query(DB::ACTIVITY_RELEASE_EXPIRED)
            .bind(at.timestamp()).bind(64_i64).fetch_all(&mut **tx).await?;
        for row in expired {
            Self::query(DB::QUERY_CACHE_DELETE_EXPIRED)
                .bind(DB::string(&row, "key")?).bind(at.timestamp()).execute(&mut **tx).await?;
        }
        Self::query(DB::QUERY_CACHE_PUT).bind(receipt_key(&delivery.attempt_id)).bind(receipt.to_string())
            .bind(at.timestamp() + RECEIPT_RETENTION_SECONDS).execute(&mut **tx).await?;
        tx.summary_changed(&DB::string(task, "workflow_run_id")?);
        Ok(())
    }
}
