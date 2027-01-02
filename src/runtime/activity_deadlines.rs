//! Original authored activity deadlines, shared by claiming and outcome fences.
use super::store::{Store, id};
use super::{Result, backend::Backend, failure_commands, refuse, store::now};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use super::transaction::Transaction;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

pub(super) const NAMESPACE_ATTEMPT_TIMEOUT: &str = "namespace_start_to_close_timeout_seconds";

pub(super) const TIMEOUT_FIELDS: [&str; 4] = [
    "start_to_close_timeout",
    "schedule_to_start_timeout",
    "schedule_to_close_timeout",
    "heartbeat_timeout",
];

pub(super) fn timeout_options(command: &Value) -> Result<[Option<i64>; 4]> {
    let mut values = [None; 4];
    for (index, field) in TIMEOUT_FIELDS.iter().enumerate() {
        if let Some(value) = command.get(*field).filter(|value| !value.is_null()) {
            let seconds = value
                .as_i64()
                .filter(|seconds| *seconds > 0)
                .filter(|seconds| {
                    chrono::Duration::try_seconds(*seconds)
                        .and_then(|duration| now().checked_add_signed(duration))
                        .is_some()
                })
                .ok_or_else(|| {
                    refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_activity_timeout")
                })?;
            values[index] = Some(seconds);
        }
    }
    Ok(values)
}

pub(super) fn deadline(
    policy: &Value,
    field: &str,
    at: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    match policy.get(field).filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_i64()
            .filter(|seconds| *seconds > 0)
            .and_then(chrono::Duration::try_seconds)
            .and_then(|duration| at.checked_add_signed(duration))
            .map(Some)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "invalid_stored_activity_retry_policy")),
    }
}

pub(super) fn validate_policy(policy: &Value) -> Result<()> {
    if policy.is_null() {
        return Ok(());
    }
    let mut command = json!({"retry_policy":{"max_attempts":policy["max_attempts"], "backoff_seconds":policy["backoff_seconds"], "non_retryable_error_types":policy["non_retryable_error_types"]}});
    for field in TIMEOUT_FIELDS {
        command[field] = policy[field].clone();
    }
    if super::activity_failures::retry_policy(&command)? != *policy {
        return Err(refuse(
            StatusCode::CONFLICT,
            "invalid_stored_activity_retry_policy",
        ));
    }
    Ok(())
}

pub(super) fn expired_kind<DB: Backend>(activity: &DB::Row, at: DateTime<Utc>) -> Result<Option<&'static str>> {
    expired_kind_of::<DB>(activity, at, true)
}

/// `silence_counts`: whether a missing heartbeat ends the attempt.
fn expired_kind_of<DB: Backend>(activity: &DB::Row, at: DateTime<Utc>, silence_counts: bool) -> Result<Option<&'static str>> {
    let status = DB::string(activity, "status")?;
    if !matches!(status.as_str(), "pending" | "running") {
        return Ok(None);
    }
    for (kind, field, applies) in [
        ("schedule_to_close", "schedule_to_close_deadline_at", true),
        (
            "schedule_to_start",
            "schedule_deadline_at",
            status == "pending",
        ),
        ("heartbeat", "heartbeat_deadline_at", status == "running" && silence_counts),
        ("start_to_close", "close_deadline_at", status == "running"),
    ] {
        if applies && DB::optional_instant(activity, field)?.is_some_and(|deadline| deadline <= at)
        {
            return Ok(Some(kind));
        }
    }
    Ok(None)
}

pub(super) struct AttemptDeadlines {
    pub(super) start_to_close: Option<DateTime<Utc>>,
    pub(super) heartbeat: Option<DateTime<Utc>>,
}

/// PHP's `deadlines` map on activity claims and status reads: each deadline
/// the execution has, in UTC with microseconds, or null when it has none.
pub(super) fn deadlines_view<DB: Backend>(
    activity: &DB::Row,
    new_attempt: Option<AttemptDeadlines>,
) -> Result<Value> {
    let schedule_to_start = DB::optional_instant(activity, "schedule_deadline_at")?;
    let schedule_to_close = DB::optional_instant(activity, "schedule_to_close_deadline_at")?;
    let attempt = match new_attempt {
        Some(attempt) => attempt,
        None => AttemptDeadlines {
            start_to_close: DB::optional_instant(activity, "close_deadline_at")?,
            heartbeat: DB::optional_instant(activity, "heartbeat_deadline_at")?,
        },
    };
    let mut deadlines = serde_json::Map::new();
    for (kind, deadline) in [
        ("schedule_to_start", schedule_to_start),
        ("start_to_close", attempt.start_to_close),
        ("schedule_to_close", schedule_to_close),
        ("heartbeat", attempt.heartbeat),
    ] {
        if let Some(at) = deadline {
            deadlines.insert(
                kind.into(),
                json!(at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
            );
        }
    }
    Ok(if deadlines.is_empty() { Value::Null } else { Value::Object(deadlines) })
}

/// What happened to the worker that ran the activity, and what makes another
/// one try again when the activity has only one attempt.
fn lost_worker_message(label: &str, lease: &Value, attempt: i64, policy: &Value) -> String {
    let which = super::activity_attempts::attempt_label(attempt, policy);
    let happened = if lease["failure_reason"] == "worker_deregistered" {
        format!("The worker that ran activity {label} shut down or was deregistered before the activity finished ({which}).")
    } else {
        format!("The Server lost contact with the worker that ran activity {label} ({which}).")
    };
    if super::activity_attempts::max_attempts(policy) == Some(1) {
        format!("{happened} The activity has only one attempt. Raise max_attempts in its retry policy so that another worker can try again.")
    } else {
        happened
    }
}

/// The message for an expired deadline.
fn timeout_message<DB: Backend>(activity: &DB::Row, kind: &str) -> Result<String>
where
    usize: ColumnIndex<DB::Row>,
{
    let deadline_field = match kind {
        "schedule_to_close" => "schedule_to_close_deadline_at",
        "schedule_to_start" => "schedule_deadline_at",
        "heartbeat" => "heartbeat_deadline_at",
        _ => "close_deadline_at",
    };
    let expired_at =
        DB::instant(activity, deadline_field)?.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let label = DB::string(activity, "activity_type")?;
    if kind != "heartbeat" {
        return Ok(format!("Activity {label} {} deadline expired at {expired_at}.", kind.replace('_', "-")));
    }
    let last = DB::optional_instant(activity, "last_heartbeat_at")?
        .map_or("never".into(), |at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    Ok(format!("Activity {label} heartbeat deadline expired at {expired_at} (last heartbeat: {last})."))
}

/// Why an activity attempt lost its task lease.
#[derive(Clone, Copy)]
pub(super) enum LeaseLoss<'a> {
    /// The lease expired.
    Expired,
    /// The worker that holds it deregistered (`revokeWorkerLease`).
    Revoked { namespace: &'a str, owner: &'a str, registration_token: Option<&'a str> },
}

/// The pass over expired activity leases.
const LEASE_PASS: &str = "activity_leases";
/// Another replica settled the lease, or its worker renewed it, after the pass
/// had read it. The same task can be handed out and lost again at once, so the
/// pass doesn't leave it out for a while.
const LEASE_NOT_DUE: &str = "activity_lease_not_due";
/// What ends an activity whose worker session has ended.
const SESSION: &str = "worker_session";
/// The same for a deadline, whose activity may have its next attempt by now.
const NO_DEADLINE: &str = "no_deadline_expired";

/// What enforcing one execution's deadline did.
pub(super) enum Enforcement {
    Enforced { retried: bool },
    Skipped(&'static str),
}

/// `activityTimeoutEnforcePass`'s report over each execution's outcome.
pub(super) fn pass_report(outcomes: Vec<(String, Result<Enforcement>)>) -> (Value, bool) {
    let (mut enforced, mut skipped, mut failed) = (0, 0, 0);
    let processed = outcomes.len();
    let results: Vec<Value> = outcomes
        .into_iter()
        .map(|(id, outcome)| match outcome {
            Ok(Enforcement::Enforced { retried }) => {
                enforced += 1;
                json!({"execution_id": id, "outcome": "enforced", "has_retry": retried})
            }
            Ok(Enforcement::Skipped(reason)) => {
                skipped += 1;
                json!({"execution_id": id, "outcome": "skipped", "reason": reason})
            }
            Err(error) => {
                failed += 1;
                json!({"execution_id": id, "outcome": "error", "reason": error.safe_reason()})
            }
        })
        .collect();
    let report = json!({"processed": processed, "enforced": enforced, "skipped": skipped,
        "failed": failed, "results": results});
    (report, failed > 0)
}

/// The scheduler tick's open activities past a deadline. Either open-status
/// filter can seek its index, `dw_activity_executions_status` or
/// `dw_workflow_runs_status_deadline` (server#1256), so a tick reads open
/// work only, however many closed runs are retained. A cancelled run's open
/// activity is one abandoned at its cooperative close (Server #971).
/// How many rows one tick handles.
const SWEEP: usize = 50;
pub(super) const ACTIVITY_DEADLINES_DUE: &str = "SELECT a.id,a.workflow_run_id FROM activity_executions a JOIN workflow_runs r ON r.id=a.workflow_run_id WHERE r.status IN ('pending','running','waiting','cancelled') AND a.status IN ('pending','running') AND (a.schedule_to_close_deadline_at<=$1 OR (a.status='pending' AND a.schedule_deadline_at<=$2) OR (a.status='running' AND (a.close_deadline_at<=$3 OR a.heartbeat_deadline_at<=$4))) ORDER BY a.id LIMIT $5";

pub(super) fn timeout_reason(kind: &str) -> &'static str {
    match kind {
        "schedule_to_close" => "schedule_to_close_timeout",
        "schedule_to_start" => "schedule_to_start_timeout",
        "heartbeat" => "heartbeat_timeout",
        _ => "start_to_close_timeout",
    }
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// The deadline that had passed at `at` or, if that is earlier, when the
    /// Server last gave reports their turn. A pause of the Server isn't the
    /// worker's silence (`worker_silence`).
    pub(super) fn expired_deadline(&self, activity: &DB::Row, at: DateTime<Utc>) -> Result<Option<&'static str>> {
        let heartbeat = DB::optional_document_row(activity, "retry_policy")?.and_then(|policy| policy["heartbeat_timeout"].as_u64());
        let silence_counts = heartbeat.is_none_or(|seconds| !self.deaf.paused_within(std::time::Duration::from_secs(seconds)));
        expired_kind_of::<DB>(activity, at.min(self.deaf.judged()), silence_counts)
    }

    /// Refuses a worker's report that arrived after one of the deadlines.
    pub(super) fn fence_deadlines(&self, activity: &DB::Row) -> Result<()> {
        match self.expired_deadline(activity, super::worker_silence::arrived())? {
            Some(kind) => Err(refuse(StatusCode::CONFLICT, timeout_reason(kind))),
            None => Ok(()),
        }
    }

    pub(super) async fn expire_activity_deadlines(&self) -> Result<()> {
        const PASS: &str = "activity_deadlines";
        let boundary = self.deaf.judged();
        let candidates = Self::query(ACTIVITY_DEADLINES_DUE)
            .bind(DB::bind_time(boundary))
            .bind(DB::bind_time(boundary))
            .bind(DB::bind_time(boundary))
            .bind(DB::bind_time(boundary))
            .bind(self.failed_rows.limit(PASS, SWEEP))
            .fetch_all(&self.pool)
            .await?
            .iter().map(|row| Ok(super::background_rows::Due { id: DB::string(row, "id")?, run_id: DB::optional_string(row, "workflow_run_id")? })).collect::<Result<Vec<_>>>()?;
        for activity in self.failed_rows.select(PASS, candidates, SWEEP) {
            if let Some(Enforcement::Skipped(reason)) = self.failed_rows.settle(PASS, &activity, self.enforce_activity_deadline(&activity.id).await)?
                && reason != NO_DEADLINE
            {
                self.failed_rows.went_on(PASS, &activity.id, false);
            }
        }
        Ok(())
    }

    /// `ActivityTimeoutGuard::enforce`: retries or times out one execution
    /// whose deadline passed, or gives PHP's reason for leaving it.
    pub(super) async fn enforce_activity_deadline(&self, activity_id: &str) -> Result<Enforcement> {
        use Enforcement::Skipped;
        let mut tx = self.begin().await?;
        let Some(activity) = Self::query("SELECT * FROM activity_executions WHERE id=$1")
            .bind(activity_id)
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(Skipped("execution_not_found"));
        };
        if !matches!(DB::string(&activity, "status")?.as_str(), "pending" | "running") {
            return Ok(Skipped("execution_already_terminal"));
        }
        let run_id = DB::string(&activity, "workflow_run_id")?;
        // Core's `closesExpiredRowOfClosedRun` comes before the attempt-state
        // checks: an expired open row of a cancelled run without abandon
        // authority is cancelled without history even when its attempt is no
        // longer running. Skipped instead, it would be selected again every
        // tick and enough such rows would fill the sweep's page.
        if self.expired_deadline(&activity, now())?.is_some()
            && let Err(super::RuntimeError::Refused { reason: "run_closed", .. }) = Self::activity_run(&mut tx, &run_id, &activity).await
            && Self::cancel_closed_run_activity(&mut tx, &run_id, &activity).await?
        {
            tx.commit().await?;
            return Ok(Skipped("run_already_terminal"));
        }
        if let Some(reason) = Self::attempt_state_reason(&mut tx, &activity).await? {
            return Ok(Skipped(reason));
        }
        let Some(kind) = self.expired_deadline(&activity, now())? else {
            return Ok(Skipped(NO_DEADLINE));
        };
        let run = match Self::activity_run(&mut tx, &run_id, &activity).await {
            // The run closes in a moment. The sweep comes back to it then.
            Ok((run, true)) if Self::open_run_status(&DB::string(&run, "status")?) => return Ok(Skipped("run_already_terminal")),
            Ok((run, _)) => run,
            Err(super::RuntimeError::Refused { reason: "run_closed", .. }) => {
                return Ok(Skipped("run_already_terminal"));
            }
            Err(super::RuntimeError::Refused { reason: "cancellation_deadline_expired", .. }) => {
                return Ok(Skipped("run_already_terminal"));
            }
            Err(error) => return Err(error),
        };
        #[cfg(debug_assertions)]
        if self.grouped_timeout_fixture.load(std::sync::atomic::Ordering::Relaxed) {
            tx.workflow_turn_enrollment = super::workflow_turns::Enrollment::GroupedInputFixture;
        }
        let retried = Self::time_out_activity(&mut tx, &run, &activity, kind, None).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(Enforcement::Enforced { retried })
    }

    /// Capture the effective namespace fallback when the activity is first
    /// scheduled. The worker-authored retry policy keeps its replay identity.
    pub(super) async fn capture_activity_timeout_fallback(
        &self,
        tx: &mut Transaction<'_, DB>,
        policy: &Value,
        options: &mut Option<Value>,
    ) -> Result<()> {
        if ["start_to_close_timeout", "schedule_to_close_timeout", "heartbeat_timeout"]
            .iter().all(|field| policy[*field].is_null())
        {
            let seconds = self.activity_start_to_close_default(tx).await?;
            options.get_or_insert_with(|| json!({}))[NAMESPACE_ATTEMPT_TIMEOUT] = json!(seconds);
        }
        Ok(())
    }

    pub(super) fn activity_start_to_close_deadline(
        activity: &DB::Row,
        policy: &Value,
        at: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let explicit = deadline(policy, "start_to_close_timeout", at)?;
        if explicit.is_some() {
            return Ok(explicit);
        }
        let options = DB::optional_document_row(activity, "activity_options")?.unwrap_or(Value::Null);
        deadline(&options, NAMESPACE_ATTEMPT_TIMEOUT, at)
    }

    /// Published PHP's maintenance runs the repair pass every second, and the
    /// pass settles each expired activity lease. Native's scheduler settles
    /// them on its own ticks instead.
    pub(super) async fn expire_activity_leases(&self) -> Result<()> {
        let due = self.activity_leases_due().await?;
        self.settle_activity_leases(due).await
    }

    pub(super) async fn activity_leases_due(&self) -> Result<Vec<super::background_rows::Due>> {
        const DUE: &str = "SELECT id,workflow_run_id FROM workflow_tasks WHERE status='leased' AND task_type='activity' AND lease_expires_at IS NOT NULL AND lease_expires_at<=$1 ORDER BY lease_expires_at,id LIMIT $2";
        Self::query(DUE).bind(DB::bind_time(self.deaf.judged())).bind(self.failed_rows.limit(LEASE_PASS, SWEEP)).fetch_all(&self.pool).await?
            .iter().map(|row| Ok(super::background_rows::Due { id: DB::string(row, "id")?, run_id: DB::optional_string(row, "workflow_run_id")? })).collect()
    }

    pub(super) async fn settle_activity_leases(&self, due: Vec<super::background_rows::Due>) -> Result<()> {
        for task in self.failed_rows.select(LEASE_PASS, due, SWEEP) {
            if let Some(Enforcement::Skipped(reason)) = self.failed_rows.settle(LEASE_PASS, &task, self.enforce_lease_expiry(&task.id).await)?
                && reason != LEASE_NOT_DUE
            {
                self.failed_rows.went_on(LEASE_PASS, &task.id, false);
            }
        }
        Ok(())
    }

    /// `ActivityTimeoutEnforcer::enforceLeaseExpiry`: an activity attempt
    /// whose task lease expired before it reported an outcome closes as
    /// expired, and the activity's retry policy decides between a retry and
    /// a terminal `ActivityFailed`. An expired business deadline is left to
    /// the deadline sweep, which owns that outcome.
    pub(super) async fn enforce_lease_expiry(&self, task_id: &str) -> Result<Enforcement> {
        let mut tx = self.begin().await?;
        let outcome = Self::settle_lost_lease(&mut tx, task_id, LeaseLoss::Expired).await?;
        if let Enforcement::Enforced { .. } = outcome {
            tx.commit().await?;
            self.wake.notify_waiters();
        }
        Ok(outcome)
    }

    /// `ActivityTimeoutEnforcer::enforceExpiredAttempt` for one leased
    /// activity task, inside the caller's transaction. It writes nothing when
    /// it skips. A revocation proceeds even past an expired deadline, which
    /// then settles as that timeout; a lease the deregistered worker no longer
    /// holds is left alone.
    pub(super) async fn settle_lost_lease(
        tx: &mut Transaction<'_, DB>,
        task_id: &str,
        loss: LeaseLoss<'_>,
    ) -> Result<Enforcement> {
        use Enforcement::Skipped;
        let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_optional(&mut **tx).await?;
        if matches!(loss, LeaseLoss::Expired)
            && let Some(task) = &task
            && !(DB::string(task, "status")? == "leased" && DB::optional_instant(task, "lease_expires_at")?.is_some_and(|expiry| expiry <= now()))
        {
            return Ok(Skipped(LEASE_NOT_DUE));
        }
        if let Some(task) = task.as_ref()
            && DB::string(task, "task_type")? == "activity"
            && DB::string(task, "status")? == "leased"
        {
            let payload = DB::document_row(task, "payload")?;
            if let Some(delivery) = super::activity_deliveries::Delivery::read(&payload)?
                && !delivery.admitted
            {
                let at = now();
                let owned = match loss {
                    LeaseLoss::Expired => true,
                    LeaseLoss::Revoked { namespace, owner, registration_token } =>
                        DB::string(task, "namespace")? == namespace
                        && DB::optional_string(task, "lease_owner")?.as_deref() == Some(owner)
                        && registration_token.is_some_and(|token| delivery.matches_registration(token)),
                };
                if !owned {
                    return Ok(Skipped("provisional_activity_lease_not_owned"));
                }
                let outcome = if matches!(loss, LeaseLoss::Expired) { "expired" } else { "deregistered" };
                Self::return_activity_delivery(tx, task, payload, &delivery, outcome, at).await?;
                return Ok(Enforcement::Enforced { retried: false });
            }
        }
        let execution_id = match &task {
            Some(task) => DB::optional_document_row(task, "payload")?
                .and_then(|payload| payload["activity_execution_id"].as_str().map(str::to_owned)),
            None => None,
        };
        let (Some(task), Some(execution_id)) = (task, execution_id) else {
            return Ok(Skipped("activity_execution_missing"));
        };
        // Only the task's own run's activity (Server #765).
        let Some(activity) = Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
            .bind(&execution_id)
            .bind(DB::string(&task, "workflow_run_id")?)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(Skipped("execution_not_found"));
        };
        if !matches!(DB::string(&activity, "status")?.as_str(), "pending" | "running") {
            return Ok(Skipped("execution_already_terminal"));
        }
        let at = now();
        let deadline = expired_kind::<DB>(&activity, at)?;
        if deadline.is_some() && matches!(loss, LeaseLoss::Expired) {
            return Ok(Skipped("activity_deadline_expired"));
        }
        if let Some(reason) = Self::attempt_state_reason(tx, &activity).await? {
            return Ok(Skipped(reason));
        }
        let run = match Self::activity_run(tx, &DB::string(&activity, "workflow_run_id")?, &activity).await {
            Ok((run, true)) if Self::open_run_status(&DB::string(&run, "status")?) => return Ok(Skipped("run_already_terminal")),
            Ok((run, _)) => run,
            Err(super::RuntimeError::Refused {
                reason: "run_closed" | "cancellation_deadline_expired",
                ..
            }) => return Ok(Skipped("run_already_terminal")),
            Err(error) => return Err(error),
        };
        // `originalLeaseMatches`: the task still carries the current
        // attempt's lease.
        let attempt = match DB::optional_string(&activity, "current_attempt_id")? {
            Some(attempt_id) => Self::query("SELECT * FROM activity_attempts WHERE id=$1")
                .bind(attempt_id)
                .fetch_optional(&mut **tx)
                .await?,
            None => None,
        };
        let expires = DB::optional_instant(&task, "lease_expires_at")?;
        let owner = DB::optional_string(&task, "lease_owner")?;
        let original = match &attempt {
            Some(attempt) => {
                DB::optional_string(attempt, "workflow_task_id")?.as_deref() == Some(task_id)
                    && DB::string(&task, "status")? == "leased"
                    && DB::string(&task, "task_type")? == "activity"
                    && DB::number(&task, "attempt_count")? == DB::number(attempt, "attempt_number")?
                    && owner == DB::optional_string(attempt, "lease_owner")?
            }
            None => false,
        };
        // `leaseLossMetadata`: a revocation needs the departing owner, in its
        // namespace, with the attempt still running.
        let authorized = match loss {
            LeaseLoss::Expired => true,
            LeaseLoss::Revoked { namespace, owner: departing, .. } => {
                DB::optional_string(&run, "namespace")?.as_deref() == Some(namespace)
                    && DB::optional_string(&task, "namespace")?.as_deref() == Some(namespace)
                    && owner.as_deref() == Some(departing)
                    && match &attempt {
                        Some(attempt) => DB::string(attempt, "status")? == "running",
                        None => false,
                    }
            }
        };
        let Some(expires) = expires.filter(|_| original && authorized) else {
            return Ok(Skipped(match loss {
                LeaseLoss::Expired => "original_lease_changed",
                LeaseLoss::Revoked { .. } => "lease_owner_mismatch",
            }));
        };
        let micros = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let revoked = matches!(loss, LeaseLoss::Revoked { .. }) && at < expires;
        let mut lease = json!({"failure_reason": if revoked { "worker_deregistered" } else { "lease_expired" },
            "lease_expires_at": micros(expires), "lease_owner": owner});
        if revoked {
            lease["lease_revoked_at"] = json!(micros(Self::event_time(tx, &DB::string(&run, "id")?, at).await?));
        }
        // An expired deadline settles as that timeout, without lease metadata.
        let retried = match deadline {
            Some(kind) => Self::time_out_activity(tx, &run, &activity, kind, None).await?,
            None => Self::time_out_activity(tx, &run, &activity, "lease", Some(&lease)).await?,
        };
        Ok(Enforcement::Enforced { retried })
    }

    /// `ActivityTaskLeaseRecovery::recoverForStoppedWorker`: a deregistered
    /// worker's activity leases are settled at once, through each activity's
    /// retry policy, inside the deregistration's transaction.
    ///
    /// With `registration_token`, only that registration stops. An attempt an
    /// earlier registration of the worker ID started may still be running in
    /// its own process, so it keeps its lease (Server #2033).
    pub(super) async fn revoke_worker_activity_leases(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        worker_id: &str,
        registration_token: Option<&str>,
    ) -> Result<()> {
        let tasks = Self::query("SELECT id,payload FROM workflow_tasks WHERE namespace=$1 AND task_type='activity' AND status='leased' AND lease_owner=$2 ORDER BY id")
            .bind(namespace)
            .bind(worker_id)
            .fetch_all(&mut **tx)
            .await?;
        for task in tasks {
            let payload = DB::optional_document_row(&task, "payload")?.unwrap_or(Value::Null);
            if registration_token.is_some_and(|token| super::activity_registrations::started_by_another(&payload, token)) {
                continue;
            }
            let task_id = DB::string(&task, "id")?;
            Self::settle_lost_lease(tx, &task_id, LeaseLoss::Revoked { namespace, owner: worker_id, registration_token }).await?;
        }
        Ok(())
    }

    /// `currentAttemptStateReason`: a running execution's current attempt
    /// must still be the one it records, and running.
    async fn attempt_state_reason(
        tx: &mut Transaction<'_, DB>,
        activity: &DB::Row,
    ) -> Result<Option<&'static str>> {
        if DB::string(activity, "status")? != "running" {
            return Ok(None);
        }
        let Some(attempt_id) = DB::optional_string(activity, "current_attempt_id")? else {
            return Ok(Some("current_attempt_changed"));
        };
        let Some(attempt) = Self::query("SELECT * FROM activity_attempts WHERE id=$1")
            .bind(&attempt_id)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(Some("current_attempt_not_found"));
        };
        if DB::string(&attempt, "activity_execution_id")? != DB::string(activity, "id")?
            || DB::number(&attempt, "attempt_number")? != DB::number(activity, "attempt_count")?
        {
            return Ok(Some("current_attempt_changed"));
        }
        // Native marks an attempt whose lease lapsed `expired`; it is still current.
        if !matches!(DB::string(&attempt, "status")?.as_str(), "running" | "expired") {
            return Ok(Some("current_attempt_not_running"));
        }
        Ok(None)
    }

    /// Fails an activity that no worker can run any more: it needs a worker
    /// session that has ended and can't be taken over. `lost` names it. The
    /// workflow can catch the failure.
    pub(super) async fn fail_without_session(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        activity: &DB::Row,
        lost: &Value,
    ) -> Result<()> {
        Self::time_out_activity(tx, run, activity, SESSION, Some(lost)).await?;
        Ok(())
    }

    /// Fails the expired attempt, then schedules a retry or records the
    /// timeout. A lost lease (`lease` carries its metadata) closes the
    /// attempt as expired and settles as a lost
    /// worker instead, and so does an activity whose worker session has ended,
    /// but for good. Returns whether it retried.
    async fn time_out_activity(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        activity: &DB::Row,
        kind: &'static str,
        lease: Option<&Value>,
    ) -> Result<bool> {
        let activity_id = &DB::string(activity, "id")?;
        let run_id = DB::string(activity, "workflow_run_id")?;
        let policy = DB::optional_document_row(activity, "retry_policy")?.unwrap_or(Value::Null);
        validate_policy(&policy)?;
        let count = DB::number(activity, "attempt_count")?.max(1);
        let max = super::activity_attempts::max_attempts(&policy);
        let current = DB::optional_string(activity, "current_attempt_id")?;
        let without_session = kind == SESSION;
        let non_retryable = without_session || lease.is_some()
            && policy["non_retryable_error_types"]
                .as_array()
                .is_some_and(|types| types.contains(&json!(failure_commands::ACTIVITY_LEASE_EXPIRED)));
        // No worker took the task in the time the code allows. Another wait of
        // the same length uses up no attempt, so it could go on for ever.
        let unclaimed = kind == "schedule_to_start";
        let retried = !super::activity_attempts::exhausted(&policy, count) && kind != "schedule_to_close" && !unclaimed && !non_retryable;
        // `LocalActivityRuntime::isExecution`: a prepared local execution
        // retries and resumes on a workflow task of its run, never an
        // activity task.
        let local = DB::optional_document_row(activity, "activity_options")?
            .is_some_and(|options| options["execution_mode"] == "local");
        let local_task = |fields: Value| {
            let mut payload = json!({
                "workflow_wait_kind": "local_activity",
                "open_wait_id": format!("local-activity:{activity_id}"),
                "resume_source_kind": "local_activity",
                "resume_source_id": activity_id,
                "activity_execution_id": activity_id,
                "activity_type": DB::string(activity, "activity_type").ok(),
                "workflow_sequence": DB::number(activity, "sequence").ok(),
                "execution_mode": "local",
            });
            if let (Some(payload), Value::Object(fields)) = (payload.as_object_mut(), fields) {
                payload.extend(fields);
            }
            payload
        };
        let task = Self::query(DB::ACTIVITY_OPEN_TASK_SQL)
            .bind(&run_id)
            .bind(activity_id)
            .fetch_optional(&mut **tx)
            .await?;
        let task_id = task
            .as_ref()
            .map(|task| DB::string(task, "id"))
            .transpose()?;
        let at = now();
        let ended = Self::event_time(tx, &run_id, at).await?;
        if let Some(attempt_id) = current.as_deref() {
            let status = if lease.is_some() { "expired" } else { "failed" };
            Self::query("UPDATE activity_attempts SET status=$1,lease_expires_at=NULL,closed_at=COALESCE(closed_at,$2) WHERE id=$3 AND status='running'")
                .bind(status).bind(DB::bind_time(ended)).bind(attempt_id).execute(&mut **tx).await?;
        }
        if let Some(task_id) = task_id.as_deref() {
            // A lost lease keeps its reason on the closed task, as PHP does.
            let error = lease.and_then(|lease| lease["failure_reason"].as_str());
            Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=$1 WHERE id=$2")
                .bind(error).bind(task_id).execute(&mut **tx).await?;
        }
        let message = match lease {
            Some(lost) if without_session => format!("Activity {} can't run any more: its worker session {} has ended, and no other worker may take it over ({}).",
                DB::string(activity, "activity_type")?, lost["worker_session_id"].as_str().unwrap_or_default(), lost["worker_session_reason"].as_str().unwrap_or_default()),
            Some(lease) => lost_worker_message(&DB::string(activity, "activity_type")?, lease, count, &policy),
            None => timeout_message::<DB>(activity, kind)?,
        };
        // A lease loss names itself by its metadata and retry reason, not a
        // timeout kind.
        let lease_fields = |payload: &mut Value, retry_reason: bool| {
            if let (Some(fields), Some(Value::Object(lease))) = (payload.as_object_mut(), lease) {
                fields.remove("timeout_kind");
                for (key, value) in lease {
                    fields.insert(key.clone(), value.clone());
                }
                if retry_reason {
                    fields.insert("retry_reason".into(), lease["failure_reason"].clone());
                }
            }
        };
        if retried {
            let backoff = super::activity_attempts::wait_after(&policy, count);
            let available = chrono::Duration::try_seconds(backoff)
                .and_then(|duration| at.checked_add_signed(duration))
                .ok_or_else(|| {
                    refuse(StatusCode::CONFLICT, "invalid_stored_activity_retry_policy")
                })?;
            Self::query("UPDATE activity_executions SET status='pending',last_heartbeat_at=NULL,close_deadline_at=NULL,heartbeat_deadline_at=NULL,schedule_deadline_at=$1 WHERE id=$2")
                .bind(DB::optional_time(deadline(&policy,"schedule_to_start_timeout",available)?)).bind(activity_id).execute(&mut **tx).await?;
            let retry = if local {
                let retry_payload = local_task(json!({"retry_after_attempt_id":current,"retry_after_attempt":count,"retry_backoff_seconds":backoff,"retry_reason":"timeout","timeout_kind":kind}));
                Self::create_task(tx,&run_id,&DB::optional_string(run,"queue")?.unwrap_or_default(),"workflow",retry_payload).await?
            } else {
                let mut retry_payload = json!({"activity_execution_id":activity_id,"retry_of_task_id":task_id,"retry_after_attempt_id":current,"retry_after_attempt":count,"retry_backoff_seconds":backoff,"max_attempts":max,"retry_policy":policy,"timeout_kind":kind});
                lease_fields(&mut retry_payload, true);
                Self::create_task(tx,&run_id,&DB::string(&activity,"queue")?,"activity",retry_payload).await?
            };
            Self::query(
                "UPDATE workflow_tasks SET available_at=$1,ready_origin_at=$2,attempt_count=$3 WHERE id=$4",
            )
            .bind(DB::bind_time(available))
            .bind(DB::bind_time(available))
            .bind(count)
            .bind(&retry)
            .execute(&mut **tx)
            .await?;
            let updated = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(activity_id)
                .fetch_one(&mut **tx)
                .await?;
            let mut payload = Self::activity_payload(&updated)?;
            for (key,value) in json!({"activity_attempt_id":current,"retry_task_id":retry,"retry_of_task_id":task_id,"retry_available_at":available,"retry_backoff_seconds":backoff,"retry_after_attempt_id":current,"retry_after_attempt":count,"max_attempts":max,"retry_policy":policy,"timeout_kind":kind,"message":message}).as_object().unwrap() { if !value.is_null() {payload[key]=value.clone();} }
            lease_fields(&mut payload, true);
            // Nobody else reports a worker that died, for example one that
            // runs out of memory in every attempt.
            if lease.is_some_and(|lease| lease["failure_reason"] == "lease_expired") {
                eprintln!("{}", json!({"event":"activity_worker_lost","level":"warning","message":message,
                    "workflow_run_id":run_id,"activity_execution_id":activity_id,"activity_type":DB::string(activity, "activity_type")?,
                    "attempt_number":count,"next_attempt_at":super::activity_attempts::timestamp(available)}));
            }
            if local {
                payload["retry_reason"] = json!("timeout");
            }
            Self::append(
                tx,
                &run_id,
                "ActivityRetryScheduled",
                payload,
                task_id.as_deref(),
                None,
            )
            .await?;
        } else {
            let failure_id = id();
            // A lost lease is an internal activity failure; a deadline is a
            // timeout.
            let (failure_type, category, propagation, event) = if without_session {
                (failure_commands::WORKER_SESSION_ENDED, "internal", "activity", "ActivityFailed")
            } else if lease.is_some() {
                (failure_commands::ACTIVITY_LEASE_EXPIRED, "internal", "activity", "ActivityFailed")
            } else {
                (failure_commands::ACTIVITY_TIMED_OUT, "timeout", "timeout", "ActivityTimedOut")
            };
            Self::query(
                "UPDATE activity_executions SET status='failed',closed_at=$1 WHERE id=$2",
            )
            .bind(DB::bind_time(ended))
            .bind(activity_id)
            .execute(&mut **tx)
            .await?;
            Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,exception_class,message,non_retryable,handled,file,line,created_at,updated_at) VALUES ($1,$2,'activity_execution',$3,$4,$5,'',$6,CASE WHEN $7='true' THEN TRUE ELSE FALSE END,FALSE,'',0,$8,$9)")
                .bind(&failure_id).bind(&run_id).bind(activity_id).bind(propagation).bind(category).bind(super::report_columns::text(&message).as_ref())
                .bind(if non_retryable { "true" } else { "false" }).bind(DB::bind_time(ended)).bind(DB::bind_time(ended)).execute(&mut **tx).await?;
            let updated = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(activity_id)
                .fetch_one(&mut **tx)
                .await?;
            let mut payload = Self::activity_payload(&updated)?;
            for (key,value) in json!({"activity_attempt_id":current,"attempt_number":count,"failure_id":failure_id,"failure_category":category,"timeout_kind":kind,"message":message,"exception_type":failure_type}).as_object().unwrap() {payload[key]=value.clone();}
            if lease.is_some() {
                lease_fields(&mut payload, false);
                payload["non_retryable"] = json!(non_retryable);
            } else {
                for field in [
                    "schedule_deadline_at",
                    "close_deadline_at",
                    "schedule_to_close_deadline_at",
                    "heartbeat_deadline_at",
                ] {
                    payload[field] = json!(
                        DB::optional_instant(&activity, field)?
                            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false))
                    );
                }
            }
            let resume = super::activity_results::resolution(&payload, event);
            Self::append(
                tx,
                &run_id,
                event,
                payload,
                task_id.as_deref(),
                None,
            )
            .await?;
            // An activity abandoned at its run's cooperative close times out
            // into the closed run's history only (Server #971).
            if !matches!(DB::string(run, "status")?.as_str(), "pending" | "running" | "waiting") {
                return Ok(retried);
            }
            let metadata = super::selections::activity_metadata(DB::optional_document_row(
                &activity,
                "parallel_group_path",
            )?)?;
            Self::resolve_selection(
                tx,
                &run_id,
                &metadata,
                "activity",
                activity_id,
                event,
            )
            .await?;
            // A standalone activity's host run fails with it: as failed for a
            // lost lease, otherwise as timed out.
            let host = super::standalone_activities::HostClose::Failed {
                payload: super::standalone_activities::timed_out_payload(&failure_id, activity_id, category, non_retryable, failure_type, &message),
                closed_reason: if lease.is_some() { "failed" } else { "timed_out" },
            };
            if !Self::close_standalone_host(tx, &run_id, host).await? {
                Self::selection_resume(
                    tx,
                    &run_id,
                    &DB::string(&run, "queue")?,
                    if local {
                        local_task(json!({"workflow_event_type":event,"timeout_kind":kind}))
                    } else {
                        resume
                    },
                    &metadata,
                    false,
                )
                .await?;
            }
        }
        Ok(retried)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pass_report_counts_each_outcome_like_php() {
        let outcomes = vec![
            ("a".to_owned(), Ok(Enforcement::Enforced { retried: true })),
            ("b".to_owned(), Ok(Enforcement::Skipped("no_deadline_expired"))),
            ("c".to_owned(), Err(refuse(StatusCode::CONFLICT, "invalid_stored_activity_retry_policy"))),
        ];
        let (report, failed) = pass_report(outcomes);
        assert!(failed);
        assert_eq!((&report["processed"], &report["enforced"], &report["skipped"], &report["failed"]),
            (&json!(3), &json!(1), &json!(1), &json!(1)));
        assert_eq!(report["results"][0], json!({"execution_id":"a","outcome":"enforced","has_retry":true}));
        assert_eq!(report["results"][1]["reason"], "no_deadline_expired");
        assert_eq!(report["results"][2]["outcome"], "error");
    }

    #[tokio::test]
    async fn original_deadline_boundary_is_inclusive_and_precedence_is_stable() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let at = DateTime::parse_from_rfc3339("2020-01-02T03:04:05.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        let row = sqlx::query("SELECT 'running' AS status, '2020-01-02 03:04:05.123456' AS schedule_to_close_deadline_at, NULL AS schedule_deadline_at, '2020-01-02 03:04:05.123456' AS heartbeat_deadline_at, '2020-01-02 03:04:05.123456' AS close_deadline_at").fetch_one(&pool).await.unwrap();
        assert_eq!(
            expired_kind::<sqlx::Sqlite>(&row, at - chrono::Duration::microseconds(1)).unwrap(),
            None
        );
        assert_eq!(
            expired_kind::<sqlx::Sqlite>(&row, at).unwrap(),
            Some("schedule_to_close")
        );
        let row = sqlx::query("SELECT 'running' AS status, NULL AS schedule_to_close_deadline_at, NULL AS schedule_deadline_at, '2020-01-02 03:04:05.123456' AS heartbeat_deadline_at, '2020-01-02 03:04:05.123456' AS close_deadline_at").fetch_one(&pool).await.unwrap();
        assert_eq!(
            expired_kind::<sqlx::Sqlite>(&row, at).unwrap(),
            Some("heartbeat")
        );
        pool.close().await;
    }

    #[test]
    fn supplied_timeouts_preserve_the_full_policy_and_refuse_invalid_bounds() {
        let command = json!({"retry_policy":{"max_attempts":1,"backoff_seconds":[1,2,5,10,15,30,60,120]},"start_to_close_timeout":120,"schedule_to_close_timeout":600});
        let policy = super::super::activity_failures::retry_policy(&command).unwrap();
        assert_eq!(
            policy["backoff_seconds"],
            command["retry_policy"]["backoff_seconds"]
        );
        assert_eq!(policy["start_to_close_timeout"], 120);
        assert_eq!(policy["schedule_to_close_timeout"], 600);
        validate_policy(&policy).unwrap();
        for field in TIMEOUT_FIELDS {
            for invalid in [json!(0), json!(-1), json!(1.5), json!("1"), json!(i64::MAX)] {
                let mut bad = command.clone();
                bad[field] = invalid;
                assert!(super::super::activity_failures::retry_policy(&bad).is_err());
            }
        }
        let policy = super::super::activity_failures::retry_policy(&json!({"heartbeat_timeout":1})).unwrap();
        assert_eq!(policy["max_attempts"], Value::Null);
        assert_eq!(policy["heartbeat_timeout"], 1);
    }

    #[test]
    fn pass_report_redacts_database_errors() {
        let (report, failed) = pass_report(vec![(
            "exec-1".to_owned(),
            Err(super::super::RuntimeError::Database(sqlx::Error::Protocol(
                "SQLSTATE[42S22] SELECT private_secret FROM workflow_runs".into(),
            ))),
        )]);
        assert!(failed);
        assert_eq!(report["results"][0]["outcome"], "error");
        assert_eq!(report["results"][0]["reason"], "storage_unavailable");
    }
}
