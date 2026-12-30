//! Runtime activity lease renewal, as published Server 2.11 serves it
//! (`ActivityTaskController::renewLease` over Workflow 2.10's
//! `ActivityLeaseRenewal`). Renewal keeps a live attempt's lease for its
//! original owner. It never records progress, moves a business deadline or
//! adds history, and an expired lease cannot be revived.
use super::validation::{self, Rule};
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    store::{capabilities_slot, now},
};
use axum::http::StatusCode;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

/// Published PHP's validation rules for the request, in their order.
const RULES: &validation::Rules = &[
    ("activity_attempt_id", &[Rule::Required, Rule::String]),
    ("lease_owner", &[Rule::Required, Rule::String]),
];

/// A worker-protocol response with PHP's protocol fields.
pub(super) fn worker(status: StatusCode, mut response: Value) -> RuntimeError {
    response["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
    response["server_capabilities"] = capabilities_slot();
    RuntimeError::Protocol { status, response }
}

/// PHP's `outcomeStatus`.
fn outcome_status(reason: Option<&str>) -> StatusCode {
    match reason {
        None => StatusCode::OK,
        Some("attempt_not_found") => StatusCode::NOT_FOUND,
        Some(_) => StatusCode::CONFLICT,
    }
}

pub(super) fn micros(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The rows an attempt's authority is read from.
pub(super) struct Rows<R> {
    pub(super) attempt: R,
    pub(super) activity: Option<R>,
    pub(super) run: Option<R>,
    pub(super) task: Option<R>,
    /// The activity keeps its abandon authority after its run's
    /// cooperative close (Server #971).
    pub(super) abandoned: bool,
}

store_methods! {
    pub(crate) async fn renew_activity_lease(&self, task_id: &str, body: Value) -> Result<Value> {
        let body = validation::request_fields(body.clone());
        if let Err(RuntimeError::Protocol { status, response }) = validation::validate(&body, RULES) {
            return Err(worker(status, response));
        }
        let attempt_id = body["activity_attempt_id"].as_str().unwrap_or_default();
        let owner = body["lease_owner"].as_str().unwrap_or_default();
        let refusal = |status, error: &str, reason: &str| {
            worker(status, json!({"task_id":task_id,"activity_attempt_id":attempt_id,"error":error,"reason":reason}))
        };
        let mut tx = self.begin().await?;
        // PHP's ownership guard, in its order: the task in this namespace,
        // then the attempt by its identity, its task and its owner.
        let task = Self::query("SELECT id FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| refusal(StatusCode::NOT_FOUND, "Activity task not found.", "task_not_found"))?;
        let Some(rows) = Self::attempt_rows(&mut tx, attempt_id).await? else {
            return Err(refusal(StatusCode::NOT_FOUND, "Activity attempt not found.", "attempt_not_found"));
        };
        let observed = self.attempt_status(attempt_id, &rows, None)?;
        if observed["workflow_task_id"].as_str() != Some(DB::string(&task, "id")?.as_str()) {
            return Err(refusal(StatusCode::CONFLICT, "Activity attempt is not leased for this task.", "task_mismatch"));
        }
        if observed["lease_owner"].as_str() != Some(owner) {
            let mut error = json!({"task_id":task_id,"activity_attempt_id":attempt_id,
                "error":"Activity attempt lease is owned by another worker.","reason":"lease_owner_mismatch"});
            error["lease_owner"] = observed["lease_owner"].clone();
            return Err(worker(StatusCode::CONFLICT, error));
        }
        Self::verify_activity_credential(&mut tx, self.namespace.as_ref(), task_id, owner, &body).await?;
        if observed["can_continue"] != true {
            let mut response = observed;
            response["lease_renewed"] = json!(false);
            if self.still_stopping(&mut tx, attempt_id, false).await? {
                tx.commit().await?;
            }
            return Err(worker(outcome_status(response["reason"].as_str()), response));
        }
        // The renewal itself requires the owner of both the attempt and its
        // task, as PHP's observation with an owner does.
        let leased_by_owner = DB::optional_string(&rows.attempt, "lease_owner")?.as_deref() == Some(owner)
            && match &rows.task {
                Some(task) => DB::optional_string(task, "lease_owner")?.as_deref() == Some(owner),
                None => false,
            };
        // `heartbeatForAttempt`: a session-bound attempt renews its session
        // before its own lease; a refused renewal renews nothing.
        let mut worker_session = Value::Null;
        let session = match &rows.activity {
            Some(activity) => DB::optional_document_row(activity, "activity_options")?
                .and_then(|options| super::worker_sessions::CommandSession::from_snapshot(&options["worker_session"])),
            None => None,
        };
        if leased_by_owner && let (Some(session), Some(task)) = (&session, &rows.task) {
            match self.renew_session_for_attempt(&mut tx, session, owner, task).await? {
                Ok(snapshot) => worker_session = snapshot,
                Err((status, snapshot, renewal)) => {
                    let mut response = observed;
                    response["lease_renewed"] = json!(false);
                    response["can_continue"] = json!(false);
                    response["reason"] = renewal["reason"].clone();
                    response["worker_session"] = snapshot;
                    response["worker_session_renewal"] = renewal;
                    return Err(worker(status, response));
                }
            }
        }
        let at = now();
        let mut status = if leased_by_owner {
            let task = rows.task.as_ref().expect("task checked above");
            let run = rows.run.as_ref().expect("an attempt that can continue has a run");
            let expires = self.renewed_activity_lease(run, rows.abandoned, rows.activity.as_ref(), task, at)?;
            Self::query("UPDATE activity_attempts SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(expires))
                .bind(attempt_id)
                .execute(&mut *tx)
                .await?;
            Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
                .bind(DB::bind_time(expires))
                .bind(DB::string(task, "id")?)
                .execute(&mut *tx)
                .await?;
            let renewed = Self::attempt_rows(&mut tx, attempt_id).await?.expect("attempt read above");
            self.attempt_status(attempt_id, &renewed, None)?
        } else {
            self.attempt_status(attempt_id, &rows, Some("lease_owner_mismatch"))?
        };
        tx.commit().await?;
        status["lease_renewed"] = status["can_continue"].clone();
        status["server_time"] = json!(micros(at));
        status["task_id"] = json!(task_id);
        status["worker_session"] = worker_session;
        let code = outcome_status(status["reason"].as_str());
        if code != StatusCode::OK {
            return Err(worker(code, status));
        }
        status["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
        status["server_capabilities"] = capabilities_slot();
        Ok(status)
    }

    /// When the lease ends that an activity gets at `at`, if a worker took it at
    /// `leased_at`. The run's cancellation changes nothing about the lease of an
    /// activity that a worker had before the request, so that no step runs twice.
    /// What a worker takes after it gets the lease of a cleanup, which only an
    /// activity with the policy `abandon` may outlive.
    pub(super) fn activity_lease(&self, run: &DB::Row, run_closed: bool, activity: Option<&DB::Row>, leased_at: DateTime<Utc>, at: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let ordinary = self.activity_task_lease_seconds;
        let after_request = !run_closed && DB::optional_instant(run, "cancellation_requested_at")?.is_some_and(|requested| leased_at >= requested);
        let cleanup = if after_request { DB::optional_instant(run, "cancellation_deadline_at")? } else { None };
        let Some(deadline) = cleanup else {
            return Ok(at + chrono::Duration::seconds(ordinary));
        };
        let abandon = match activity {
            Some(activity) => DB::optional_document_row(activity, "activity_options")?.is_some_and(|options| options["cancellation_policy"] == "abandon"),
            None => false,
        };
        let lease = if abandon { super::cleanup_lease::beyond } else { super::cleanup_lease::expiry };
        Ok(lease(at, deadline, ordinary))
    }

    /// The lease after a heartbeat or a renewal, never less than the worker has
    /// already.
    pub(super) fn renewed_activity_lease(&self, run: &DB::Row, run_closed: bool, activity: Option<&DB::Row>, task: &DB::Row, at: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let lease = self.activity_lease(run, run_closed, activity, DB::instant(task, "leased_at")?, at)?;
        Ok(DB::optional_instant(task, "lease_expires_at")?.map_or(lease, |current| current.max(lease)))
    }

    /// `RuntimePayloadCompletionLease::mayResume` for an activity: its task
    /// is still leased to the owner and its attempt can continue on that task
    /// for that owner. An expired lease alone does not end it, since the
    /// activity may still renew before lease recovery.
    pub(super) async fn activity_completion_may_resume(
        &self,
        tx: &mut Transaction<'_, DB>,
        task_id: &str,
        attempt_id: &str,
        owner: &str,
    ) -> Result<bool> {
        let Some(task) = Self::query("SELECT status,lease_owner FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(false);
        };
        if DB::string(&task, "status")? != "leased" || DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner) {
            return Ok(false);
        }
        let Some(rows) = Self::attempt_rows(tx, attempt_id).await? else {
            return Ok(false);
        };
        let status = self.attempt_status(attempt_id, &rows, None)?;
        Ok(status["can_continue"] == true && status["workflow_task_id"] == task_id && status["lease_owner"] == owner)
    }

    pub(super) async fn attempt_rows(tx: &mut Transaction<'_, DB>, attempt_id: &str) -> Result<Option<Rows<DB::Row>>> {
        let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1")
            .bind(attempt_id)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(None);
        };
        let activity = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(DB::string(&attempt, "activity_execution_id")?)
            .fetch_optional(&mut **tx)
            .await?;
        let run = match &activity {
            Some(activity) => Self::query("SELECT * FROM workflow_runs WHERE id=$1")
                .bind(DB::string(activity, "workflow_run_id")?)
                .fetch_optional(&mut **tx)
                .await?,
            None => None,
        };
        let task = match DB::optional_string(&attempt, "workflow_task_id")?.filter(|id| !id.is_empty()) {
            Some(id) => Self::query("SELECT * FROM workflow_tasks WHERE id=$1")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?,
            None => None,
        };
        let abandoned = match (&activity, &run) {
            (Some(activity), Some(run)) if DB::string(run, "status")? == "cancelled" => {
                Self::abandoned_activity_allowed(&mut **tx, run, activity).await?
            }
            _ => false,
        };
        Ok(Some(Rows { attempt, activity, run, task, abandoned }))
    }

    /// Workflow's `attemptStatus` over its continuation state. `refused`
    /// replaces the state with a refusal that cannot continue.
    pub(super) fn attempt_status(&self, attempt_id: &str, rows: &Rows<DB::Row>, refused: Option<&'static str>) -> Result<Value> {
        let (can_continue, cancel_requested, reason) = match refused {
            Some(reason) => (false, false, Some(reason)),
            None => self.continuation(rows)?,
        };
        let text = |row: Option<&DB::Row>, column: &str| -> Result<Option<String>> {
            Ok(match row {
                Some(row) => DB::optional_string(row, column)?.filter(|value| !value.is_empty()),
                None => None,
            })
        };
        let instant = |row: Option<&DB::Row>, column: &str| -> Result<Option<DateTime<Utc>>> {
            Ok(match row {
                Some(row) => DB::optional_instant(row, column)?,
                None => None,
            })
        };
        let attempt = Some(&rows.attempt);
        let (activity, run, task) = (rows.activity.as_ref(), rows.run.as_ref(), rows.task.as_ref());
        let first = |values: [Option<String>; 2]| values.into_iter().flatten().next();
        let time = |values: [Option<DateTime<Utc>>; 2]| values.into_iter().flatten().next().map(micros);
        Ok(json!({
            "can_continue": can_continue,
            "cancel_requested": cancel_requested,
            "reason": reason,
            "heartbeat_recorded": false,
            "workflow_instance_id": text(run, "workflow_instance_id")?,
            "workflow_run_id": first([text(run, "id")?, first([text(activity, "workflow_run_id")?, text(attempt, "workflow_run_id")?])]),
            "workflow_task_id": first([text(task, "id")?, text(attempt, "workflow_task_id")?]),
            "activity_execution_id": first([text(activity, "id")?, text(attempt, "activity_execution_id")?]),
            "activity_attempt_id": attempt_id,
            "attempt_number": DB::number(&rows.attempt, "attempt_number").ok(),
            "run_status": text(run, "status")?,
            "run_closed_reason": text(run, "closed_reason")?,
            "run_closed_at": time([instant(run, "closed_at")?, None]),
            "activity_status": text(activity, "status")?,
            "attempt_status": text(attempt, "status")?,
            "task_status": text(task, "status")?,
            "lease_owner": first([text(attempt, "lease_owner")?, text(task, "lease_owner")?]),
            // A cancelled attempt has no lease any more. The column says until
            // when the Server waits for its stop (`end_stop_waits`).
            "lease_expires_at": if DB::string(&rows.attempt, "status")? == "cancelled" { None } else {
                time([instant(attempt, "lease_expires_at")?, instant(task, "lease_expires_at")?])
            },
            "last_heartbeat_at": time([instant(attempt, "last_heartbeat_at")?, instant(activity, "last_heartbeat_at")?]),
            "heartbeat_deadline_at": time([instant(activity, "heartbeat_deadline_at")?, None]),
        }))
    }

    /// Workflow's `attemptContinuationState`: whether the attempt may keep
    /// running, whether it was asked to stop, and why not.
    fn continuation(&self, rows: &Rows<DB::Row>) -> Result<(bool, bool, Option<&'static str>)> {
        let at = super::worker_silence::arrived();
        let attempt_status = DB::string(&rows.attempt, "status")?;
        let run_status = match &rows.run {
            Some(run) => Some(DB::string(run, "status")?),
            None => None,
        };
        if attempt_status != "running" {
            return Ok(match run_status.as_deref() {
                Some("cancelled") if !rows.abandoned => (false, true, Some("run_cancelled")),
                Some("terminated") => (false, true, Some("run_terminated")),
                // The run's own close cancelled it (Server #1193).
                Some("completed" | "failed") if attempt_status == "cancelled" => (false, true, Some("run_closed")),
                _ => (false, attempt_status == "cancelled", Some("attempt_closed")),
            });
        }
        let Some(activity) = &rows.activity else {
            return Ok((false, false, Some("activity_execution_missing")));
        };
        let (Some(run), Some(run_status)) = (&rows.run, run_status) else {
            return Ok((false, false, Some("workflow_run_missing")));
        };
        let activity_status = DB::string(activity, "status")?;
        let task_status = match &rows.task {
            Some(task) => Some(DB::string(task, "status")?),
            None => None,
        };
        match run_status.as_str() {
            "cancelled" if !rows.abandoned => return Ok((false, true, Some("run_cancelled"))),
            "terminated" => return Ok((false, true, Some("run_terminated"))),
            _ => {}
        }
        if activity_status == "cancelled" {
            return Ok((false, true, Some("activity_cancelled")));
        }
        if task_status.as_deref() == Some("cancelled") {
            return Ok((false, true, Some("task_cancelled")));
        }
        if !matches!(run_status.as_str(), "pending" | "running" | "waiting") && !rows.abandoned {
            return Ok((false, false, Some("run_closed")));
        }
        if activity_status != "running" {
            return Ok((false, false, Some("activity_not_running")));
        }
        if DB::optional_string(activity, "current_attempt_id")?.as_deref() != Some(DB::string(&rows.attempt, "id")?.as_str())
            || DB::number(activity, "attempt_count")? != DB::number(&rows.attempt, "attempt_number")?
        {
            return Ok((false, false, Some("stale_attempt")));
        }
        let Some(task) = &rows.task else {
            return Ok((false, false, Some("task_not_found")));
        };
        let payload = DB::optional_document_row(task, "payload")?.unwrap_or(Value::Null);
        if DB::string(task, "workflow_run_id")? != DB::string(activity, "workflow_run_id")?
            || payload["activity_execution_id"].as_str() != Some(DB::string(activity, "id")?.as_str())
            || DB::number(task, "attempt_count")? != DB::number(&rows.attempt, "attempt_number")?
        {
            return Ok((false, false, Some("stale_task")));
        }
        if task_status.as_deref() != Some("leased") {
            return Ok((false, false, Some("task_not_leased")));
        }
        // `ActivityAttemptAuthority::expiredReason`: the task's lease, then
        // the activity's business deadlines, then the run's.
        if DB::optional_instant(task, "lease_expires_at")?.is_none_or(|expires| at >= expires) {
            return Ok((false, false, Some("lease_expired")));
        }
        if let Some(kind) = self.expired_deadline(activity, at)? {
            return Ok((false, false, Some(super::activity_deadlines::timeout_reason(kind))));
        }
        for (reason, column) in [("run_timeout", "run_deadline_at"), ("execution_timeout", "execution_deadline_at")] {
            if DB::optional_instant(run, column)?.is_some_and(|deadline| at >= deadline) {
                return Ok((false, false, Some(reason)));
            }
        }
        Ok((true, false, None))
    }

    /// A heartbeat or a renewal of a cancelled attempt that the Server still
    /// waits for shows that its worker is alive, so its lease goes on, and with
    /// a heartbeat its heartbeat timeout too. Nothing else is recorded. The
    /// other limits stay. Returns whether the Server still waits.
    pub(super) async fn still_stopping(&self, tx: &mut Transaction<'_, DB>, attempt_id: &str, heartbeat: bool) -> Result<bool> {
        let Some(rows) = Self::attempt_rows(tx, attempt_id).await? else {
            return Ok(false);
        };
        let (Some(activity), Some(run), Some(task)) = (&rows.activity, &rows.run, &rows.task) else {
            return Ok(false);
        };
        let at = now();
        let beat = DB::optional_instant(activity, "heartbeat_deadline_at")?;
        let Some(lease) = DB::optional_instant(&rows.attempt, "lease_expires_at")?.filter(|lease| at < *lease) else {
            return Ok(false);
        };
        if DB::string(&rows.attempt, "status")? != "cancelled" || !matches!(DB::string(run, "status")?.as_str(), "pending" | "running" | "waiting")
            || beat.is_some_and(|beat| beat <= at)
        {
            return Ok(false);
        }
        let renewed = match DB::optional_instant(task, "leased_at")? {
            Some(leased_at) => self.activity_lease(run, false, Some(activity), leased_at, now())?.max(lease),
            None => lease,
        };
        Self::query("UPDATE activity_attempts SET lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(renewed)).bind(attempt_id).execute(&mut **tx).await?;
        if heartbeat && beat.is_some() {
            let policy = DB::optional_document_row(activity, "retry_policy")?.unwrap_or(Value::Null);
            Self::query("UPDATE activity_executions SET heartbeat_deadline_at=$1 WHERE id=$2")
                .bind(DB::optional_time(super::activity_deadlines::deadline(&policy, "heartbeat_timeout", at)?)).bind(DB::string(activity, "id")?)
                .execute(&mut **tx).await?;
        }
        Ok(true)
    }
}
