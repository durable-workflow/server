//! Workflow-task poll request idempotency, as published PHP keeps it
//! (`WorkflowTaskPollRequestStore` with `PollRequestLeaseBinding`). A request
//! ID binds to its normalized task-kind set: the same ID with another set is
//! refused with `poll_request_task_kinds_conflict`. It replays its last answer
//! while that answer is still deliverable: an empty or queue-changed poll for
//! the pending window, a workflow lease for as long as its task stays leased
//! to the worker at the same attempt, with the task's current lease, and a
//! validation lease while it stays leased at the same attempt. Once a lease is
//! no longer deliverable, the ID polls afresh. PHP never refuses a retry as
//! expired.
//!
//! PHP elects one pending leader per ID, and duplicates only read its answer.
//! Native duplicates each probe, so every write of an answer first replays a
//! deliverable lease a duplicate committed: a claim replays it instead of
//! leasing again, and a poll that found nothing returns it instead of
//! recording `empty` or `task_queue_changed` over it.
use super::transaction::Transaction;
use super::{Result, RuntimeError, store::now};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// Distinct from the query poll prefix, so each sweep sees only its own rows.
const PREFIX: &str = "dw-native-workflow-poll-v2:";
const LEGACY_PREFIX: &str = "dw-native-workflow-poll:";

#[derive(Clone)]
pub(super) struct WorkflowPollKeys {
    pub(super) binding: String,
    pub(super) result: String,
}

/// A workflow poll's request ID, its keys, its pending window and the
/// normalized task-kind set it binds to.
#[derive(Clone)]
pub(super) struct WorkflowPollRequest {
    pub(super) id: String,
    pub(super) keys: WorkflowPollKeys,
    pub(super) pending_ttl: i64,
    pub(super) kinds: Vec<&'static str>,
    legacy_keys: Vec<WorkflowPollKeys>,
    expiration_cap: Option<i64>,
}

impl WorkflowPollRequest {
    fn legacy(&self, keys: &WorkflowPollKeys) -> Self {
        Self { keys: keys.clone(), id: self.id.clone(),
            pending_ttl: self.pending_ttl, kinds: self.kinds.clone(), legacy_keys: vec![], expiration_cap: None }
    }

    #[cfg(test)]
    pub(super) fn predecessor(&self) -> Self {
        self.legacy(self.legacy_keys.last().expect("the former normalized key is always present"))
    }

    pub(super) fn replayed_in<DB: crate::runtime::backend::Backend>(&self, tx: &Transaction<'_, DB>) -> bool {
        tx.workflow_poll_replayed.as_deref() == Some(self.keys.binding.as_str())
    }
}

/// The request ID with surrounding space removed, as Laravel's TrimStrings
/// and the poller's `nonEmptyString` leave it. A blank ID asks for no
/// idempotency.
pub(super) fn request_id(body: &serde_json::Value) -> Option<String> {
    match super::laravel_rules::normalize(body.get("poll_request_id")?) {
        Value::String(id) if !id.is_empty() => Some(id),
        _ => None,
    }
}

/// PHP's pending window: the configured poll timeout plus five seconds.
pub(super) fn pending_ttl(default_wait: u64) -> i64 {
    (i64::try_from(default_wait).unwrap_or(60) + 5).max(5)
}

/// `normalizeTaskKinds`: the distinct kinds in string order, so either order
/// of a multiplexed request is one set.
pub(super) fn normalized(kinds: &[&'static str]) -> Vec<&'static str> {
    let mut kinds = kinds.to_vec();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
}

/// `resultTtl`: an answer holding a live lease is kept until five seconds
/// after the lease ends, up to an hour; any other answer for the pending
/// window, up to a minute. The binding is rewritten with the same expiry.
fn result_ttl(response: &Value, pending_ttl: i64) -> i64 {
    let lease = response["task"]["lease_expires_at"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    match lease {
        Some(expires) if expires > now() => ((expires - now()).num_seconds() + 5).clamp(5, 3600),
        _ => pending_ttl.clamp(5, 60),
    }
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
    let valid = answer.as_object().is_some_and(|fields| fields.contains_key("task"))
        && if answer["task"].is_object() {
            let fields = match answer["task"]["task_kind"].as_str() {
                None | Some("workflow") => Some(("task_id", "workflow_task_attempt")),
                Some("update_validation") => Some(("update_validation_task_id", "update_validation_attempt")),
                _ => None,
            };
            answer["poll_status"] == "leased" && fields.is_some_and(|(id, attempt)|
                answer["task"][id].as_str().is_some_and(|id| !id.trim().is_empty())
                    && answer["task"][attempt].as_i64().is_some_and(|attempt| attempt > 0))
        } else {
            answer["task"].is_null() && matches!(answer["poll_status"].as_str(),
                Some("empty" | "timeout" | "task_queue_changed" | "stale_worker_registration"))
        };
    if valid { Ok(()) } else { Err(super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_poll_receipt")) }
}

store_methods! {
    /// A live workflow receipt replays in one snapshot. For the exact raw
    /// spelling supplied by a legacy caller, also retain its former key;
    /// normalization never rewrites or renews that committed receipt.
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
        let mut legacy = None;
        for keys in &request.legacy_keys {
            legacy = self.cached_workflow_poll_read_only_in(&mut read, request, keys, worker_id, queue, false).await?;
            if legacy.is_some() { break; }
        }
        let answer = match legacy {
            Some(answer) => Some(answer),
            None => self.cached_workflow_poll_read_only_in(&mut read, request, &request.keys, worker_id, queue, true).await?,
        };
        read.commit().await?;
        Ok(answer)
    }

    async fn workflow_poll_pair_rows(
        tx: &mut Transaction<'_, DB>, keys: &WorkflowPollKeys,
    ) -> Result<(Option<DB::Row>, Option<DB::Row>)> {
        let rows = Self::query(DB::QUERY_CACHE_GET_PAIR).bind(&keys.binding).bind(&keys.result)
            .fetch_all(&mut **tx).await?;
        let (mut binding, mut result) = (None, None);
        for row in rows {
            match DB::number(&row, "cache_part")? {
                0 => binding = Some(row),
                1 => result = Some(row),
                _ => return Err(super::refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_poll_receipt")),
            }
        }
        Ok((binding, result))
    }

    async fn cached_workflow_poll_read_only_in(
        &self, read: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, keys: &WorkflowPollKeys,
        worker_id: &str, queue: &str, leases_only: bool,
    ) -> Result<Option<Value>> {
        let at = epoch();
        let (binding, result) = Self::workflow_poll_pair_rows(read, keys).await?;
        let Some(binding) = binding else { return Ok(None); };
        if DB::number(&binding, "expiration")? <= at { return Ok(None); }
        let bound: Value = serde_json::from_str(&DB::string(&binding, "value")?)?;
        if bound["task_kinds"] != json!(request.kinds) { return Err(kinds_conflict(request, bound["task_kinds"].clone())); }
        let Some(row) = result else { return Ok(None); };
        if DB::number(&row, "expiration")? <= at { return Ok(None); }
        let mut result: Value = serde_json::from_str(&DB::string(&row, "value")?)?;
        validate_cached_answer(&result)?;
        if !result["task"].is_object() { return Ok((!leases_only).then_some(result)); }
        let kind = task_kind(&result);
        if !request.kinds.contains(&kind) { return Ok(None); }
        let deliverable = if kind == "update_validation" {
            self.validation_deliverable(read, &result["task"], worker_id, queue).await?
        } else {
            self.workflow_lease_deliverable(read, &mut result["task"], worker_id, queue).await?
        };
        Ok(deliverable.then_some(result))
    }

    /// Keys cover namespace, queue, the registration's build ID, the worker
    /// and the request ID, as PHP's cache keys do; the kind set is the
    /// binding's value, not part of the key.
    pub(super) async fn workflow_poll_request(
        &self,
        worker_id: &str,
        queue: &str,
        id: String,
        raw_id: Option<&str>,
        default_wait: u64,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let mut connection = self.pool.acquire().await?;
        self.workflow_poll_request_on(&mut connection, worker_id, queue, id, raw_id, default_wait, kinds).await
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
        raw_id: Option<&str>,
        default_wait: u64,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let registration = Self::query("SELECT build_id FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref())
            .bind(worker_id)
            .fetch_optional(connection)
            .await?;
        self.workflow_poll_request_for(registration.as_ref(), worker_id, queue, id, raw_id, default_wait, kinds)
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
        raw_id: Option<&str>,
        default_wait: u64,
        kinds: &[&'static str],
    ) -> Result<WorkflowPollRequest> {
        let build = registration
            .map(|row| DB::optional_string(row, "build_id"))
            .transpose()?
            .flatten()
            .filter(|build| !build.is_empty());
        // MySQL and MariaDB keys are varchar(64): keep 128 bits of the digest.
        let key = |prefix: &str, kind: &str, request_id: &str| {
            let material = json!([kind, self.namespace.as_ref(), queue, build, worker_id, request_id]);
            let digest: String = Sha256::digest(material.to_string().as_bytes())[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{prefix}{digest}")
        };
        let keys = WorkflowPollKeys { binding: key(PREFIX, "binding", &id), result: key(PREFIX, "result", &id) };
        let mut legacy_keys = vec![];
        if let Some(raw) = raw_id.map(str::trim).filter(|raw| !raw.is_empty() && *raw != id) {
            legacy_keys.push(WorkflowPollKeys { binding: key(LEGACY_PREFIX, "binding", raw), result: key(LEGACY_PREFIX, "result", raw) });
        }
        legacy_keys.push(WorkflowPollKeys { binding: key(LEGACY_PREFIX, "binding", &id), result: key(LEGACY_PREFIX, "result", &id) });
        Ok(WorkflowPollRequest { keys, legacy_keys, expiration_cap: None, pending_ttl: pending_ttl(default_wait), kinds: normalized(kinds), id })
    }

    /// Only an existing answer can select the old exact-spelling key. When
    /// its binding needs renewal, do the original bind/replay under the
    /// transition lock; never create legacy aliases for new requests.
    async fn replay_legacy_workflow_poll_in(
        &self, tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, worker_id: &str, queue: &str,
    ) -> Result<Option<Value>> {
        // With no former-spelling row live, none of this request's can be
        // (Server #1683): the one probe replaces a read per legacy key.
        if !Self::legacy_workflow_polls_live(tx).await? {
            return Ok(None);
        }
        for keys in &request.legacy_keys {
            let mut legacy = request.legacy(keys);
            let Some(row) = Self::query(DB::QUERY_CACHE_GET).bind(&legacy.keys.result).fetch_optional(&mut **tx).await? else { continue; };
            let expiration = DB::number(&row, "expiration")?;
            if expiration <= epoch() { continue; }
            // Recovering an expired binding cannot start a new drain window
            // beyond the retained answer's original absolute expiry.
            legacy.expiration_cap = Some(expiration);
            let cached = Self::bind_workflow_poll(tx, &legacy).await?;
            if let Some(answer) = self.deliverable_workflow_poll(tx, &legacy, worker_id, queue, cached).await? { return Ok(Some(answer)); }
        }
        Ok(None)
    }

    /// Former keys are irreversible digests. An unknown padded predecessor
    /// cannot be enumerated from a normalized ID. Until all former rows have
    /// expired, decline a new canonical claim instead of splitting its lease.
    /// Exact known predecessor answers still replay, without renewing them.
    async fn workflow_poll_normalization_ready(
        tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest,
    ) -> Result<()> {
        if request.keys.binding.starts_with(PREFIX) && Self::legacy_workflow_polls_live(tx).await? {
            return Err(normalization_pending(&request.id));
        }
        Ok(())
    }

    /// Whether any former-spelling workflow poll row is still live. Only a
    /// legacy replay writes such a row, and only after finding a live one,
    /// so once none is live none can become live: a `false` answers the
    /// rest of the transaction without another read (Server #1683). A
    /// `true` is read again, because rows expire while the transaction runs.
    async fn legacy_workflow_polls_live(tx: &mut Transaction<'_, DB>) -> Result<bool> {
        if tx.legacy_workflow_polls_live == Some(false) {
            return Ok(false);
        }
        let live = Self::query(DB::WORKFLOW_POLL_LEGACY_ACTIVE).bind(epoch()).fetch_optional(&mut **tx).await?.is_some();
        tx.legacy_workflow_polls_live = Some(live);
        Ok(live)
    }

    /// At the start of a poll: bind the request ID to its kind set, then
    /// replay its answer if that answer is still deliverable. A stale lease
    /// is forgotten, and the caller polls afresh under the same ID.
    pub(super) async fn replay_workflow_poll_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        request: &WorkflowPollRequest,
        worker_id: &str,
        queue: &str,
    ) -> Result<Option<Value>> {
        if let Some(answer) = self.replay_legacy_workflow_poll_in(tx, request, worker_id, queue).await? {
            tx.workflow_poll_replayed = Some(request.keys.binding.clone());
            return Ok(Some(answer));
        }
        self.sweep_workflow_poll_rows(tx).await?;
        let cached = Self::bind_workflow_poll(tx, request).await?;
        let replay = self.deliverable_workflow_poll(tx, request, worker_id, queue, cached).await?;
        if replay.is_none() { Self::workflow_poll_normalization_ready(tx, request).await?; }
        tx.workflow_poll_replayed = Some(request.keys.binding.clone());
        Ok(replay)
    }

    /// `bindTaskKinds`: a live binding to another set refuses the poll; an
    /// absent or expired one is written for the pending window. The binding
    /// row stays locked to the end of the transaction, so a duplicate's
    /// claim waits and then sees this one's answer.
    pub(super) async fn bind_workflow_poll(tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest) -> Result<Option<DB::Row>> {
        let binding = json!({"task_kinds": request.kinds});
        let expiration = (epoch() + request.pending_ttl).min(request.expiration_cap.unwrap_or(i64::MAX));
        Self::query(DB::QUERY_CACHE_LOCK)
            .bind(&request.keys.binding)
            .bind(binding.to_string())
            .bind(expiration)
            .execute(&mut **tx)
            .await?;
        let (row, result) = Self::workflow_poll_pair_rows(tx, &request.keys).await?;
        // An expired binding is replaced in place: the upsert below sets both
        // its value and expiration, so deleting it first would only write the
        // same key twice (Server #1683).
        let live = match row {
            Some(row) if DB::number(&row, "expiration")? <= epoch() => None,
            row => row,
        };
        if let Some(bound) = Self::workflow_poll_value(tx, &request.keys.binding, live).await? {
            if bound["task_kinds"] != binding["task_kinds"] {
                return Err(kinds_conflict(request, bound["task_kinds"].clone()));
            }
        } else {
            Self::put_workflow_poll_row_until(tx, &request.keys.binding, &binding, expiration).await?;
        }
        // The result remains an undecoded database row until the kind binding
        // has succeeded. A malformed result cannot mask a kinds conflict.
        Ok(result)
    }

    /// The cached answer if its task can still be delivered; a stale answer
    /// is deleted. A workflow lease shows the task's current lease, as PHP
    /// rebuilds it; a validation lease replays as it was delivered. An
    /// answer of a kind this request did not ask for is not replayed.
    pub(super) async fn deliverable_workflow_poll(
        &self,
        tx: &mut Transaction<'_, DB>,
        request: &WorkflowPollRequest,
        worker_id: &str,
        queue: &str,
        cached: Option<DB::Row>,
    ) -> Result<Option<Value>> {
        let Some(mut result) = Self::workflow_poll_value(tx, &request.keys.result, cached).await? else {
            return Ok(None);
        };
        validate_cached_answer(&result)?;
        if !result["task"].is_object() {
            // An empty or queue-changed answer stays as it was.
            return Ok(Some(result));
        }
        if !request.kinds.contains(&task_kind(&result)) {
            return Ok(None);
        }
        let deliverable = if task_kind(&result) == "update_validation" {
            self.validation_deliverable(tx, &result["task"], worker_id, queue).await?
        } else {
            self.workflow_lease_deliverable(tx, &mut result["task"], worker_id, queue).await?
        };
        if deliverable {
            return Ok(Some(result));
        }
        Self::query(DB::QUERY_CACHE_DELETE).bind(&request.keys.result).execute(&mut **tx).await?;
        Ok(None)
    }

    /// A deliverable lease a duplicate left under this request ID, which a
    /// claim or a no-task answer must replay rather than overwrite. Call it
    /// after `bind_workflow_poll`, whose lock orders it after any duplicate's
    /// committed answer.
    pub(super) async fn deliverable_workflow_lease(
        &self,
        tx: &mut Transaction<'_, DB>,
        request: &WorkflowPollRequest,
        worker_id: &str,
        queue: &str,
        cached: Option<DB::Row>,
    ) -> Result<Option<Value>> {
        let answer = self.deliverable_workflow_poll(tx, request, worker_id, queue, cached).await?.filter(|answer| answer["task"].is_object());
        if answer.is_none() { Self::workflow_poll_normalization_ready(tx, request).await?; }
        Ok(answer)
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

    /// Remember a poll's answer under its request ID, and rewrite the
    /// binding with PHP's result expiry. A workflow lease's answer is kept
    /// while its task can be delivered (the row decides), as PHP's lease
    /// binding replays for the whole live lease.
    ///
    /// Both rows go in one two-row upsert, after the claim's binding lock.
    /// Each expiry is still the clock read just before the statement that
    /// writes the row plus that row's own ttl, as each of PHP's two puts
    /// reads its own clock; one statement now writes both, so they share
    /// one reading. The answer can expire no later than two sequential
    /// writes would leave it, and the binding still never outlives it.
    pub(super) async fn remember_workflow_poll(tx: &mut Transaction<'_, DB>, request: &WorkflowPollRequest, response: &Value) -> Result<()> {
        let ttl = result_ttl(response, request.pending_ttl);
        let kept = if response["task"].is_object() && task_kind(response) == "workflow" { 3600 } else { ttl };
        let origin = epoch();
        Self::put_workflow_poll_pair_until(tx, &request.keys, &json!({"task_kinds": request.kinds}), origin + ttl,
            response, origin + kept).await
    }

    /// Whether a concurrent duplicate already left an answer to replay.
    pub(super) async fn workflow_poll_answered(&self, connection: &mut DB::Connection, keys: &WorkflowPollKeys) -> Result<bool> {
        Ok(match Self::query(DB::QUERY_CACHE_GET).bind(&keys.result).fetch_optional(connection).await? {
            Some(row) => DB::number(&row, "expiration")? > epoch(),
            None => false,
        })
    }

    /// Remember an answer that leased nothing (`empty` or
    /// `task_queue_changed`), in its own transaction. A duplicate may have
    /// leased under this ID after this poll's last probe; its deliverable
    /// lease is returned for the caller to replay, and stays recorded. A
    /// stale answer to a poll that carries the active registration's token is
    /// not remembered, because that poll may go on (`poll_liveness`).
    pub(super) async fn remember_empty_workflow_poll(
        &self,
        request: &WorkflowPollRequest,
        body: &Value,
        poll_status: &str,
    ) -> Result<Option<Value>> {
        let (worker_id, queue) = (super::text(body, "worker_id")?, super::text(body, "task_queue")?);
        let remembered = poll_status != super::worker_poll_fence::STALE || !self.polls_as_active_registration(body).await?;
        #[cfg(debug_assertions)]
        super::poll_pauses::stop_at(&request.id, super::poll_pauses::PollPoint::Terminal).await;
        let mut tx = self.begin().await?;
        if let Some(answer) = self.replay_legacy_workflow_poll_in(&mut tx, request, worker_id, queue).await? {
            tx.commit().await?;
            return Ok(Some(answer));
        }
        let cached = Self::bind_workflow_poll(&mut tx, request).await?;
        let lease = self.deliverable_workflow_lease(&mut tx, request, worker_id, queue, cached).await?;
        if lease.is_none() && remembered {
            Self::remember_workflow_poll(&mut tx, request, &json!({"task": null, "poll_status": poll_status})).await?;
        }
        tx.commit().await?;
        Ok(lease)
    }

    #[cfg(test)]
    pub(super) async fn workflow_poll_row(tx: &mut Transaction<'_, DB>, key: &str) -> Result<Option<Value>> {
        let row = Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_optional(&mut **tx).await?;
        Self::workflow_poll_value(tx, key, row).await
    }

    async fn workflow_poll_value(tx: &mut Transaction<'_, DB>, key: &str, row: Option<DB::Row>) -> Result<Option<Value>> {
        let Some(row) = row else { return Ok(None); };
        if DB::number(&row, "expiration")? <= epoch() {
            Self::query(DB::QUERY_CACHE_DELETE).bind(key).execute(&mut **tx).await?;
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&DB::string(&row, "value")?)?))
    }

    #[cfg(test)]
    async fn put_workflow_poll_row(tx: &mut Transaction<'_, DB>, key: &str, value: &Value, ttl: i64) -> Result<()> {
        Self::put_workflow_poll_row_until(tx, key, value, epoch() + ttl).await
    }

    /// The binding and answer rows of one poll request in one statement.
    /// Keys, JSON values and both expirations are exactly the caller's.
    async fn put_workflow_poll_pair_until(
        tx: &mut Transaction<'_, DB>, keys: &WorkflowPollKeys, binding: &Value, binding_expiration: i64,
        result: &Value, result_expiration: i64,
    ) -> Result<()> {
        Self::query(DB::QUERY_CACHE_PUT_PAIR)
            .bind(&keys.binding).bind(binding.to_string()).bind(binding_expiration)
            .bind(&keys.result).bind(result.to_string()).bind(result_expiration)
            .execute(&mut **tx).await?;
        Ok(())
    }

    async fn put_workflow_poll_row_until(tx: &mut Transaction<'_, DB>, key: &str, value: &Value, expiration: i64) -> Result<()> {
        Self::query(DB::QUERY_CACHE_PUT).bind(key).bind(value.to_string())
            .bind(expiration).execute(&mut **tx).await?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn expire_workflow_poll_binding_for_test(&self, request: &WorkflowPollRequest) {
        Self::query(DB::QUERY_CACHE_PUT).bind(&request.keys.binding)
            .bind(json!({"task_kinds":request.kinds}).to_string()).bind(epoch() - 1)
            .execute(&self.pool).await.unwrap();
        let row = Self::query(DB::QUERY_CACHE_GET).bind(&request.keys.result).fetch_one(&self.pool).await.unwrap();
        Self::query(DB::QUERY_CACHE_UPDATE).bind(DB::string(&row, "value").unwrap())
            .bind(epoch() + 20).bind(&request.keys.result).execute(&self.pool).await.unwrap();
    }

    #[cfg(test)]
    pub(super) async fn assert_workflow_poll_binding_expiry_for_test(&self, request: &WorkflowPollRequest) {
        let binding = Self::query(DB::QUERY_CACHE_GET).bind(&request.keys.binding).fetch_one(&self.pool).await.unwrap();
        let result = Self::query(DB::QUERY_CACHE_GET).bind(&request.keys.result).fetch_one(&self.pool).await.unwrap();
        assert!(DB::number(&binding, "expiration").unwrap() <= DB::number(&result, "expiration").unwrap(),
            "binding recovery cannot extend the original predecessor answer's drain window");
    }

    #[cfg(test)]
    pub(super) async fn expire_workflow_poll_for_test(&self, request: &WorkflowPollRequest) {
        for key in [&request.keys.binding, &request.keys.result] {
            let row = Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_one(&self.pool).await.unwrap();
            Self::query(DB::QUERY_CACHE_UPDATE).bind(DB::string(&row, "value").unwrap())
                .bind(epoch() - 1).bind(key).execute(&self.pool).await.unwrap();
        }
    }

    #[cfg(test)]
    pub(super) async fn qualify_workflow_poll_cache_writes(&self) {
        let mut tx = self.begin().await.unwrap();
        let key = "dw-native-workflow-poll:upsert-control";
        for (index, value) in [json!({"first":true}), json!({"replacement":null}), json!({"expired":"replaced"})].into_iter().enumerate() {
            let (result, count) = super::sql_counts::measure(Self::put_workflow_poll_row(&mut tx, key, &value, 60)).await;
            result.unwrap();
            assert_eq!(count.total(), 1);
            assert_eq!(count.count(DB::QUERY_CACHE_PUT), 1);
            let row = Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(DB::string(&row,"value").unwrap(), value.to_string());
            assert!(DB::number(&row,"expiration").unwrap() > epoch());
            if index == 1 {
                Self::query(DB::QUERY_CACHE_UPDATE).bind(value.to_string()).bind(1_i64).bind(key).execute(&mut *tx).await.unwrap();
            }
        }
        tx.rollback().await.unwrap();
        assert!(Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_optional(&self.pool).await.unwrap().is_none());
        self.qualify_workflow_poll_pair_writes().await;
        self.qualify_workflow_poll_pair_reads().await;
        self.qualify_legacy_workflow_poll_probe().await;
    }

    /// Server #1683: with no former-spelling row live, a poll reads no
    /// legacy key and probes once per transaction; with one live, every
    /// legacy key is read and the normalization fence still refuses.
    #[cfg(test)]
    async fn qualify_legacy_workflow_poll_probe(&self) {
        let request = self.workflow_poll_request_for(None, "probe-worker", "probe-queue", "probe-id".into(), Some(" probe-id"), 30, &["workflow"]).unwrap();
        assert_eq!(request.legacy_keys.len(), 1);
        let mut tx = self.begin().await.unwrap();
        let (replayed, counts) = super::sql_counts::measure(self.replay_workflow_poll_in(&mut tx, &request, "probe-worker", "probe-queue")).await;
        assert_eq!(replayed.unwrap(), None);
        assert_eq!(counts.count(DB::QUERY_CACHE_GET), 0, "no legacy key is read while none is live");
        assert_eq!(counts.count(DB::WORKFLOW_POLL_LEGACY_ACTIVE), 1, "one probe answers the replay and the fence");
        let (lease, counts) = super::sql_counts::measure(self.deliverable_workflow_lease(&mut tx, &request, "probe-worker", "probe-queue", None)).await;
        assert_eq!(lease.unwrap(), None);
        assert_eq!(counts.count(DB::WORKFLOW_POLL_LEGACY_ACTIVE), 0, "the transaction keeps the answer");
        tx.rollback().await.unwrap();

        // Another request's live former-spelling row keeps the fence.
        let mut tx = self.begin().await.unwrap();
        Self::put_workflow_poll_row(&mut tx, &format!("{LEGACY_PREFIX}other-request"), &json!({"task":null}), 60).await.unwrap();
        let (replayed, counts) = super::sql_counts::measure(self.replay_workflow_poll_in(&mut tx, &request, "probe-worker", "probe-queue")).await;
        assert!(matches!(replayed, Err(RuntimeError::Protocol { ref response, .. }) if response["reason"] == "workflow_poll_normalization_pending"));
        assert_eq!(counts.count(DB::QUERY_CACHE_GET), 1, "each legacy key is read while one is live");
        assert_eq!(counts.count(DB::WORKFLOW_POLL_LEGACY_ACTIVE), 2, "a live answer is read again");
        tx.rollback().await.unwrap();
    }

    #[cfg(test)]
    async fn qualify_workflow_poll_pair_writes(&self) {
        let keys = WorkflowPollKeys {binding:"dw-native-workflow-poll:pair-binding".into(),
            result:"dw-native-workflow-poll:pair-result".into()};
        let binding = json!({"task_kinds":["workflow","update_validation"]});
        let stored = |row: DB::Row| (DB::string(&row,"value").unwrap(),DB::number(&row,"expiration").unwrap());
        // The pair statement stores exactly the rows the two sequential
        // upserts store for the same values and expirations, whichever of
        // the two rows already exists, and touches no other key.
        for existing in [0,1,2,3] {
            let mut tx = self.begin().await.unwrap();
            Self::put_workflow_poll_row_until(&mut tx,"dw-native-workflow-poll:pair-neighbour",&json!({"kept":true}),7).await.unwrap();
            for (bit,key) in [(1,&keys.binding),(2,&keys.result)] {
                if existing & bit != 0 {
                    Self::put_workflow_poll_row_until(&mut tx,key,&json!({"old":bit}),1).await.unwrap();
                }
            }
            for (result,binding_expiration,result_expiration) in [
                (json!({"task":null,"poll_status":"empty"}),40_i64,41_i64),
                (json!({"task":{"text":"escaped \\\" λ"},"poll_status":"leased"}),4_102_444_700,4_102_444_800),
            ] {
                let (written,counts) = super::sql_counts::measure(Self::put_workflow_poll_pair_until(
                    &mut tx,&keys,&binding,binding_expiration,&result,result_expiration)).await;
                written.unwrap();
                assert_eq!(counts.total(),1);
                assert_eq!(counts.count(DB::QUERY_CACHE_PUT_PAIR),1);
                let mut paired = Vec::new();
                for key in [&keys.binding,&keys.result] {
                    paired.push(stored(Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_one(&mut *tx).await.unwrap()));
                }
                assert_eq!(paired,vec![(binding.to_string(),binding_expiration),(result.to_string(),result_expiration)]);
                let (sequential,counts) = super::sql_counts::measure(async {
                    Self::put_workflow_poll_row_until(&mut tx,&keys.binding,&binding,binding_expiration).await?;
                    Self::put_workflow_poll_row_until(&mut tx,&keys.result,&result,result_expiration).await
                }).await;
                sequential.unwrap();
                assert_eq!(counts.total(),2);
                assert_eq!(counts.count(DB::QUERY_CACHE_PUT),2);
                for (key,expected) in [&keys.binding,&keys.result].into_iter().zip(paired) {
                    assert_eq!(stored(Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_one(&mut *tx).await.unwrap()),expected);
                }
            }
            let neighbour = Self::query(DB::QUERY_CACHE_GET).bind("dw-native-workflow-poll:pair-neighbour").fetch_one(&mut *tx).await.unwrap();
            assert_eq!(stored(neighbour),(json!({"kept":true}).to_string(),7));
            tx.rollback().await.unwrap();
        }
        // Rolling back the transition restores both committed rows, value
        // and expiry, or leaves no row where there was none.
        for existing in [false,true] {
            if existing {
                for (key,value,expiration) in [(&keys.binding,"{\"task_kinds\":[\"old\"]}",11_i64),(&keys.result,"{\"task\":null,\"poll_status\":\"old\"}",12)] {
                    Self::query(DB::QUERY_CACHE_PUT).bind(key).bind(value).bind(expiration).execute(&self.pool).await.unwrap();
                }
            }
            let mut before = Vec::new();
            for key in [&keys.binding,&keys.result] {
                before.push(Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_optional(&self.pool).await.unwrap().map(stored));
            }
            let mut tx = self.begin().await.unwrap();
            Self::put_workflow_poll_pair_until(&mut tx,&keys,&binding,2_000_000_000,&json!({"task":null,"poll_status":"empty"}),2_000_000_001).await.unwrap();
            assert!(Self::query(DB::QUERY_CACHE_GET).bind(&keys.result).fetch_optional(&mut *tx).await.unwrap().is_some());
            tx.rollback().await.unwrap();
            for (key,expected) in [&keys.binding,&keys.result].into_iter().zip(before) {
                let after = Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_optional(&self.pool).await.unwrap().map(stored);
                assert_eq!(after,expected);
                assert_eq!(after.is_some(),existing);
            }
            for key in [&keys.binding,&keys.result] {
                Self::query(DB::QUERY_CACHE_DELETE).bind(key).execute(&self.pool).await.unwrap();
            }
        }
        // The caller: one statement; each row is its own ttl past one clock
        // reading taken inside the call, so the answer's expiry exceeds the
        // binding's by exactly the difference of the two ttls. A workflow
        // lease's answer is kept for an hour, any other answer only as long
        // as its binding. These are cache-writer vectors, not admitted
        // protocol deliveries.
        let request = WorkflowPollRequest {id:"pair-writer".into(),keys:keys.clone(),pending_ttl:35,
            kinds:normalized(&["workflow","update_validation"]),legacy_keys:vec![],expiration_cap:None};
        for (response,ttl,kept) in [
            (json!({"task":null,"poll_status":"empty"}),35,35),
            (json!({"task":{"task_id":"workflow","lease_expires_at":"2000-01-01T00:00:00Z"},"poll_status":"leased"}),35,3600),
            (json!({"task":{"task_kind":"update_validation","update_validation_task_id":"validation","lease_expires_at":"2000-01-01T00:00:00Z"},"poll_status":"leased"}),35,35),
        ] {
            let mut tx = self.begin().await.unwrap();
            let before = epoch();
            let (result,counts) = super::sql_counts::measure(Self::remember_workflow_poll(&mut tx,&request,&response)).await;
            result.unwrap();
            let after = epoch();
            assert_eq!(counts.total(),1);
            assert_eq!(counts.count(DB::QUERY_CACHE_PUT_PAIR),1);
            let mut expirations = Vec::new();
            for (key,value,retained) in [(&keys.binding,json!({"task_kinds":request.kinds}),ttl),(&keys.result,response,kept)] {
                let (stored_value,expiration) = stored(Self::query(DB::QUERY_CACHE_GET).bind(key).fetch_one(&mut *tx).await.unwrap());
                assert_eq!(stored_value,value.to_string());
                assert!((before+retained..=after+retained).contains(&expiration));
                expirations.push(expiration);
            }
            assert_eq!(expirations[1]-expirations[0],kept-ttl);
            tx.rollback().await.unwrap();
        }
    }

    #[cfg(test)]
    async fn qualify_workflow_poll_pair_reads(&self) {
        let keys = WorkflowPollKeys {binding:"dw-native-workflow-poll:read-binding".into(),
            result:"dw-native-workflow-poll:read-result".into()};
        for existing in [0,1,2,3] {
            let mut tx = self.begin().await.unwrap();
            for (bit,key,value,expiration) in [
                (1,&keys.binding,"{\"task_kinds\":[\"workflow\"]}",1_i64),
                (2,&keys.result,"opaque \" λ not JSON",2_000_000_000_i64),
            ] {
                if existing & bit != 0 {
                    Self::query(DB::QUERY_CACHE_PUT).bind(key).bind(value).bind(expiration)
                        .execute(&mut *tx).await.unwrap();
                }
            }
            let (pair,counts) = super::sql_counts::measure(Self::workflow_poll_pair_rows(&mut tx,&keys)).await;
            let (binding,result) = pair.unwrap();
            assert_eq!(counts.count(DB::QUERY_CACHE_GET_PAIR),1);
            assert_eq!(counts.total(),1);
            let (reference,counts) = super::sql_counts::measure(async {
                let binding = Self::query(DB::QUERY_CACHE_GET).bind(&keys.binding).fetch_optional(&mut *tx).await?;
                let result = Self::query(DB::QUERY_CACHE_GET).bind(&keys.result).fetch_optional(&mut *tx).await?;
                Ok::<_,super::RuntimeError>((binding,result))
            }).await;
            assert_eq!(counts.count(DB::QUERY_CACHE_GET),2);
            assert_eq!(counts.total(),2);
            let (old_binding,old_result) = reference.unwrap();
            for (actual,expected) in [(binding,old_binding),(result,old_result)] {
                let bytes = |row: Option<DB::Row>| row.map(|row|
                    (DB::string(&row,"value").unwrap(),DB::number(&row,"expiration").unwrap()));
                assert_eq!(bytes(actual),bytes(expected));
            }
            tx.rollback().await.unwrap();
        }
        self.qualify_workflow_poll_pair_decoding(&keys).await;
    }

    #[cfg(test)]
    async fn qualify_workflow_poll_pair_decoding(&self, keys: &WorkflowPollKeys) {
        let request = WorkflowPollRequest {id:"paired-reader".into(),keys:keys.clone(),pending_ttl:35,
            kinds:vec!["workflow"],legacy_keys:vec![],expiration_cap:None};
        let response = json!({"task":null,"poll_status":"empty"});
        for (conflict,expired) in [(false,false),(true,false),(false,true),(true,true)] {
            let mut tx = self.begin().await.unwrap();
            let kinds = if conflict {vec!["update_validation"]} else {request.kinds.clone()};
            Self::put_workflow_poll_row_until(&mut tx,&keys.binding,&json!({"task_kinds":kinds}),2_000_000_000_i64).await.unwrap();
            Self::query(DB::QUERY_CACHE_PUT).bind(&keys.result)
                .bind(if conflict {"malformed JSON must not hide the kind conflict".into()} else {response.to_string()})
                .bind(if expired {1_i64} else {2_000_000_000_i64}).execute(&mut *tx).await.unwrap();
            let (read,counts) = super::sql_counts::measure(
                self.cached_workflow_poll_read_only_in(&mut tx,&request,keys,"reader","queue",false),
            ).await;
            assert_eq!(counts.total(),1);
            assert_eq!(counts.count(DB::QUERY_CACHE_GET_PAIR),1);
            if conflict {
                match read.unwrap_err() {
                    super::RuntimeError::Protocol {response,..} => assert_eq!(response["reason"],"poll_request_task_kinds_conflict"),
                    other => panic!("a kind conflict must precede result decoding: {other:?}"),
                }
                let error = Self::bind_workflow_poll(&mut tx,&request).await.err().expect("kind binding must refuse before result parsing");
                assert!(matches!(error,super::RuntimeError::Protocol {..}));
            } else {
                assert_eq!(read.unwrap(),(!expired).then_some(response.clone()));
                // Snapshot reads leave expired rows alone, as before. The
                // locked transition deletes them when interpreting its row.
                assert!(Self::query(DB::QUERY_CACHE_GET).bind(&keys.result).fetch_optional(&mut *tx).await.unwrap().is_some());
                let (answer,counts) = super::sql_counts::measure(async {
                    let cached = Self::bind_workflow_poll(&mut tx,&request).await?;
                    self.deliverable_workflow_poll(&mut tx,&request,"reader","queue",cached).await
                }).await;
                assert_eq!(answer.unwrap(),(!expired).then_some(response.clone()));
                assert_eq!(counts.count(DB::QUERY_CACHE_GET_PAIR),1);
                assert_eq!(counts.count(DB::QUERY_CACHE_GET),0);
                assert_eq!(counts.count(DB::QUERY_CACHE_DELETE),usize::from(expired));
                assert_eq!(counts.total(),2+usize::from(expired));
                assert_eq!(Self::query(DB::QUERY_CACHE_GET).bind(&keys.result).fetch_optional(&mut *tx).await.unwrap().is_none(),expired);
            }
            tx.rollback().await.unwrap();
        }
        // Missing/expired bindings suppress a malformed result. With a
        // matching live binding, that same result remains a visible error.
        for state in [0,1,2] {
            let mut tx = self.begin().await.unwrap();
            if state != 0 {
                Self::put_workflow_poll_row_until(&mut tx,&keys.binding,&json!({"task_kinds":request.kinds}),
                    if state == 1 {1} else {2_000_000_000_i64}).await.unwrap();
            }
            Self::query(DB::QUERY_CACHE_PUT).bind(&keys.result).bind("malformed result")
                .bind(2_000_000_000_i64).execute(&mut *tx).await.unwrap();
            let read = self.cached_workflow_poll_read_only_in(&mut tx,&request,keys,"reader","queue",false).await;
            if state == 2 { assert!(read.is_err()); } else { assert_eq!(read.unwrap(),None); }
            tx.rollback().await.unwrap();
        }
        // An expired binding is replaced in place by one upsert (server
        // #1683): no delete. The original result expiry/value are not
        // renewed by reading the pair.
        let mut tx = self.begin().await.unwrap();
        Self::put_workflow_poll_row_until(&mut tx,&keys.binding,&json!({"task_kinds":["old"]}),1).await.unwrap();
        Self::put_workflow_poll_row_until(&mut tx,&keys.result,&response,2_000_000_000_i64).await.unwrap();
        let (cached,counts) = super::sql_counts::measure(Self::bind_workflow_poll(&mut tx,&request)).await;
        assert_eq!(counts.count(DB::QUERY_CACHE_DELETE),0);
        assert_eq!(counts.count(DB::QUERY_CACHE_PUT),1);
        let binding = Self::query(DB::QUERY_CACHE_GET).bind(&keys.binding).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(DB::string(&binding,"value").unwrap(),json!({"task_kinds":request.kinds}).to_string());
        assert!(DB::number(&binding,"expiration").unwrap() > epoch());
        let row = cached.unwrap().unwrap();
        assert_eq!(DB::string(&row,"value").unwrap(),response.to_string());
        assert_eq!(DB::number(&row,"expiration").unwrap(),2_000_000_000_i64);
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

pub(super) fn normalization_pending(request_id: &str) -> RuntimeError {
    RuntimeError::Protocol {
        status: StatusCode::SERVICE_UNAVAILABLE,
        response: normalization_pending_body(request_id),
    }
}

fn normalization_pending_body(request_id: &str) -> Value {
    json!({"task":null,"poll_status":"workflow_poll_normalization_pending",
        "reason":"workflow_poll_normalization_pending","message":"workflow_poll_normalization_pending",
        "retryable":true,"retry_after_seconds":1,"poll_request_id":request_id,
        "retry_same_poll_request_id":true,"claim_admitted":false})
}

pub(super) fn is_normalization_pending_response(response: &Value) -> bool {
    let Some(id) = response["poll_request_id"].as_str() else { return false; };
    !id.is_empty() && id.chars().count() <= 255
        && request_id(&json!({"poll_request_id":id})).as_deref() == Some(id)
        && *response == normalization_pending_body(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_poll_identity_uses_the_same_laravel_trimming_as_validation() {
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

    #[test]
    fn a_live_lease_keeps_its_answer_until_five_seconds_after_it_ends() {
        let lease = |seconds: i64| json!({"task":{"lease_expires_at":super::super::cooperative::timestamp(now() + chrono::Duration::seconds(seconds))}});
        assert!((64..=65).contains(&result_ttl(&lease(60), 35)));
        assert_eq!(result_ttl(&lease(7200), 35), 3600);
        assert_eq!(result_ttl(&lease(-1), 35), 35);
        assert_eq!(result_ttl(&json!({"task":null}), 35), 35);
        assert_eq!(result_ttl(&json!({"task":null}), 95), 60);
    }
}
