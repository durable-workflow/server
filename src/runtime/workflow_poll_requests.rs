//! Workflow-task poll request idempotency, as published PHP keeps it
//! (`WorkflowTaskPollRequestStore` with `PollRequestLeaseBinding`). A request
//! ID binds to its normalized task-kind set: the same ID with another set is
//! refused with `poll_request_task_kinds_conflict`. It replays the task it was
//! handed while that is still deliverable: a workflow lease for as long as its
//! task stays leased to the worker at the same attempt, with the task's current
//! lease, and a validation lease while it stays leased at the same attempt.
//! After that the ID ends empty: a poll whose connection broke unnoticed waits
//! on, and would otherwise take the next task into that connection.
//!
//! A poll that gets no task writes nothing, and its ID polls again. A claim
//! writes the ID's kind set and answer in its own transaction. Every transaction
//! that can claim holds the Server's one transition lock, so of two polls with
//! the same ID the later one sees the other's task and replays it.
use super::transaction::Transaction;
use super::{Result, RuntimeError, store::now};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// Distinct from the query poll prefix, so each sweep sees only its own rows.
const PREFIX: &str = "dw-native-workflow-poll-v3:";
/// How long an answer is kept. Its task decides for how long it replays.
const KEPT_SECONDS: i64 = 3600;

/// A workflow poll's request ID, the key of its answer and the normalized
/// task-kind set it binds to.
#[derive(Clone)]
pub(super) struct WorkflowPollRequest {
    pub(super) id: String,
    pub(super) key: String,
    pub(super) kinds: Vec<&'static str>,
}

/// The request ID with surrounding space removed. A blank ID asks for no
/// idempotency.
pub(super) fn request_id(body: &serde_json::Value) -> Option<String> {
    body["poll_request_id"].as_str().map(super::validation::trimmed).filter(|id| !id.is_empty()).map(str::to_owned)
}

/// `normalizeTaskKinds`: the distinct kinds in string order, so either order
/// of a multiplexed request is one set.
pub(super) fn normalized(kinds: &[&'static str]) -> Vec<&'static str> {
    let mut kinds = kinds.to_vec();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// The kind a cached answer delivered; native workflow answers name none.
fn task_kind(response: &Value) -> &str {
    response["task"]["task_kind"].as_str().unwrap_or("workflow")
}

/// The 409 for an ID already bound to another task-kind set.
fn kinds_conflict(request: &WorkflowPollRequest, bound: Value) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::CONFLICT,
        response: json!({"task":null,"poll_status":"conflict","reason":"poll_request_task_kinds_conflict",
            "error":"Poll request ID is already bound to a different task-kind set.","poll_request_id":request.id,
            "requested_task_kinds":request.kinds,"bound_task_kinds":bound}),
    }
}

fn epoch() -> i64 {
    now().timestamp()
}

fn validate_cached_answer(answer: &Value) -> Result<()> {
    let fields = match answer["task"]["task_kind"].as_str() {
        None | Some("workflow") => Some(("task_id", "workflow_task_attempt")),
        Some("update_validation") => Some(("update_validation_task_id", "update_validation_attempt")),
        _ => None,
    };
    let valid = answer["poll_status"] == "leased" && fields.is_some_and(|(id, attempt)|
        answer["task"][id].as_str().is_some_and(|id| !id.trim().is_empty())
            && answer["task"][attempt].as_i64().is_some_and(|attempt| attempt > 0));
    if valid { Ok(()) } else { Err(super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_poll_receipt")) }
}

store_methods! {
    /// [`workflow_poll_answer`](Self::workflow_poll_answer) in one snapshot.
    pub(super) async fn replay_workflow_poll_read_only(
        &self, request: &WorkflowPollRequest, worker_id: &str, queue: &str,
        fence: &super::worker_poll_fence::WorkerPollFence,
    ) -> Result<Option<Value>> {
        let mut connection = self.pool.acquire().await?;
        self.replay_workflow_poll_read_only_on(&mut connection, request, worker_id, queue, fence).await
    }

    /// [`replay_workflow_poll_read_only`](Self::replay_workflow_poll_read_only)
    /// on a connection the caller holds (a held poll's admission; Server #1355).
    pub(super) async fn replay_workflow_poll_read_only_on(
        &self, connection: &mut DB::Connection, request: &WorkflowPollRequest, worker_id: &str, queue: &str,
        fence: &super::worker_poll_fence::WorkerPollFence,
    ) -> Result<Option<Value>> {
        let mut read = self.begin_read_on(connection).await?;
        if !self.worker_poll_fence_holds_in(&mut read, fence, worker_id).await? { return Ok(None); }
        let answer = self.workflow_poll_answer(&mut read, request, worker_id, queue).await?;
        read.commit().await?;
        Ok(answer)
    }

    /// What an ID that had a task answers: that task while it can still be
    /// delivered, and nothing after that. An ID that had none gives `None` and
    /// may claim. An ID that had a task for another kind set is refused.
    pub(super) async fn workflow_poll_answer(
        &self, tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, worker_id: &str, queue: &str,
    ) -> Result<Option<Value>> {
        let Some(answer) = Self::remembered_workflow_poll(tx, request).await? else { return Ok(None); };
        self.deliverable_workflow_poll(tx, answer, worker_id, queue).await.map(Some)
    }

    async fn remembered_workflow_poll(tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest) -> Result<Option<Value>> {
        let Some(row) = Self::query(DB::QUERY_CACHE_GET).bind(&request.key).fetch_optional(&mut **tx).await? else { return Ok(None); };
        if DB::number(&row, "expiration")? <= epoch() { return Ok(None); }
        let mut remembered: Value = serde_json::from_str(&DB::string(&row, "value")?)?;
        if remembered["task_kinds"] != json!(request.kinds) {
            return Err(kinds_conflict(request, remembered["task_kinds"].take()));
        }
        let answer = remembered["answer"].take();
        validate_cached_answer(&answer)?;
        Ok(Some(answer))
    }

    /// A workflow lease shows the task's current lease, as PHP rebuilds it. A
    /// validation lease replays as it was delivered.
    async fn deliverable_workflow_poll(
        &self, tx: &mut Transaction<'_, DB>, mut answer: Value, worker_id: &str, queue: &str,
    ) -> Result<Value> {
        let deliverable = if task_kind(&answer) == "update_validation" {
            self.validation_deliverable(tx, &answer["task"], worker_id, queue).await?
        } else {
            self.workflow_lease_deliverable(tx, &mut answer["task"], worker_id, queue).await?
        };
        Ok(if deliverable { answer } else { json!({"task":null,"poll_status":"empty"}) })
    }

    /// Keys cover namespace, queue, the registration's build ID, the worker
    /// and the request ID, as PHP's cache keys do; the kind set is part of the
    /// value, not of the key.
    pub(super) async fn workflow_poll_request(
        &self,
        worker_id: &str,
        queue: &str,
        id: String,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let mut connection = self.pool.acquire().await?;
        self.workflow_poll_request_on(&mut connection, worker_id, queue, id, kinds).await
    }

    /// [`workflow_poll_request`](Self::workflow_poll_request) on a connection
    /// the caller holds (a held poll's admission; Server #1355).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn workflow_poll_request_on(
        &self,
        connection: &mut DB::Connection,
        worker_id: &str,
        queue: &str,
        id: String,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let registration = Self::query("SELECT build_id FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref())
            .bind(worker_id)
            .fetch_optional(connection)
            .await?;
        self.workflow_poll_request_for(registration.as_ref(), worker_id, queue, id, kinds)
    }

    /// [`workflow_poll_request_on`](Self::workflow_poll_request_on) from a
    /// registration row the caller already read with at least `build_id`
    /// (a poll's single admission read; Server #1683).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn workflow_poll_request_for(
        &self,
        registration: Option<&DB::Row>,
        worker_id: &str,
        queue: &str,
        id: String,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let build = registration
            .map(|row| DB::optional_string(row, "build_id"))
            .transpose()?
            .flatten()
            .filter(|build| !build.is_empty());
        // MySQL and MariaDB keys are varchar(64): keep 128 bits of the digest.
        let material = json!([self.namespace.as_ref(), queue, build, worker_id, id]);
        let digest: String = Sha256::digest(material.to_string().as_bytes())[..16].iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(WorkflowPollRequest { key: format!("{PREFIX}{digest}"), kinds: normalized(kinds), id })
    }

    /// [`workflow_poll_answer`](Self::workflow_poll_answer) in the transaction
    /// that claims if it is `None`.
    pub(super) async fn replay_workflow_poll_in(
        &self, tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, worker_id: &str, queue: &str,
    ) -> Result<Option<Value>> {
        self.sweep_workflow_poll_rows(tx).await?;
        self.workflow_poll_answer(tx, request, worker_id, queue).await
    }

    /// `cachedTaskStillDeliverable` for a workflow task: leased on this
    /// queue to this worker at the delivered attempt, with a live lease,
    /// which the replay then shows.
    async fn workflow_lease_deliverable(
        &self, tx: &mut Transaction<'_, DB>, task: &mut Value, worker_id: &str, queue: &str,
    ) -> Result<bool> {
        use super::sdk_behavior_flags as flags;

        let Some(task_id) = task["task_id"].as_str().map(str::to_owned) else {
            return Ok(false);
        };
        let flagged = flags::carries_effective_flags(&task[flags::EFFECTIVE]);
        let sql = if flagged {
            "SELECT status,queue,lease_owner,lease_expires_at,attempt_count,payload FROM workflow_tasks WHERE id=$1 AND task_type='workflow'"
        } else {
            "SELECT status,queue,lease_owner,lease_expires_at,attempt_count FROM workflow_tasks WHERE id=$1 AND task_type='workflow'"
        };
        let row = Self::query(sql)
            .bind(&task_id)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(row) = row
            && DB::string(&row, "status")? == "leased"
            && DB::optional_string(&row, "queue")?.as_deref() == Some(queue)
            && DB::optional_string(&row, "lease_owner")?.as_deref() == Some(worker_id)
            && task["workflow_task_attempt"].as_i64() == Some(DB::number(&row, "attempt_count")?)
            && let Some(expires) = DB::optional_instant(&row, "lease_expires_at")?.filter(|expires| *expires > now())
        {
            if flagged && !self.sdk_flag_claim_reader_current(&mut **tx, &DB::document_row(&row, "payload")?, worker_id).await? {
                return Ok(false);
            }
            task["lease_expires_at"] = json!(super::cooperative::timestamp(expires));
            return Ok(true);
        }
        Ok(false)
    }

    /// The broker's `cachedTaskStillDeliverable`: the validation task is in
    /// this namespace and queue, leased to this worker with a live lease, at
    /// the delivered attempt.
    async fn validation_deliverable(&self, tx: &mut Transaction<'_, DB>, task: &Value, worker_id: &str, queue: &str) -> Result<bool> {
        let Some(task_id) = task["update_validation_task_id"].as_str() else {
            return Ok(false);
        };
        let row = Self::query("SELECT status,lease_owner,lease_expires_at,attempt_count FROM workflow_update_validation_tasks WHERE id=$1 AND namespace=$2 AND task_queue=$3")
            .bind(task_id)
            .bind(self.namespace.as_ref())
            .bind(queue)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        if self.workflow_turn_mode.reads_sdk_behavior_flags()
            && let Some(state) = Self::validation_replay_state(&mut **tx, task_id).await?
            && state["snapshot"]["sdk_behavior_flags_reader_required"] == true
        {
            let registration = Self::query(super::worker_poll_fence::FENCE_REGISTRATION)
                .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&mut **tx).await?;
            let Some(registration) = registration else { return Ok(false); };
            let Some(token) = DB::optional_string(&registration, "incarnation_token")? else { return Ok(false); };
            if state["snapshot"]["incarnation"] != super::worker_sessions::incarnation_digest(&token) {
                return Ok(false);
            }
        }
        let attempt_count = DB::number(&row, "attempt_count")?;
        let attempt = task.get("update_validation_attempt").and_then(Value::as_i64);
        Ok(DB::string(&row, "status")? == "leased"
            && DB::optional_string(&row, "lease_owner")?.as_deref() == Some(worker_id)
            && DB::optional_instant(&row, "lease_expires_at")?.is_some_and(|expires| expires > now())
            && attempt.is_none_or(|attempt| attempt == attempt_count))
    }

    /// Remember the task that a poll was handed under its request ID, in the
    /// transaction that leases it.
    pub(super) async fn remember_workflow_poll(tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, answer: &Value) -> Result<()> {
        #[derive(serde::Serialize)]
        struct Remembered<'a> { task_kinds: &'a [&'static str], answer: &'a Value }
        let value = serde_json::to_string(&Remembered { task_kinds: &request.kinds, answer })?;
        Self::query(DB::QUERY_CACHE_PUT).bind(&request.key).bind(value).bind(epoch() + KEPT_SECONDS).execute(&mut **tx).await?;
        Ok(())
    }

    /// The Server took this ID's task back before the worker was sent anything,
    /// so the ID may claim again.
    pub(super) async fn forget_workflow_poll(&self, tx: &mut Transaction<'_, DB>, worker_id: &str, queue: &str, id: &str) -> Result<()> {
        let request = self.workflow_poll_request_on(&mut **tx, worker_id, queue, id.to_owned(), &[]).await?;
        Self::query(DB::QUERY_CACHE_DELETE).bind(&request.key).execute(&mut **tx).await?;
        Ok(())
    }

    /// Whether this ID already had a task.
    pub(super) async fn workflow_poll_answered(&self, connection: &mut DB::Connection, request: &WorkflowPollRequest) -> Result<bool> {
        Ok(match Self::query(DB::QUERY_CACHE_GET).bind(&request.key).fetch_optional(connection).await? {
            Some(row) => DB::number(&row, "expiration")? > epoch(),
            None => false,
        })
    }

    /// The task a duplicate got under this ID after this poll's last probe. A
    /// poll that found nothing answers with it.
    pub(super) async fn duplicate_workflow_lease(&self, request: &WorkflowPollRequest, body: &Value) -> Result<Option<Value>> {
        #[cfg(debug_assertions)]
        super::poll_pauses::stop_at(&request.id, super::poll_pauses::PollPoint::Terminal).await;
        let mut read = self.begin_repeatable_read().await?;
        let answer = self.workflow_poll_answer(&mut read, request, super::text(body, "worker_id")?, super::text(body, "task_queue")?).await?;
        read.commit().await?;
        Ok(answer.filter(|answer| answer["task"].is_object()))
    }

    /// One statement remembers an answer and one reads it back. Another kind set
    /// is refused before the answer is looked at, and an answer past its time is
    /// none.
    #[cfg(test)]
    pub(super) async fn qualify_remembered_workflow_polls(&self) {
        let request = WorkflowPollRequest { id: "remembered".into(), key: format!("{PREFIX}remembered"), kinds: vec!["workflow"] };
        let other = WorkflowPollRequest { kinds: vec!["update_validation"], ..request.clone() };
        let answer = json!({"task":{"task_id":"escaped \\\" λ","workflow_task_attempt":1},"poll_status":"leased"});
        let mut tx = self.begin().await.unwrap();
        let (written, counts) = super::sql_counts::measure(Self::remember_workflow_poll(&mut tx, &request, &answer)).await;
        written.unwrap();
        assert_eq!((counts.total(), counts.count(DB::QUERY_CACHE_PUT)), (1, 1));
        let (read, counts) = super::sql_counts::measure(Self::remembered_workflow_poll(&mut tx, &request)).await;
        assert_eq!((read.unwrap(), counts.total()), (Some(answer), 1));
        // A second answer takes the place of the first.
        Self::remember_workflow_poll(&mut tx, &request, &json!({"task":null})).await.unwrap();
        match Self::remembered_workflow_poll(&mut tx, &other).await.unwrap_err() {
            RuntimeError::Protocol { response, .. } => assert_eq!(response["reason"], "poll_request_task_kinds_conflict"),
            other => panic!("{other:?}"),
        }
        assert!(Self::remembered_workflow_poll(&mut tx, &request).await.is_err(), "a stored answer holds a task");
        Self::query(DB::QUERY_CACHE_UPDATE).bind("not JSON").bind(epoch()).bind(&request.key).execute(&mut *tx).await.unwrap();
        for request in [&request, &other] {
            assert_eq!(Self::remembered_workflow_poll(&mut tx, request).await.unwrap(), None);
        }
        tx.rollback().await.unwrap();
    }

    // Workers send a fresh request ID with most polls, so retire a bounded
    // batch of expired rows once per configured interval.
    pub(super) async fn sweep_workflow_poll_rows(&self, tx: &mut Transaction<'_, DB>) -> Result<()> {
        if !self.poll_sweeps.due(super::poll_sweeps::Kind::Workflow, self.poll_sweep_config.interval) { return Ok(()); }
        for row in Self::query(DB::WORKFLOW_POLL_EXPIRED).bind(epoch()).bind(self.poll_sweep_config.batch).fetch_all(&mut **tx).await? {
            Self::query(DB::QUERY_CACHE_DELETE).bind(DB::string(&row, "key")?).execute(&mut **tx).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_poll_identity_is_trimmed_as_the_request_is() {
        for padding in ["\u{feff}", "\u{200b}", "\u{200e}"] {
            let supplied = format!(" \t{padding}original-id{padding} \t");
            assert_ne!(supplied.trim(), "original-id", "the former Rust-only trimming splits this identity");
            assert_eq!(request_id(&json!({"poll_request_id":supplied})).as_deref(), Some("original-id"));
            assert_eq!(request_id(&json!({"poll_request_id":padding})), None);
        }
        for body in [json!({}), json!({"poll_request_id":null}), json!({"poll_request_id":true}), json!({"poll_request_id":1})] {
            assert_eq!(request_id(&body), None);
        }
    }

    #[test]
    fn either_order_of_a_multiplexed_request_is_one_set() {
        assert_eq!(normalized(&["workflow", "update_validation"]), ["update_validation", "workflow"]);
        assert_eq!(normalized(&["update_validation", "workflow"]), ["update_validation", "workflow"]);
        assert_eq!(normalized(&["workflow"]), ["workflow"]);
    }
}
