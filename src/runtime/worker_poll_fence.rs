//! `WorkerPollFence`, as published PHP's workflow and activity pollers keep
//! it: a held poll belongs to the worker registration it started under. The
//! poll snapshots the registration when it is admitted; before every probe,
//! and inside the claim transaction, a snapshot that no longer matches the
//! current registration ends the poll with `stale_worker_registration`, so
//! a poll left behind by a replaced process cannot lease work meant for its
//! replacement.
//!
//! A snapshot is the routing revision (queue, build ID, workflow and
//! activity types, definition fingerprints, command contracts and
//! capabilities and the parallel group policy descriptor), the
//! registration's incarnation token, and the process identity a worker
//! reports (host, process ID, process start). A registration that is not
//! active or has not heartbeated within the stale window is never current.
//!
//! Every registration native accepts rotates the token, and a heartbeat
//! keeps it, so the token says whether the registration was replaced. Two
//! processes that both report an identity under one token still differ when
//! those identities do.
//!
//! Published PHP has no token and compares the update and heartbeat times of
//! a worker that reports no process. Native did so too until Server #2034:
//! a worker's own heartbeat then ended its held poll as stale, and a worker
//! that answers this by registering again lost the activities it was
//! running. A registration without a token, such as one kept by a takeover
//! from PHP, still has only PHP's checks, times included (kept in whole
//! seconds). PHP's heuristic alone also leaves an old poll current when its
//! replacement registers in the same stored second without process metadata,
//! or reports the same process metadata (Server #749).
use super::backend::Backend;
use super::worker_refusals::{NOT_REGISTERED, STALE};
use super::{Result, store::now};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The registration a fence reads.
macro_rules! fence_registration_sql {
    ($fields:literal) => {
        concat!("SELECT ", $fields, ",(SELECT dw_worker_registration_incarnations.token FROM dw_worker_registration_incarnations WHERE dw_worker_registration_incarnations.namespace=workflow_worker_registrations.namespace AND dw_worker_registration_incarnations.worker_id=workflow_worker_registrations.worker_id AND dw_worker_registration_incarnations.status='active' ORDER BY dw_worker_registration_incarnations.created_at DESC LIMIT 1) AS incarnation_token FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
    };
}
pub(super) const FENCE_ROW: &str = fence_registration_sql!("status,task_queue,build_id,supported_workflow_types,workflow_definition_fingerprints,workflow_command_contracts,supported_activity_types,capabilities,capability_manifest,process_metrics,updated_at,last_heartbeat_at");
// Only a claim's in-transaction check reads all registration columns. Idle
// probes and admission keep their original narrower snapshot query.
pub(super) const FENCE_REGISTRATION: &str = fence_registration_sql!("workflow_worker_registrations.*");

/// How a poll is admitted.
pub(super) enum PollAdmission {
    /// No registration for this worker on this queue; the claim refuses it.
    Unregistered,
    /// A registration that is not fresh: the poll is answered at once.
    Stale,
    /// The registration the poll belongs to.
    Fenced(WorkerPollFence),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkerPollFence {
    /// The registration's active incarnation token, when native issued one.
    incarnation: Option<String>,
    routing: Value,
    pub(super) workflow_turns: bool,
    process: BTreeMap<&'static str, Value>,
    updated_at: Option<i64>,
    last_heartbeat_at: Option<i64>,
}

/// `stringValue`: a trimmed, non-empty string.
fn string_value(value: Option<String>) -> Value {
    value.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()).map_or(Value::Null, Value::String)
}

/// `stringList`: the distinct trimmed, non-empty strings, sorted.
fn string_list(value: Option<Value>) -> Value {
    let mut strings: Vec<String> = value
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    strings.sort();
    strings.dedup();
    json!(strings)
}

/// A stored map or list. An empty map equals an empty list, which a PHP
/// worker sends for it.
fn array_value(value: Option<Value>) -> Value {
    match value {
        Some(Value::Object(map)) if map.is_empty() => json!([]),
        Some(value @ (Value::Array(_) | Value::Object(_))) => value,
        _ => json!([]),
    }
}

/// `workerProcessIdentity`: host and process start as trimmed, non-empty
/// strings, and the process ID as an integer.
pub(super) fn process_identity(metrics: Option<Value>) -> BTreeMap<&'static str, Value> {
    let mut identity = BTreeMap::new();
    let Some(Value::Object(metrics)) = metrics else {
        return identity;
    };
    for key in ["host", "process_started_at"] {
        if let Some(text) = metrics.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
            identity.insert(key, json!(text));
        }
    }
    let process_id = match metrics.get("process_id") {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    };
    if let Some(process_id) = process_id {
        identity.insert("process_id", json!(process_id));
    }
    identity
}

impl WorkerPollFence {
    /// The snapshot of a registration row read with `FENCE_ROW`.
    pub(super) fn snapshot<DB: Backend>(row: &DB::Row) -> Result<Self> {
        let manifest = DB::optional_document_row(row, "capability_manifest")?;
        let group_policies = manifest.as_ref()
            .and_then(|manifest| manifest.get(super::worker_admission::PARALLEL_GROUP_POLICIES));
        let routing = json!({
            "task_queue": string_value(DB::optional_string(row, "task_queue")?),
            "build_id": string_value(DB::optional_string(row, "build_id")?),
            "supported_workflow_types": string_list(DB::optional_document_row(row, "supported_workflow_types")?),
            "workflow_definition_fingerprints": array_value(DB::optional_document_row(row, "workflow_definition_fingerprints")?),
            "workflow_command_contracts": array_value(DB::optional_document_row(row, "workflow_command_contracts")?),
            "supported_activity_types": string_list(DB::optional_document_row(row, "supported_activity_types")?),
            "capabilities": string_list(DB::optional_document_row(row, "capabilities")?),
            "parallel_group_policies": group_policies,
        });
        Ok(Self {
            incarnation: DB::optional_string(row, "incarnation_token")?,
            routing,
            workflow_turns: manifest.as_ref().is_some_and(super::workflow_turns::supported),
            process: process_identity(DB::optional_document_row(row, "process_metrics")?),
            updated_at: DB::optional_instant(row, "updated_at")?.map(|at| at.timestamp()),
            last_heartbeat_at: DB::optional_instant(row, "last_heartbeat_at")?.map(|at| at.timestamp()),
        })
    }

    pub(super) fn owns_incarnation(&self, supplied: &str) -> bool {
        supplied.len() == 32
            && supplied.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && self.incarnation.as_ref().is_some_and(|token| super::constant_time::eq_str(token, supplied))
    }

    /// Whether the snapshot's registration lists a capability flag.
    pub(super) fn has_capability(&self, flag: &str) -> bool {
        self.routing["capabilities"].as_array().is_some_and(|values| values.iter().any(|value| value == flag))
    }

    /// `isFresh`: active, and heartbeated within the stale window.
    pub(super) fn fresh<DB: Backend>(row: &DB::Row, stale_after_seconds: i64) -> Result<bool> {
        let cutoff = now() - chrono::Duration::seconds(stale_after_seconds);
        Ok(DB::optional_string(row, "status")?.as_deref() == Some("active")
            && DB::optional_instant(row, "last_heartbeat_at")?.is_some_and(|heartbeat| heartbeat >= cutoff))
    }

    /// `isCurrent`: the current registration row is fresh and still the one
    /// this snapshot was taken of.
    pub(super) fn holds<DB: Backend>(&self, current: Option<&DB::Row>, stale_after_seconds: i64) -> Result<bool> {
        let Some(row) = current else {
            return Ok(false);
        };
        if !Self::fresh::<DB>(row, stale_after_seconds)? {
            return Ok(false);
        }
        let current = Self::snapshot::<DB>(row)?;
        if current.routing != self.routing || current.workflow_turns != self.workflow_turns {
            return Ok(false);
        }
        // A re-registration native accepted rotates the incarnation, which
        // ends the snapshot whatever its metadata and timing.
        if current.incarnation != self.incarnation {
            return Ok(false);
        }
        if self.incarnation.is_some() {
            // The registration is the same one. A heartbeat moves its times
            // and may report a process it hadn't, neither of which replaces
            // it (Server #2034); another process's heartbeat does.
            return Ok(self.process.is_empty() || current.process.is_empty() || current.process == self.process);
        }
        if !self.process.is_empty() || !current.process.is_empty() {
            return Ok(current.process == self.process);
        }
        Ok(current.updated_at == self.updated_at && current.last_heartbeat_at == self.last_heartbeat_at)
    }
}

/// A poll's admission from its registration row (`FENCE_ROW`): none, or one
/// on another queue, is unregistered; one that is not fresh is stale.
pub(super) fn admit_registration<DB: Backend>(row: Option<&DB::Row>, queue: &str, stale_after_seconds: i64) -> Result<PollAdmission> {
    let Some(row) = row.filter(|row| DB::optional_string(row, "task_queue").ok().flatten().as_deref() == Some(queue)) else {
        return Ok(PollAdmission::Unregistered);
    };
    if !WorkerPollFence::fresh::<DB>(row, stale_after_seconds)? {
        return Ok(PollAdmission::Stale);
    }
    Ok(PollAdmission::Fenced(WorkerPollFence::snapshot::<DB>(row)?))
}

/// `WorkerPollFence::isFresh` for a lease owner, whose registration may be
/// missing: a missing registration is not fresh. A row that holds no
/// registration (an outer join's nulls) reads as missing.
pub(super) fn owner_fresh<DB: Backend>(row: Option<&DB::Row>, stale_after_seconds: i64) -> Result<bool> {
    row.map_or(Ok(false), |row| WorkerPollFence::fresh::<DB>(row, stale_after_seconds))
}

/// The poll answer for a fenced-off registration.
pub(super) fn stale_answer() -> Value {
    json!({"task": null, "poll_status": STALE, "server_capabilities": super::store::capabilities_slot()})
}

/// The refusal a claim raises when its poll's registration was replaced;
/// the poll answers it as [`stale_answer`].
pub(super) fn stale_claim() -> super::RuntimeError {
    super::RuntimeError::Protocol { status: axum::http::StatusCode::OK, response: json!({"task": null, "poll_status": STALE}) }
}

/// Whether an error is [`stale_claim`].
pub(super) fn is_stale_claim(error: &super::RuntimeError) -> bool {
    matches!(error, super::RuntimeError::Protocol { status, response }
        if *status == axum::http::StatusCode::OK && response["poll_status"] == STALE)
}

store_methods! {
    /// `worker_not_registered` for a worker without a record, else `refusal`.
    pub(super) async fn registration_refusal(connection: &mut DB::Connection, namespace: &str, worker_id: &str, refusal: &'static str)
        -> Result<&'static str>
    {
        let row = Self::query("SELECT status FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(namespace).bind(worker_id).fetch_optional(connection).await?;
        Ok(if row.is_some() { refusal } else { NOT_REGISTERED })
    }

    /// Whether a workflow task's lease owner has a fresh registration that is
    /// not [`outdated`](super::worker_admission::outdated), read in the
    /// caller's transaction ([`owner_fresh`]).
    pub(super) async fn lease_owner_fresh(
        tx: &mut super::transaction::Transaction<'_, DB>,
        namespace: &str,
        owner: &str,
        stale_after_seconds: i64,
    ) -> Result<bool> {
        let row = Self::query("SELECT status,last_heartbeat_at,sdk_version FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(namespace).bind(owner).fetch_optional(&mut **tx).await?;
        Ok(owner_fresh::<DB>(row.as_ref(), stale_after_seconds)?
            && !row.as_ref().map_or(Ok(false), super::worker_admission::outdated::<DB>)?)
    }

    /// Why a lease owner's registration can't act, or None when it can.
    ///
    /// Callers verify `registration_token` in `tx` (`verify_lease_credential`)
    /// before calling this. When `body` carries a non-empty token, an active,
    /// supported registration whose last heartbeat merely aged past
    /// `stale_after_seconds` (for instance during an outage) is renewed to
    /// `now()` and accepted (Server #2264), matching poll liveness (Server
    /// #2033). Superseded, replaced, outdated or deleted registrations are
    /// still refused.
    pub(super) async fn lease_owner_refusal(
        tx: &mut super::transaction::Transaction<'_, DB>,
        namespace: &str,
        owner: &str,
        stale_after_seconds: i64,
        body: &Value,
    ) -> Result<Option<&'static str>> {
        let row = Self::query("SELECT status,last_heartbeat_at,sdk_version FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(namespace).bind(owner).fetch_optional(&mut **tx).await?;
        let Some(row) = row else {
            return Ok(Some(NOT_REGISTERED));
        };
        if super::worker_admission::outdated::<DB>(&row)? {
            return Ok(Some(STALE));
        }
        if owner_fresh::<DB>(Some(&row), stale_after_seconds)? {
            return Ok(None);
        }
        let proven_token = body
            .get("registration_token")
            .and_then(Value::as_str)
            .is_some_and(|token| !token.is_empty());
        if proven_token && DB::optional_string(&row, "status")?.as_deref() == Some("active") {
            let at = now();
            Self::query("UPDATE workflow_worker_registrations SET last_heartbeat_at=$1,updated_at=$2 WHERE namespace=$3 AND worker_id=$4")
                .bind(DB::bind_time(at)).bind(DB::bind_time(at))
                .bind(namespace).bind(owner).execute(&mut **tx).await?;
            return Ok(None);
        }
        Ok(Some(STALE))
    }

    #[cfg(test)]
    pub(super) async fn admit_worker_poll(&self, worker_id: &str, queue: &str) -> Result<PollAdmission> {
        self.admit_worker_poll_on(&mut *self.pool.acquire().await?, worker_id, queue).await
    }

    /// `WorkerPollFence::snapshot` at admission, after `isFresh`, on a
    /// connection the caller holds (Server #1355).
    pub(super) async fn admit_worker_poll_on(
        &self,
        connection: &mut DB::Connection,
        worker_id: &str,
        queue: &str,
    ) -> Result<PollAdmission> {
        let row = self.poll_registration_on(connection, worker_id).await?;
        admit_registration::<DB>(row.as_ref(), queue, self.worker_stale_after_seconds)
    }

    /// The worker's registration as a poll's admission reads it
    /// (`FENCE_ROW`): every column the draining refusal, the fence and the
    /// poll request's key need. A poll reads it once and makes each of those
    /// admission checks against that one row (Server #1683).
    pub(super) async fn poll_registration_on(
        &self,
        connection: &mut DB::Connection,
        worker_id: &str,
    ) -> Result<Option<DB::Row>> {
        Ok(Self::query(FENCE_ROW).bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(connection).await?)
    }

    /// Eager dispatch distinguishes an ordinary admission decline from an
    /// unexpected stored-row decoder failure. The latter must remain visible.
    pub(super) async fn admit_carried_worker_poll(&self, worker_id: &str, queue: &str) -> Result<PollAdmission> {
        let row = Self::query(FENCE_ROW).bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&self.pool).await?;
        let Some(row) = row else { return Ok(PollAdmission::Unregistered); };
        if DB::optional_string(&row, "task_queue")?.as_deref() != Some(queue) {
            return Ok(PollAdmission::Unregistered);
        }
        if !WorkerPollFence::fresh::<DB>(&row, self.worker_stale_after_seconds)? {
            return Ok(PollAdmission::Stale);
        }
        Ok(PollAdmission::Fenced(WorkerPollFence::snapshot::<DB>(&row)?))
    }

    /// `isCurrent` before a probe.
    /// On the caller's connection: a held poll's probe reads share one
    /// (Server #1204).
    pub(super) async fn worker_poll_fence_holds(
        &self,
        connection: &mut DB::Connection,
        fence: &WorkerPollFence,
        worker_id: &str,
    ) -> Result<bool> {
        Ok(self.worker_poll_fence_check(connection, fence, worker_id).await?.0)
    }

    /// [`worker_poll_fence_holds`](Self::worker_poll_fence_holds), with the
    /// registration row it checked. The same probe reads the worker's queue
    /// and build from that row rather than reading it again (Server #1683).
    pub(super) async fn worker_poll_fence_check(
        &self,
        connection: &mut DB::Connection,
        fence: &WorkerPollFence,
        worker_id: &str,
    ) -> Result<(bool, Option<DB::Row>)> {
        let row = self.poll_registration_on(connection, worker_id).await?;
        let holds = fence.holds::<DB>(row.as_ref(), self.worker_stale_after_seconds)?;
        Ok((holds, row))
    }

    /// Return only the current row checked inside this transaction. An
    /// admission snapshot from outside the transaction is never a claim row.
    pub(super) async fn fenced_claim_registration(
        &self,
        tx: &mut super::transaction::Transaction<'_, DB>,
        fence: &WorkerPollFence,
        worker_id: &str,
    ) -> Result<Option<std::sync::Arc<DB::Row>>> {
        let row = Self::registration_row(tx, self.namespace.as_ref(), worker_id).await?;
        if fence.holds::<DB>(row.as_deref(),self.worker_stale_after_seconds)? { Ok(row) } else { Ok(None) }
    }

    /// `isCurrentForUpdate` inside a claim transaction, which transitions
    /// take one at a time.
    pub(super) async fn worker_poll_fence_holds_in(
        &self,
        tx: &mut super::transaction::Transaction<'_, DB>,
        fence: &WorkerPollFence,
        worker_id: &str,
    ) -> Result<bool> {
        // The transaction's registration snapshot answers a later fence or
        // registration read in the same transaction (Server #1683).
        let row = Self::registration_columns(tx, self.namespace.as_ref(), worker_id, FENCE_ROW).await?;
        fence.holds::<DB>(row.as_deref(), self.worker_stale_after_seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_lists_compare_as_sets_and_identity_as_php_reads_it() {
        assert_eq!(string_list(Some(json!([" b", "a", "b", "", 3]))), json!(["a", "b"]));
        assert_eq!(string_value(Some("  q ".into())), json!("q"));
        assert_eq!(string_value(Some("   ".into())), Value::Null);
        assert_eq!(array_value(Some(json!({}))), json!([]));
        assert_eq!(array_value(Some(json!("x"))), json!([]));
        let identity = process_identity(Some(json!({"host":" h ","process_id":"42","process_started_at":"","cpu_percent":3})));
        assert_eq!(identity, BTreeMap::from([("host", json!("h")), ("process_id", json!(42))]));
        assert!(process_identity(Some(json!({"process_id":"4x"}))).is_empty());
        assert!(process_identity(None).is_empty());
    }
}
