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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) attempt_id: String,
    registration_digest: [u8; 32],
    pub(super) admitted: bool,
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
    pub(super) fn for_registration<DB: Backend>(worker: &DB::Row) -> Result<Option<Self>> {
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
/// How long an activity that the cancellation may end leaves its queue to
/// others before a poll looks at it again.
const HOLD_SECONDS: i64 = 2;

/// What the history says after the run's cancellation request about the scopes
/// it reached, and which workflow tasks scheduled an activity.
const SINCE_REQUEST: &str = "SELECT e.event_type,e.payload,t.payload AS task_payload FROM workflow_history_events e LEFT JOIN workflow_tasks t ON t.id=e.workflow_task_id \
    WHERE e.workflow_run_id=$1 AND e.event_type IN ('ActivityScheduled','CancellationScopeRequested','CancellationScopeDelivered') \
    AND e.sequence>(SELECT MIN(sequence) FROM workflow_history_events WHERE workflow_run_id=$2 AND event_type='CooperativeCancellationRequested') ORDER BY e.sequence";

/// Whether a worker may start its reserved activity.
enum Admission<R> {
    /// With the run if this is part of its cleanup.
    Open(R, Option<std::sync::Arc<R>>),
    /// Not any more, and the reservation goes back to the queue.
    Refused(&'static str),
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
    ) -> Result<(DB::Row, Value, Delivery)> {
        let task = self.task_row(tx, task_id).await?;
        if DB::string(&task, "task_type")? != "activity" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        let payload = DB::document_row(&task, "payload")?;
        let delivery = Delivery::read(&payload)?.ok_or_else(stale_delivery)?;
        if delivery.attempt_id != request.attempt_id || !delivery.matches_registration(request.registration_token) {
            return Err(stale_delivery());
        }
        Self::fence(&task, body)?;
        let registration = Self::query("SELECT token FROM dw_worker_registration_incarnations WHERE namespace=$1 AND worker_id=$2 AND token=$3 AND status='active'")
            .bind(self.namespace.as_ref()).bind(request.owner).bind(request.registration_token)
            .fetch_optional(&mut **tx).await?;
        if registration.is_none() {
            let reason = Self::registration_refusal(&mut **tx, self.namespace.as_ref(), request.owner, super::worker_refusals::STALE).await?;
            return Err(refuse(StatusCode::CONFLICT, reason));
        }
        Ok((task, payload, delivery))
    }

    /// Whether the run's cancellation may still end this activity: the request
    /// reaches it, and the workflow doesn't have it yet. A request always comes
    /// with an open workflow task. Once that task is done, the workflow has
    /// answered, and what it left open may start.
    pub(super) async fn cancellation_may_end(tx: &mut Transaction<'_, DB>, run: &DB::Row, activity: &DB::Row) -> Result<bool> {
        if !matches!(DB::string(run, "status")?.as_str(), "pending" | "running" | "waiting")
            || Self::cancellation_request(run)?.is_none()
            || DB::optional_instant(run, "cancellation_delivered_at")?.is_some()
        {
            return Ok(false);
        }
        let options = DB::optional_document_row(activity, "activity_options")?.unwrap_or(Value::Null);
        let run_id = DB::string(run, "id")?;
        if options["cancellation_policy"] == "abandon" || !Self::turn_open(tx, &run_id).await? {
            return Ok(false);
        }
        // The request passes no shield, and a scope can have it before the run.
        let scope = options["cancellation_scope_id"].as_str().filter(|scope| *scope != super::cancellation_scopes::ROOT);
        let mut reached = scope.is_none();
        let id = DB::string(activity, "id")?;
        for event in Self::query(SINCE_REQUEST).bind(&run_id).bind(&run_id).fetch_all(&mut **tx).await? {
            let payload = DB::document_row(&event, "payload")?;
            match DB::string(&event, "event_type")?.as_str() {
                // Its worker knew of the request: it's a step of the cleanup.
                "ActivityScheduled" if payload["activity_execution_id"] == id.as_str() => {
                    let task = DB::optional_document_row(&event, "task_payload")?.unwrap_or(Value::Null);
                    if super::cooperative::carried(&task) {
                        return Ok(false);
                    }
                }
                "CancellationScopeRequested" if payload["scope_id"].as_str() == scope => reached = true,
                "CancellationScopeDelivered" if payload["scope_id"].as_str() == scope => return Ok(false),
                _ => {}
            }
        }
        Ok(reached)
    }

    /// Takes a waiting activity from the front of its queue for a moment, so
    /// that many of them don't hide the tasks behind them.
    pub(super) async fn hold_activity_back(tx: &mut Transaction<'_, DB>, task_id: &str, run_id: &str) -> Result<()> {
        Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE id=$2 AND status='ready'")
            .bind(DB::bind_time(store::now() + chrono::Duration::seconds(HOLD_SECONDS))).bind(task_id).execute(&mut **tx).await?;
        tx.summary_changed(run_id);
        Ok(())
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
        let cleanup = !closed && Self::cancellation_request(&run)?.is_some();
        Ok(Admission::Open(activity, cleanup.then_some(run)))
    }

    pub(crate) async fn admit_activity_delivery(&self, task_id: &str, body: Value) -> Result<Value> {
        let request = Request::parse(&body)?;
        let mut tx = self.begin().await?;
        let (task, mut payload, mut delivery) = self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await?;
        let at = store::now();
        let (activity, cleanup) = match Self::delivery_activity(&mut tx, &task, &payload, at, &delivery).await? {
            Admission::Open(activity, cleanup) => (activity, cleanup),
            // The worker won't start it, so it keeps nothing.
            Admission::Refused(reason) => {
                if !delivery.admitted {
                    Self::return_activity_delivery(&mut tx, &task, payload, &delivery, "released", at).await?;
                    tx.commit().await?;
                    self.wake.notify_waiters();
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
            let expires = match cleanup {
                Some(run) => Self::lease_expiry(&run, self.activity_task_lease_seconds)?,
                None => at + chrono::Duration::seconds(self.activity_task_lease_seconds),
            };
            let start = Start {
                attempt_id: request.attempt_id, attempt, worker_id: request.owner,
                leased_at: DB::instant(&task, "leased_at")?, expires, started_at: at,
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
        let (task, payload, delivery) = self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await?;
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
        let (row, mut payload, delivery) = self.fenced_activity_delivery(&mut tx, task_id, &body, &request).await?;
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
