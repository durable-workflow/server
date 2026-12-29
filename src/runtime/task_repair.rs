//! `WorkflowStub::attemptRepair` for control-plane repair commands: a run
//! whose summary needs repair gets its task redispatched; any other active run
//! records that no repair was needed; a closed run's repair is a durable
//! rejection.
use super::{
    Result, RuntimeError,
    backend::Backend,
    command_intent,
    refuse,
    store::{Store, id, now},
    transaction::Transaction,
};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// How many blocked runs one registration brings forward. The others come by
/// themselves, five minutes after their last try at the latest.
const SOONER_LIMIT: i64 = 500;
/// Default and maximum number of runs repaired by one bulk repair request (Server #2043).
const BULK_REPAIR_DEFAULT_LIMIT: i64 = 100;
const BULK_REPAIR_MAX_LIMIT: i64 = 500;

/// `TaskRepairPolicy::readyTaskNeedsRedispatch` or `leaseExpired` for one
/// task row, as of `at`.
pub(super) fn needs_recovery<DB: Backend>(task: &DB::Row, at: DateTime<Utc>) -> Result<bool>
where
    usize: ColumnIndex<DB::Row>,
    for<'r> i64: Decode<'r, DB>,
{
    let status = DB::string(task, "status")?;
    if status == "leased" {
        return Ok(DB::optional_instant(task, "lease_expires_at")?.is_some_and(|expires| expires <= at));
    }
    if status != "ready" {
        return Ok(false);
    }
    let error = |field: &str| -> Result<bool> {
        Ok(DB::optional_string(task, field)?.is_some_and(|error| !error.trim().is_empty()))
    };
    let attempted = DB::optional_instant(task, "last_dispatch_attempt_at")?;
    let dispatched = DB::optional_instant(task, "last_dispatched_at")?;
    let claim_failed_at = DB::optional_instant(task, "last_claim_failed_at")?;
    let backoff = DB::optional_instant(task, "repair_available_at")?;
    let cutoff = at - Duration::seconds(super::operator_metrics::REDISPATCH_AFTER_SECONDS);
    let dispatch_failed = attempted.is_some_and(|attempted| dispatched.is_none_or(|dispatched| attempted > dispatched))
        && error("last_dispatch_error")?;
    let claim_failed = claim_failed_at.is_some() && error("last_claim_error")?;
    if dispatch_failed {
        return Ok(backoff.is_none_or(|backoff| backoff <= at));
    }
    if claim_failed {
        return Ok(match backoff {
            Some(backoff) => backoff <= at,
            None => claim_failed_at.is_some_and(|failed| failed <= cutoff),
        });
    }
    // `dispatchOverdue`: a task made available after its last dispatch is
    // overdue from its availability.
    let available = DB::optional_instant(task, "available_at")?;
    let reference = dispatched
        .or(DB::optional_instant(task, "created_at")?)
        .map(|reference| available.filter(|available| *available > reference).unwrap_or(reference));
    Ok(available.is_none_or(|available| available <= at) && reference.is_some_and(|reference| reference <= cutoff))
}

/// `recoverableTask`'s order: earliest available, then created, then id.
pub(super) fn recovery_order<DB: Backend>(task: &DB::Row) -> Result<(i64, i64, String)>
where
    usize: ColumnIndex<DB::Row>,
    for<'r> i64: Decode<'r, DB>,
{
    let millis = |field: &str| -> Result<i64> {
        Ok(DB::optional_instant(task, field)?.map_or(i64::MAX, |at| at.timestamp_millis()))
    };
    Ok((millis("available_at")?, millis("created_at")?, DB::string(task, "id")?))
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
    pub(crate) async fn repair_workflow(
        &self,
        workflow_id: &str,
        requested_run_id: Option<&str>,
        body: Value,
        context: Value,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        // Repair follows the run summary (Server #1683).
        self.run_summaries_settled().await;
        let (status, mut response) = self.repair_run(workflow_id, requested_run_id, body, context, codec).await?;
        // `ServerWorkflowControlPlane::withDefinitionRouting`: the route of the
        // repaired run's next ready task.
        let mut tx = self.begin_read().await?;
        let run = match response["run_id"].as_str() {
            Some(run_id) => Self::query("SELECT * FROM workflow_runs WHERE id=$1 AND namespace=$2")
                .bind(run_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?,
            None => Self::query("SELECT r.* FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1 AND i.namespace=$2")
                .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?,
        };
        if let Some(run) = run {
            response["definition_routing"] = self.definition_inspect(&mut tx, &run, None, None).await?;
        }
        tx.commit().await?;
        Ok((status, response))
    }

    async fn repair_run(
        &self,
        workflow_id: &str,
        requested_run_id: Option<&str>,
        body: Value,
        context: Value,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        if !body.is_object()
            || body.get("request_id").is_some_and(|value| {
                !value.is_null() && value.as_str().is_none_or(|id| id.chars().count() > 255)
            })
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
        }
        let wake = match body.get("wake") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request")),
        };
        let targeted = TargetedRetry::from_body(&body, requested_run_id)?;
        if targeted.is_some() && wake {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
        }
        let mut tx = self.begin().await?;
        let instance = Self::query("SELECT * FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(workflow_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let run_id = DB::string(&instance, "current_run_id")?;
        if let Some(target) = targeted {
            return self.repair_delayed_retry(tx, workflow_id, &run_id, &context, target, codec).await;
        }
        if requested_run_id.is_some_and(|selected| selected != run_id) {
            return Err(RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({
                    "workflow_id":workflow_id,"run_id":requested_run_id,"target_scope":"run",
                    "reason":"historical_run_command_rejected",
                    "message":"Commands cannot target historical runs. Use the instance-level endpoint to command the current run, or omit the run ID."
                }),
            });
        }
        let current = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(&run_id)
            .fetch_one(&mut *tx)
            .await?;
        if !matches!(DB::string(&current, "status")?.as_str(), "pending" | "running" | "waiting") {
            return Self::reject_repair(tx, workflow_id, &current, &context).await;
        }
        let run = Self::active_run(&mut tx, &run_id).await.map_err(|error| match error {
            RuntimeError::Refused { status, reason: reason @ "cancellation_deadline_expired" } => RuntimeError::Protocol {
                status,
                response: json!({
                    "workflow_id": workflow_id, "run_id": run_id, "reason": reason,
                    "message": "The run was cancelled and its cleanup time is over, so the Server is closing it. It can't be repaired."
                }),
            },
            error => error,
        })?;
        // A blocked run is tried again by itself. Repair means now.
        if let Some(task) = Self::try_blocked_run_now(&mut tx, &run).await? {
            let identity = (DB::string(&task, "id")?, "workflow".to_owned());
            let blocked = DB::optional_instant(&task, "blocked_since")?.is_some();
            let liveness = Some(if blocked { "workflow_replay_blocked" } else { "workflow_task_claim_failed" });
            let payload = super::worker_incarnations::repair_command_payload(codec, liveness.map(str::to_owned), None, Some(identity)).await?;
            let recorded = Repair { liveness, wait_kind: None, payload: &payload, task: Some(&task), target: None };
            let response = Self::record_repair(&mut tx, workflow_id, &run, &context, recorded).await?;
            tx.commit().await?;
            self.wake.notify_waiters();
            return Ok((StatusCode::OK, response));
        }
        // A scoped operator repair can recover a released tracked writer
        // before ordinary liveness projection, which only sees its ready task.
        let recovered_turn = if requested_run_id.is_some() {
            Self::recover_released_cancellation_turn(&mut tx, &run).await?
        } else {
            None
        };
        // PHP projects the run, then repairs only what its summary says needs it.
        Self::project_run_summary(&mut tx, &run_id).await?;
        let summary = Self::query("SELECT liveness_state,wait_kind,open_wait_id,resume_source_kind,resume_source_id FROM workflow_run_summaries WHERE id=$1")
            .bind(&run_id)
            .fetch_optional(&mut *tx)
            .await?;
        let field = |name: &str| -> Result<Option<String>> {
            summary.as_ref().map(|row| DB::optional_string(row, name)).transpose().map(Option::flatten)
        };
        let (liveness, wait_kind) = (field("liveness_state")?, field("wait_kind")?);
        let task = match (recovered_turn, &summary) {
            (Some(task), _) => Some(task),
            (None, Some(summary)) if liveness.as_deref() == Some("repair_needed") => Self::recover_task(&mut tx, &run, summary).await?,
            // Where the summary sees nothing wrong, the run's own rows decide.
            // A cancelled run whose steps have all stopped gets its turn.
            (None, _) => match Self::recover_turn(&mut tx, &run, liveness.as_deref().is_none_or(|state| matches!(state, "waiting_for_cancellation" | super::claims::WAITS_FOR_UNKNOWN))).await? {
                Some(task_id) => Some(Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&task_id).fetch_one(&mut *tx).await?),
                None => None,
            },
        };
        let task = match task {
            Some(task) => Some(task),
            None if wake && DB::string(&run, "status")? == "waiting" => {
                Self::wake_waiting_run(&mut tx, &run).await?
            }
            None => None,
        };
        let task_type = task.as_ref().map(|task| DB::string(task, "task_type")).transpose()?;
        let identity = task.as_ref().map(|task| DB::string(task, "id")).transpose()?.zip(task_type);
        let payload = super::worker_incarnations::repair_command_payload(codec, liveness.clone(), wait_kind.clone(), identity).await?;
        let recorded = Repair { liveness: liveness.as_deref(), wait_kind: wait_kind.as_deref(), payload: &payload, task: task.as_ref(), target: None };
        let response = Self::record_repair(&mut tx, workflow_id, &run, &context, recorded).await?;
        if let Some(task) = &task {
            // `TaskDispatcher::markDispatched`, which PHP runs after the commit.
            let at = now();
            Self::query("UPDATE workflow_tasks SET last_dispatch_attempt_at=$1,last_dispatched_at=$2,last_dispatch_error=NULL,repair_available_at=NULL WHERE id=$3 AND status='ready'")
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::string(task, "id")?).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok((StatusCode::OK, response))
    }

    async fn repair_delayed_retry(
        &self,
        mut tx: Transaction<'_, DB>,
        workflow_id: &str,
        run_id: &str,
        context: &Value,
        target: TargetedRetry<'_>,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        let intent = target.intent(context);
        if let Some((command, digest)) = Self::retained_command(&mut tx, workflow_id, "repair", target.request_id).await? {
            if digest != intent {
                return Err(refuse(StatusCode::CONFLICT, "request_id_conflict"));
            }
            let receipt = Self::retained_retry_repair(workflow_id, &command, target)?;
            tx.commit().await?;
            return Ok((StatusCode::OK, receipt));
        }
        if target.run_id.is_some_and(|requested| requested != run_id) {
            return Err(refuse(StatusCode::CONFLICT, "historical_run_command_rejected"));
        }
        // The Native transition lock serializes task leasing, workflow closure,
        // and command admission across all three storage backends.
        let run = Self::active_run(&mut tx, run_id).await?;
        let task = self.advance_delayed_retry(&mut tx, run_id, target.task_id).await?;
        let identity = task.as_ref().map(|_| (target.task_id.to_owned(), "workflow".to_owned()));
        let payload = super::worker_incarnations::repair_command_payload(codec, None, None, identity).await?;
        let recorded = Repair { liveness: None, wait_kind: None, payload: &payload, task: task.as_ref(), target: Some(target) };
        let receipt = Self::record_repair(&mut tx, workflow_id, &run, context, recorded).await?;
        if task.is_some() {
            Self::project_run_summary(&mut tx, run_id).await?;
        }
        tx.commit().await?;
        if task.is_some() {
            self.wake.notify_waiters();
        }
        Ok((StatusCode::OK, receipt))
    }

    async fn advance_delayed_retry(
        &self,
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
    ) -> Result<Option<DB::Row>> {
        let at = now();
        let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND workflow_run_id=$2 AND namespace=$3 AND task_type='workflow' AND status='ready' AND lease_owner IS NULL AND lease_expires_at IS NULL AND repair_available_at IS NULL AND available_at>$4")
            .bind(task_id).bind(run_id).bind(self.namespace.as_ref()).bind(DB::bind_time(at)).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let payload = DB::document_row(&task, "payload")?;
        if DB::string(&task, "id")? != task_id
            || payload[super::task_failures::CONSECUTIVE_FAULTS].as_i64().is_none_or(|count| count < 1)
        {
            return Ok(None);
        }
        Self::query("UPDATE workflow_tasks SET available_at=$1,updated_at=$2 WHERE id=$3")
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(task_id).execute(&mut **tx).await?;
        let task = Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(task_id).fetch_one(&mut **tx).await?;
        Ok(Some(task))
    }

    fn retained_retry_repair(workflow_id: &str, command: &DB::Row, target: TargetedRetry<'_>) -> Result<Value> {
        let run_id = DB::string(command, "workflow_run_id")?;
        Ok(json!({"accepted":true,"workflow_id":workflow_id,"run_id":run_id,"workflow_type":DB::string(command, "workflow_type")?,
            "command_id":DB::string(command, "id")?,"command_sequence":DB::number(command, "command_sequence")?,
            "command_status":"accepted","command_source":"control_plane","outcome":DB::string(command, "outcome")?,
            "requested_run_id":target.run_id,"resolved_run_id":run_id,"target_scope":target.scope(),
            "reason":null,"rejection_reason":null,"validation_errors":[],
            "request_id":target.request_id,"retry_task_id":target.task_id,"retained":true}))
    }

    /// `TaskRepair::repairRun`: the run's recoverable task is recovered (an
    /// overdue ready task counts one more repair, an expired workflow lease
    /// returns to ready, and a running activity's expired lease is settled by
    /// its retry policy, as `ActivityTimeoutEnforcer::enforceLeaseExpiry`
    /// settles it); without one, the missing task is created. Returns the task
    /// the repair dispatches, if any.
    async fn recover_task(tx: &mut Transaction<'_, DB>, run: &DB::Row, summary: &DB::Row) -> Result<Option<DB::Row>> {
        let run_id = DB::string(run, "id")?;
        let at = now();
        let tasks = Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased')")
            .bind(&run_id)
            .fetch_all(&mut **tx)
            .await?;
        let mut recoverable = Vec::new();
        for task in tasks {
            if needs_recovery::<DB>(&task, at)? {
                recoverable.push((recovery_order::<DB>(&task)?, task));
            }
        }
        recoverable.sort_by(|left, right| left.0.cmp(&right.0));
        let task_id = match recoverable.into_iter().next() {
            Some((_, task)) => {
                let task_id = DB::string(&task, "id")?;
                match Self::recover_task_row(tx, run, &task, at).await? {
                    super::repair_pass::Recovered::Task => task_id,
                    super::repair_pass::Recovered::Nothing => return Ok(None),
                    super::repair_pass::Recovered::ExpireLease => {
                        match Self::settle_lost_lease(tx, &task_id, super::activity_deadlines::LeaseLoss::Expired).await? {
                            // The enforcer's `next_task`: the retry, or the
                            // workflow task that sees the failure.
                            super::activity_deadlines::Enforcement::Enforced { .. } => {
                                match Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND status='ready' ORDER BY created_at DESC,id DESC LIMIT 1")
                                    .bind(&run_id).fetch_optional(&mut **tx).await?
                                {
                                    Some(row) => DB::string(&row, "id")?,
                                    None => return Ok(None),
                                }
                            }
                            super::activity_deadlines::Enforcement::Skipped(_) => return Ok(None),
                        }
                    }
                }
            }
            None => Self::create_missing_task(tx, run, summary).await?,
        };
        tx.summary_changed(&run_id);
        Ok(Some(Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&task_id).fetch_one(&mut **tx).await?))
    }

    /// `TaskRepair::createMissingTask` for a run whose summary needs repair:
    /// - waiting on an activity, the pending execution's activity task, with
    ///   its latest retry's fields and availability;
    /// - waiting on a timer, the pending timer's task, available at its fire
    ///   time;
    /// - waiting on a condition or signal wait's timeout timer, a workflow
    ///   task that applies the timeout once it has fired, or else the timer's
    ///   task, available at its deadline;
    /// - otherwise, or when that execution or timer is gone, a workflow task
    ///   with `forMissingWorkflowTask`'s payload: the accepted update's, the
    ///   received signal's or the resolved child's resume fields, or none.
    ///
    /// Each counts one repair. Returns the new task's id.
    pub(super) async fn create_missing_task(tx: &mut Transaction<'_, DB>, run: &DB::Row, summary: &DB::Row) -> Result<String> {
        let run_id = DB::string(run, "id")?;
        let field = |name: &str| -> Result<Option<String>> {
            Ok(DB::optional_string(summary, name)?.filter(|value| !value.is_empty()))
        };
        let wait_kind = field("wait_kind")?.unwrap_or_default();
        let resume_kind = field("resume_source_kind")?;
        let resume_id = field("resume_source_id")?.filter(|id| !id.trim().is_empty());
        let open_wait_id = field("open_wait_id")?;
        let run_queue = DB::string(run, "queue")?;
        if wait_kind == "activity"
            && let Some(execution) = Self::pending_execution(tx, &run_id, resume_id.as_deref()).await?
        {
            let execution_id = DB::string(&execution, "id")?;
            let mut payload = json!({"activity_execution_id": execution_id});
            let mut available = None;
            // `latestRetryScheduledEvent`: the retry that left this execution
            // pending carries its task's fields and availability.
            // After the tenth attempt the execution holds it, not history.
            let options = DB::optional_document_row(&execution, "activity_options")?;
            let mut retries: Vec<Value> = super::activity_attempts::late_retry(options.as_ref()).cloned().into_iter().collect();
            if retries.is_empty() {
                for row in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='ActivityRetryScheduled' ORDER BY sequence DESC")
                    .bind(&run_id).fetch_all(&mut **tx).await?
                {
                    retries.push(DB::document_row(&row, "payload")?);
                }
            }
            for retry in retries {
                if retry["activity_execution_id"] != execution_id.as_str() {
                    continue;
                }
                for key in ["retry_of_task_id", "retry_after_attempt_id", "retry_after_attempt", "retry_backoff_seconds", "max_attempts", "retry_policy"] {
                    if let Some(value) = retry.get(key) {
                        payload[key] = value.clone();
                    }
                }
                available = retry["retry_available_at"].as_str().and_then(parse_time);
                break;
            }
            if payload.get("retry_after_attempt").is_some() && payload.get("retry_policy").is_none()
                && let Some(policy) = DB::optional_document_row(&execution, "retry_policy")?.filter(Value::is_object)
            {
                payload["retry_policy"] = policy;
            }
            let queue = DB::optional_string(&execution, "queue")?.unwrap_or(run_queue);
            let task_id = Self::create_task_dispatched(tx, &run_id, &queue, "activity", payload, false).await?;
            Self::query("UPDATE workflow_tasks SET repair_count=1,attempt_count=$1,available_at=$2,ready_origin_at=$3 WHERE id=$4")
                .bind(DB::number(&execution, "attempt_count")?.max(0)).bind(DB::bind_time(available.unwrap_or_else(now)))
                .bind(DB::optional_time(available)).bind(&task_id).execute(&mut **tx).await?;
            Self::retarget_wait(tx, &run_id, "activity", &execution_id, "activity", &task_id).await?;
            return Ok(task_id);
        }
        if wait_kind == "timer"
            && let Some(timer) = Self::pending_timer(tx, &run_id, resume_id.as_deref()).await?
        {
            let timer_id = DB::string(&timer, "id")?;
            let task_id = Self::create_task_dispatched(tx, &run_id, &run_queue, "timer", json!({"timer_id": timer_id}), false).await?;
            let fire_at = DB::optional_instant(&timer, "fire_at")?.unwrap_or_else(now);
            Self::query("UPDATE workflow_tasks SET repair_count=1,available_at=$1 WHERE id=$2")
                .bind(DB::bind_time(fire_at)).bind(&task_id).execute(&mut **tx).await?;
            Self::retarget_wait(tx, &run_id, "timer", &timer_id, "timer", &task_id).await?;
            return Ok(task_id);
        }
        if matches!(wait_kind.as_str(), "condition" | "signal")
            && resume_kind.as_deref() == Some("timer")
            && let Some(task_id) = Self::create_missing_timeout_task(tx, &run_id, &run_queue, &wait_kind, open_wait_id.as_deref(), resume_id.as_deref()).await?
        {
            return Ok(task_id);
        }
        let mut payload = Self::missing_workflow_task_payload(tx, &run_id, &wait_kind, resume_kind.as_deref(), resume_id.as_deref(), open_wait_id.as_deref()).await?;
        let update = (payload["resume_source_kind"] == "workflow_update").then(|| payload["workflow_update_id"].as_str().map(str::to_owned)).flatten();
        // A task that names what it is for takes the place of a lost one.
        if payload.as_object().is_some_and(serde_json::Map::is_empty) {
            payload[super::claims::IDLE_REPAIR] = json!(true);
        }
        let task_id = Self::create_task_dispatched(tx, &run_id, &run_queue, "workflow", payload, false).await?;
        Self::query("UPDATE workflow_tasks SET repair_count=1 WHERE id=$1").bind(&task_id).execute(&mut **tx).await?;
        if wait_kind == "update"
            && let Some(update) = update
        {
            Self::retarget_wait(tx, &run_id, "update", &update, "workflow", &task_id).await?;
        }
        Ok(task_id)
    }

    /// The condition or signal timeout branch of `createMissingTask`. The wait
    /// is the open one the summary names, or else the one on the summary's
    /// timer (a signal wait whose timeout fired counts as open). Returns
    /// `None` when there is no timer to restore.
    async fn create_missing_timeout_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        kind: &str,
        open_wait_id: Option<&str>,
        resume_id: Option<&str>,
    ) -> Result<Option<String>> {
        let mut waits = Vec::new();
        for row in Self::query("SELECT wait_id,status,source_status,sequence,deadline_at,resume_source_kind,resume_source_id FROM workflow_run_waits WHERE workflow_run_id=$1 AND kind=$2 ORDER BY sequence,wait_id")
            .bind(run_id).bind(kind).fetch_all(&mut **tx).await?
        {
            let open = DB::string(&row, "status")? == "open"
                || (kind == "signal" && DB::optional_string(&row, "source_status")?.as_deref() == Some("timed_out"));
            if open {
                waits.push(row);
            }
        }
        let timer_of = |row: &DB::Row| -> Result<Option<String>> {
            Ok(if DB::optional_string(row, "resume_source_kind")?.as_deref() == Some("timer") {
                DB::optional_string(row, "resume_source_id")?.filter(|id| !id.is_empty())
            } else {
                None
            })
        };
        let mut wait = None;
        for row in &waits {
            if open_wait_id.is_some_and(|id| DB::string(row, "wait_id").is_ok_and(|wait_id| wait_id == id)) {
                wait = Some(row);
                break;
            }
        }
        if wait.is_none()
            && let Some(resume_id) = resume_id
        {
            for row in &waits {
                if timer_of(row)?.as_deref() == Some(resume_id) {
                    wait = Some(row);
                    break;
                }
            }
        }
        let Some(timer_id) = wait.map(timer_of).transpose()?.flatten().or(resume_id.map(str::to_owned)) else {
            return Ok(None);
        };
        let timer = Self::query("SELECT * FROM workflow_run_timers WHERE id=$1 AND workflow_run_id=$2")
            .bind(&timer_id).bind(run_id).fetch_optional(&mut **tx).await?;
        // The wait's fields, as its timer was scheduled, and when it fired.
        let mut fields = json!({});
        let mut fired_at = None;
        for row in Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('TimerScheduled','TimerFired') ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if payload["timer_id"] != timer_id.as_str() {
                continue;
            }
            if DB::string(&row, "event_type")? == "TimerScheduled" {
                fields = super::wait_timeouts::wait_fields(&payload);
            } else {
                fired_at = payload["fired_at"].as_str().and_then(parse_time);
            }
        }
        if wait.is_none() {
            fields = json!({});
        }
        let fired_at = fired_at.or(timer.as_ref().map(|timer| DB::optional_instant(timer, "fired_at")).transpose()?.flatten());
        let fired = fired_at.is_some()
            || timer.as_ref().map(|timer| DB::string(timer, "status")).transpose()?.as_deref() == Some("fired");
        let (wait_key, name_keys): (&str, &[&str]) = if kind == "condition" {
            ("condition_wait_id", &["condition_key", "condition_definition_fingerprint"])
        } else {
            ("signal_wait_id", &["signal_name"])
        };
        let text = |value: &Value| value.as_str().filter(|value| !value.is_empty()).map(str::to_owned);
        if fired {
            let mut payload = serde_json::Map::new();
            payload.insert("workflow_wait_kind".into(), json!(kind));
            if let Some(id) = text(&fields[wait_key]).or(open_wait_id.map(str::to_owned)) {
                payload.insert("open_wait_id".into(), json!(id));
            }
            payload.insert("resume_source_kind".into(), json!("timer"));
            payload.insert("resume_source_id".into(), json!(timer_id));
            payload.insert("timer_id".into(), json!(timer_id));
            for key in std::iter::once(&wait_key).chain(name_keys) {
                if let Some(value) = text(&fields[*key]) {
                    payload.insert((*key).into(), json!(value));
                }
            }
            if let Some(sequence) = wait.map(|wait| DB::optional_number(wait, "sequence")).transpose()?.flatten() {
                payload.insert("workflow_sequence".into(), json!(sequence));
            }
            let task_id = Self::create_task_dispatched(tx, run_id, queue, "workflow", Value::Object(payload), false).await?;
            Self::query("UPDATE workflow_tasks SET repair_count=1,available_at=$1 WHERE id=$2")
                .bind(DB::bind_time(fired_at.unwrap_or_else(now))).bind(&task_id).execute(&mut **tx).await?;
            return Ok(Some(task_id));
        }
        let Some(timer) = timer else {
            return Ok(None);
        };
        // The timer task carries the wait's fields as native schedules it, so
        // the timer fires with the identity its wait opened with.
        let mut payload = fields;
        payload["timer_id"] = json!(timer_id);
        let at = now();
        let deadline = wait.map(|wait| DB::optional_instant(wait, "deadline_at")).transpose()?.flatten()
            .or(DB::optional_instant(&timer, "fire_at")?)
            .filter(|deadline| *deadline > at)
            .unwrap_or(at);
        let task_id = Self::create_task_dispatched(tx, run_id, queue, "timer", payload, false).await?;
        Self::query("UPDATE workflow_tasks SET repair_count=1,available_at=$1 WHERE id=$2")
            .bind(DB::bind_time(deadline)).bind(&task_id).execute(&mut **tx).await?;
        if let Some(wait) = wait {
            Self::query("UPDATE workflow_run_waits SET task_backed=TRUE,task_id=$1,task_type='timer',task_status='ready',updated_at=$2 WHERE workflow_run_id=$3 AND kind=$4 AND wait_id=$5")
                .bind(&task_id).bind(DB::bind_time(at)).bind(run_id).bind(kind).bind(DB::string(wait, "wait_id")?)
                .execute(&mut **tx).await?;
        }
        Ok(Some(task_id))
    }

    /// `WorkflowTaskPayload::forMissingWorkflowTask`: an update or signal
    /// wait resumes from its update or signal row when it still exists
    /// (`forUpdate`, `forSignal`), else from the summary; a child wait resumes
    /// from its child run; any other wait has an empty payload.
    async fn missing_workflow_task_payload(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        wait_kind: &str,
        resume_kind: Option<&str>,
        resume_id: Option<&str>,
        open_wait_id: Option<&str>,
    ) -> Result<Value> {
        let filtered = |pairs: Vec<(&str, Option<String>)>| -> Value {
            Value::Object(pairs.into_iter().filter_map(|(key, value)| value.map(|value| (key.to_owned(), json!(value)))).collect())
        };
        let owned = |value: Option<&str>| value.map(str::to_owned);
        let summary_fallback = |id_key: &str, source: &str| {
            filtered(vec![
                ("workflow_wait_kind", Some(wait_kind.to_owned())),
                ("open_wait_id", owned(open_wait_id)),
                ("resume_source_kind", owned(resume_kind)),
                ("resume_source_id", owned(resume_id)),
                (id_key, owned(resume_id).filter(|_| resume_kind == Some(source))),
            ])
        };
        Ok(match wait_kind {
            "update" => {
                let update = match resume_id.filter(|_| resume_kind == Some("workflow_update")) {
                    Some(id) => Self::query("SELECT id,workflow_command_id FROM workflow_updates WHERE id=$1 AND workflow_run_id=$2")
                        .bind(id).bind(run_id).fetch_optional(&mut **tx).await?,
                    None => None,
                };
                match update {
                    Some(update) => {
                        let id = DB::string(&update, "id")?;
                        filtered(vec![
                            ("workflow_wait_kind", Some("update".into())),
                            ("open_wait_id", Some(format!("update:{id}"))),
                            ("resume_source_kind", Some("workflow_update".into())),
                            ("resume_source_id", Some(id.clone())),
                            ("workflow_update_id", Some(id)),
                            ("workflow_command_id", DB::optional_string(&update, "workflow_command_id")?),
                        ])
                    }
                    None => summary_fallback("workflow_update_id", "workflow_update"),
                }
            }
            "signal" => {
                let signal = match resume_id.filter(|_| resume_kind == Some("workflow_signal")) {
                    Some(id) => Self::query("SELECT id,signal_name,workflow_command_id FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2")
                        .bind(id).bind(run_id).fetch_optional(&mut **tx).await?,
                    None => None,
                };
                match signal {
                    Some(signal) => {
                        let id = DB::string(&signal, "id")?;
                        filtered(vec![
                            ("workflow_wait_kind", Some("signal".into())),
                            ("open_wait_id", Some(format!("signal-application:{id}"))),
                            ("resume_source_kind", Some("workflow_signal".into())),
                            ("resume_source_id", Some(id.clone())),
                            ("workflow_signal_id", Some(id)),
                            ("signal_name", DB::optional_string(&signal, "signal_name")?),
                            ("workflow_command_id", DB::optional_string(&signal, "workflow_command_id")?),
                        ])
                    }
                    None => summary_fallback("workflow_signal_id", "workflow_signal"),
                }
            }
            "child" => filtered(vec![
                ("workflow_wait_kind", Some("child".into())),
                ("open_wait_id", owned(open_wait_id)),
                ("resume_source_kind", Some("child_workflow_run".into())),
                ("resume_source_id", owned(resume_id)),
                ("child_call_id", open_wait_id.and_then(|id| id.strip_prefix("child:")).filter(|id| !id.is_empty()).map(str::to_owned)),
                ("child_workflow_run_id", owned(resume_id)),
            ]),
            _ => json!({}),
        })
    }

    /// The run's open wait on that activity, timer or update is backed by the
    /// new task, as PHP's projection reads it from the task the repair created.
    async fn retarget_wait(tx: &mut Transaction<'_, DB>, run_id: &str, kind: &str, source_id: &str, task_type: &str, task_id: &str) -> Result<()> {
        Self::query("UPDATE workflow_run_waits SET task_backed=TRUE,task_id=$1,task_type=$2,task_status='ready',updated_at=$3 WHERE workflow_run_id=$4 AND kind=$5 AND resume_source_id=$6 AND status='open'")
            .bind(task_id).bind(task_type).bind(DB::bind_time(now())).bind(run_id).bind(kind).bind(source_id)
            .execute(&mut **tx).await?;
        Ok(())
    }

    /// `ActivityRecovery::pendingExecutionForSummary`: the summary's activity
    /// when it is pending, else the run's first pending activity.
    async fn pending_execution(tx: &mut Transaction<'_, DB>, run_id: &str, resume_id: Option<&str>) -> Result<Option<DB::Row>> {
        if let Some(resume_id) = resume_id
            && let Some(execution) = Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2 AND status='pending'")
                .bind(resume_id).bind(run_id).fetch_optional(&mut **tx).await?
        {
            return Ok(Some(execution));
        }
        Ok(Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND status='pending' ORDER BY sequence,id LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?)
    }

    /// `restorePendingTimerFromSummary`: the summary's timer when it is
    /// pending, else the run's first pending timer that is not a condition or
    /// signal wait's timeout.
    async fn pending_timer(tx: &mut Transaction<'_, DB>, run_id: &str, resume_id: Option<&str>) -> Result<Option<DB::Row>> {
        if let Some(resume_id) = resume_id
            && let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE id=$1 AND workflow_run_id=$2 AND status='pending'")
                .bind(resume_id).bind(run_id).fetch_optional(&mut **tx).await?
        {
            return Ok(Some(timer));
        }
        let mut timeouts = Vec::new();
        for row in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='TimerScheduled'")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if matches!(payload["timer_kind"].as_str(), Some("condition_timeout" | "signal_timeout"))
                && let Some(id) = payload["timer_id"].as_str()
            {
                timeouts.push(id.to_owned());
            }
        }
        for timer in Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' ORDER BY sequence,id")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            if !timeouts.contains(&DB::string(&timer, "id")?) {
                return Ok(Some(timer));
            }
        }
        Ok(None)
    }

    /// Offers the waiting tasks of a blocked run now, also one that the Server
    /// couldn't hand out. Returns the one that runs
    /// the workflow, or an update's if there is no other.
    async fn try_blocked_run_now(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<Option<DB::Row>> {
        let at = now();
        let mut offered: Option<DB::Row> = None;
        for task in Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready' AND (blocked_since IS NOT NULL OR (last_claim_error IS NOT NULL AND available_at>$2)) ORDER BY available_at,id")
            .bind(DB::string(run, "id")?).bind(DB::bind_time(at)).fetch_all(&mut **tx).await?
        {
            Self::recover_task_row(tx, run, &task, at).await?;
            let task_id = DB::string(&task, "id")?;
            Self::query("UPDATE workflow_tasks SET available_at=$1,last_dispatch_attempt_at=$2,last_dispatched_at=$3,last_dispatch_error=NULL WHERE id=$4")
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&task_id).execute(&mut **tx).await?;
            let update = |task: &DB::Row| Ok::<_, RuntimeError>(super::updates::carries_update(&DB::document_row(task, "payload")?));
            if match &offered { None => true, Some(first) => update(first)? && !update(&task)? } {
                offered = Some(Self::query("SELECT * FROM workflow_tasks WHERE id=$1").bind(&task_id).fetch_one(&mut **tx).await?);
            }
        }
        Ok(offered)
    }

    /// A new worker process on `queue` may have the code that can replay the
    /// blocked runs. They are tried within the next minute, but none of them
    /// more than once a minute, however often workers restart. Runs that all
    /// failed just now are spread over the 15 seconds after that minute.
    pub(super) async fn try_blocked_runs_sooner(tx: &mut Transaction<'_, DB>, namespace: &str, queue: &str) -> Result<()> {
        let (at, minute) = (now(), Duration::minutes(1));
        let waiting = Self::query("SELECT id,workflow_run_id,available_at,updated_at FROM workflow_tasks \
            WHERE status='ready' AND available_at>$1 AND namespace=$2 AND queue=$3 AND task_type='workflow' AND blocked_since IS NOT NULL \
            ORDER BY available_at DESC,id LIMIT $4")
            .bind(DB::bind_time(at + minute)).bind(namespace).bind(queue).bind(SOONER_LIMIT).fetch_all(&mut **tx).await?;
        for task in &waiting {
            let run_id = DB::string(task, "workflow_run_id")?;
            let failed_at = DB::optional_instant(task, "updated_at")?.unwrap_or(at);
            let share = super::task_failures::spread(&run_id) as i32;
            let sooner = (at + minute * share / 256).max(failed_at + minute + minute * share / 1024);
            if sooner < DB::instant(task, "available_at")? {
                Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE id=$2")
                    .bind(DB::bind_time(sooner)).bind(DB::string(task, "id")?).execute(&mut **tx).await?;
                tx.summary_changed(&run_id);
            }
        }
        Ok(())
    }
    /// The accepted repair command, its `RepairRequested` event and PHP's
    /// response.
    async fn record_repair(
        tx: &mut Transaction<'_, DB>,
        workflow_id: &str,
        run: &DB::Row,
        context: &Value,
        repair: Repair<'_, DB::Row>,
    ) -> Result<Value> {
        let run_id = DB::string(run, "id")?;
        let sequence = DB::number(run, "last_command_sequence")?
            .checked_add(1)
            .filter(|count| *count <= DB::REPAIR_COUNTER_MAX)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let outcome = if repair.task.is_some() { "repair_dispatched" } else { "repair_not_needed" };
        let timestamp = now();
        let command_id = id();
        // Generic repair keeps its original instance target. An explicit retry
        // repair also records the requested run and the caller's request key.
        let requested_run = repair.target.and_then(|target| target.run_id);
        let scope = repair.target.map_or("instance", TargetedRetry::scope);
        let key = repair.target.map(|target| command_intent::key_token("repair", target.request_id));
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,target_scope,status,outcome,workflow_type,payload_codec,payload,command_sequence,accepted_at,applied_at,context,requested_workflow_run_id,request_id) VALUES ($1,$2,$3,$4,'repair','control_plane',$5,'accepted',$6,$7,'avro',$8,$9,$10,$11,$12,$13,$14)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(scope).bind(outcome).bind(DB::string(run, "workflow_type")?)
            .bind(repair.payload).bind(sequence).bind(DB::bind_time(timestamp)).bind(DB::bind_time(timestamp))
            .bind(DB::document(context)).bind(requested_run).bind(key.as_deref()).execute(&mut **tx).await?;
        if let Some(target) = repair.target {
            let namespace = DB::string(run, "namespace")?;
            Self::record_command_intent(tx, &command_id, &namespace, &target.intent(context)).await?;
        }
        let progress = (repair.target.is_none() || repair.task.is_some()).then_some(timestamp);
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1,last_progress_at=COALESCE($2,last_progress_at) WHERE id=$3")
        .bind(sequence)
        .bind(DB::optional_time(progress))
        .bind(&run_id)
        .execute(&mut **tx)
        .await?;
        // Targeted backoff repair is scheduler-only. Its durable command
        // receipt is the audit record, preserving the original replay prefix
        // for the worker that claims the retry.
        if repair.target.is_none() {
            let task_id = repair.task.map(|task| DB::string(task, "id")).transpose()?;
            let task_type = repair.task.map(|task| DB::string(task, "task_type")).transpose()?;
            let mut event = json!({
                "workflow_command_id":command_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id,
                "command_type":"repair","outcome":outcome,"liveness_state":repair.liveness,
                "wait_kind":repair.wait_kind,"task_id":task_id,"task_type":task_type,
            });
            if let Some(task) = repair.task {
                event["task"] = Self::task_snapshot(task)?;
            }
            Self::append(tx, &run_id, "RepairRequested", event, task_id.as_deref(), Some(&command_id)).await?;
        }
        let mut receipt = json!({"workflow_id":workflow_id,"run_id":run_id,"workflow_type":DB::string(run, "workflow_type")?,
            "command_id":command_id,"command_sequence":sequence,"command_status":"accepted",
            "command_source":"control_plane","outcome":outcome,"requested_run_id":requested_run,
            "resolved_run_id":run_id,"target_scope":scope,"reason":null,"rejection_reason":null,
            "validation_errors":[]});
        if let Some(target) = repair.target {
            receipt["accepted"] = json!(true);
            receipt["request_id"] = json!(target.request_id);
            receipt["retry_task_id"] = json!(target.task_id);
            receipt["retained"] = json!(false);
        }
        Ok(receipt)
    }

    /// PHP's `rejectCommand` for a closed run: a durable rejected command and
    /// a 409, without a history event.
    async fn reject_repair(
        mut tx: Transaction<'_, DB>,
        workflow_id: &str,
        run: &DB::Row,
        context: &Value,
    ) -> Result<(StatusCode, Value)> {
        let run_id = DB::string(run, "id")?;
        let sequence = DB::number(run, "last_command_sequence")?
            .checked_add(1)
            .filter(|count| *count <= DB::REPAIR_COUNTER_MAX)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let command_id = id();
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,target_scope,status,outcome,rejection_reason,workflow_type,payload_codec,command_sequence,rejected_at,context) VALUES ($1,$2,$3,$4,'repair','control_plane','instance','rejected','rejected_not_active','run_not_active',$5,'avro',$6,$7,$8)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(DB::string(run, "workflow_type")?)
            .bind(sequence).bind(DB::bind_time(now())).bind(DB::document(context)).execute(&mut *tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(sequence)
            .bind(&run_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((
            StatusCode::CONFLICT,
            json!({"accepted":false,"workflow_id":workflow_id,"run_id":run_id,"workflow_type":DB::string(run, "workflow_type")?,
                "command_id":command_id,"command_sequence":sequence,"command_status":"rejected",
                "command_source":"control_plane","outcome":"rejected_not_active","requested_run_id":null,
                "resolved_run_id":run_id,"target_scope":"instance","reason":"run_not_active",
                "rejection_reason":"run_not_active","validation_errors":[]}),
        ))
    }

    /// Create one ready workflow task for a waiting run that has no open
    /// workflow task (Server #2043).
    async fn wake_waiting_run(tx: &mut Transaction<'_, DB>, run: &DB::Row) -> Result<Option<DB::Row>> {
        let run_id = DB::string(run, "id")?;
        let open = Self::scalar(
            "SELECT COUNT(*) FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased')",
        )
        .bind(&run_id)
        .fetch_one(&mut **tx)
        .await?;
        if open > 0 {
            return Ok(None);
        }
        let task_id = Self::create_task_dispatched(
            tx,
            &run_id,
            &DB::string(run, "queue")?,
            "workflow",
            json!({ super::claims::IDLE_REPAIR: true }),
            false,
        )
        .await?;
        Self::query("UPDATE workflow_tasks SET repair_count=1 WHERE id=$1")
            .bind(&task_id)
            .execute(&mut **tx)
            .await?;
        tx.summary_changed(&run_id);
        Ok(Some(
            Self::query("SELECT * FROM workflow_tasks WHERE id=$1")
                .bind(&task_id)
                .fetch_one(&mut **tx)
                .await?,
        ))
    }

    /// Repair many replay-blocked runs (or wake waiting runs when `wake` is set)
    /// in one bounded request, applying single-run repair rules to each match
    /// (Server #2043).
    pub(crate) async fn bulk_repair_workflows(
        &self,
        body: Value,
        context: Value,
        codec: Arc<Semaphore>,
    ) -> Result<(StatusCode, Value)> {
        let request = BulkRepairRequest::from_body(&body)?;
        self.run_summaries_settled().await;
        let (matched, candidates) = self.bulk_repair_candidates(&request).await?;
        if request.dry_run {
            let runs: Vec<Value> = candidates
                .iter()
                .map(|candidate| {
                    json!({
                        "workflow_id": candidate.workflow_id,
                        "run_id": candidate.run_id,
                        "workflow_type": candidate.workflow_type,
                        "queue": candidate.queue,
                        "blocked_since": candidate.blocked_since.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
                        "outcome": "matched",
                        "command_id": null,
                        "reason": null,
                        "message": null,
                    })
                })
                .collect();
            let remaining = matched.saturating_sub(runs.len() as i64);
            return Ok((
                StatusCode::OK,
                json!({
                    "dry_run": true,
                    "wake": request.wake,
                    "limit": request.limit,
                    "matched": matched,
                    "processed": 0,
                    "repaired": 0,
                    "not_needed": 0,
                    "refused": 0,
                    "remaining": remaining,
                    "runs": runs,
                }),
            ));
        }

        let mut repaired: i64 = 0;
        let mut not_needed: i64 = 0;
        let mut refused: i64 = 0;
        let mut runs = Vec::with_capacity(candidates.len());
        let repair_body = json!({"wake": request.wake});
        for candidate in &candidates {
            let mut run_context = context.clone();
            if let Some(target) = run_context.get_mut("target").and_then(Value::as_object_mut) {
                target.insert("workflow_id".to_owned(), json!(candidate.workflow_id));
            }
            let blocked_since = candidate
                .blocked_since
                .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true));
            match self
                .repair_workflow(
                    &candidate.workflow_id,
                    Some(&candidate.run_id),
                    repair_body.clone(),
                    run_context,
                    codec.clone(),
                )
                .await
            {
                Ok((StatusCode::OK, response)) => {
                    let outcome = response["outcome"].as_str().unwrap_or("repair_not_needed");
                    if outcome == "repair_dispatched" {
                        repaired += 1;
                    } else {
                        not_needed += 1;
                    }
                    runs.push(json!({
                        "workflow_id": candidate.workflow_id,
                        "run_id": candidate.run_id,
                        "workflow_type": candidate.workflow_type,
                        "queue": candidate.queue,
                        "blocked_since": blocked_since,
                        "outcome": outcome,
                        "command_id": response["command_id"],
                        "reason": null,
                        "message": null,
                    }));
                }
                Ok((_, response)) => {
                    refused += 1;
                    runs.push(json!({
                        "workflow_id": candidate.workflow_id,
                        "run_id": candidate.run_id,
                        "workflow_type": candidate.workflow_type,
                        "queue": candidate.queue,
                        "blocked_since": blocked_since,
                        "outcome": "refused",
                        "command_id": response["command_id"],
                        "reason": response["reason"],
                        "message": response["message"],
                    }));
                }
                Err(error) if error.is_storage_unavailable() => return Err(error),
                Err(error) => {
                    refused += 1;
                    let (reason, message) = match &error {
                        RuntimeError::Refused { reason, .. } => (json!(reason), Value::Null),
                        RuntimeError::Protocol { response, .. } => {
                            (response["reason"].clone(), response["message"].clone())
                        }
                        _ => (json!(error.safe_reason()), Value::Null),
                    };
                    runs.push(json!({
                        "workflow_id": candidate.workflow_id,
                        "run_id": candidate.run_id,
                        "workflow_type": candidate.workflow_type,
                        "queue": candidate.queue,
                        "blocked_since": blocked_since,
                        "outcome": "refused",
                        "command_id": null,
                        "reason": reason,
                        "message": message,
                    }));
                }
            }
        }
        let processed = runs.len() as i64;
        let remaining = matched.saturating_sub(processed);
        Ok((
            StatusCode::OK,
            json!({
                "dry_run": false,
                "wake": request.wake,
                "limit": request.limit,
                "matched": matched,
                "processed": processed,
                "repaired": repaired,
                "not_needed": not_needed,
                "refused": refused,
                "remaining": remaining,
                "runs": runs,
            }),
        ))
    }

    async fn bulk_repair_candidates(
        &self,
        request: &BulkRepairRequest,
    ) -> Result<(i64, Vec<BulkRepairCandidate>)> {
        let mut tx = self.begin_read().await?;
        let mut binds: Vec<BulkBind> = Vec::new();
        let placeholder = |binds: &mut Vec<BulkBind>, value: BulkBind| -> String {
            binds.push(value);
            match DB::NAME {
                "MySQL" => "?".to_owned(),
                _ => format!("${}", binds.len()),
            }
        };
        let (count_sql, list_sql) = if request.wake {
            let p_ins_ns = placeholder(&mut binds, BulkBind::Text(self.namespace.to_string()));
            let p_run_ns = placeholder(&mut binds, BulkBind::Text(self.namespace.to_string()));
            let mut from_where = format!(
                "FROM workflow_instances i \
                 JOIN workflow_runs r ON r.id = i.current_run_id \
                 WHERE i.namespace = {p_ins_ns} AND r.namespace = {p_run_ns} \
                 AND ((r.status IN ('pending','running','waiting') AND EXISTS (\
                     SELECT 1 FROM workflow_tasks t \
                     WHERE t.workflow_run_id = r.id AND t.task_type = 'workflow' \
                     AND t.status = 'ready' AND t.blocked_since IS NOT NULL\
                 )) OR (r.status = 'waiting' AND NOT EXISTS (\
                     SELECT 1 FROM workflow_tasks t \
                     WHERE t.workflow_run_id = r.id AND t.task_type = 'workflow' \
                     AND t.status IN ('ready','leased')\
                 )))"
            );
            if let Some(workflow_type) = &request.workflow_type {
                let p = placeholder(&mut binds, BulkBind::Text(workflow_type.clone()));
                from_where.push_str(&format!(" AND r.workflow_type = {p}"));
            }
            if let Some(queue) = &request.queue {
                let p = placeholder(&mut binds, BulkBind::Text(queue.clone()));
                from_where.push_str(&format!(" AND r.queue = {p}"));
            }
            let count_sql = format!("SELECT COUNT(*) AS n {from_where}");
            let mut list_binds = binds.clone();
            let p_limit = placeholder(&mut list_binds, BulkBind::Int(request.limit));
            let list_sql = format!(
                "SELECT i.id AS workflow_id, r.id AS run_id, r.workflow_type, r.queue, \
                 (SELECT MIN(t.blocked_since) FROM workflow_tasks t \
                  WHERE t.workflow_run_id = r.id AND t.task_type = 'workflow' \
                  AND t.status = 'ready' AND t.blocked_since IS NOT NULL) AS blocked_since \
                 {from_where} ORDER BY r.updated_at ASC, r.id ASC LIMIT {p_limit}"
            );
            ((count_sql, binds), (list_sql, list_binds))
        } else {
            let p_ins_ns = placeholder(&mut binds, BulkBind::Text(self.namespace.to_string()));
            let p_run_ns = placeholder(&mut binds, BulkBind::Text(self.namespace.to_string()));
            let p_task_ns = placeholder(&mut binds, BulkBind::Text(self.namespace.to_string()));
            let mut from_where = format!(
                "FROM workflow_instances i \
                 JOIN workflow_runs r ON r.id = i.current_run_id \
                 JOIN workflow_tasks t ON t.workflow_run_id = r.id \
                 WHERE i.namespace = {p_ins_ns} AND r.namespace = {p_run_ns} \
                 AND r.status IN ('pending','running','waiting') \
                 AND t.namespace = {p_task_ns} AND t.task_type = 'workflow' \
                 AND t.status = 'ready' AND t.blocked_since IS NOT NULL"
            );
            if let Some(workflow_type) = &request.workflow_type {
                let p = placeholder(&mut binds, BulkBind::Text(workflow_type.clone()));
                from_where.push_str(&format!(" AND r.workflow_type = {p}"));
            }
            if let Some(queue) = &request.queue {
                let p = placeholder(&mut binds, BulkBind::Text(queue.clone()));
                from_where.push_str(&format!(" AND r.queue = {p}"));
            }
            if let Some(after) = request.blocked_after {
                let p = placeholder(&mut binds, BulkBind::Time(after));
                from_where.push_str(&format!(" AND t.blocked_since >= {p}"));
            }
            if let Some(before) = request.blocked_before {
                let p = placeholder(&mut binds, BulkBind::Time(before));
                from_where.push_str(&format!(" AND t.blocked_since <= {p}"));
            }
            let count_sql = format!("SELECT COUNT(DISTINCT r.id) AS n {from_where}");
            let mut list_binds = binds.clone();
            let p_limit = placeholder(&mut list_binds, BulkBind::Int(request.limit));
            let list_sql = format!(
                "SELECT i.id AS workflow_id, r.id AS run_id, r.workflow_type, r.queue, \
                 MIN(t.blocked_since) AS blocked_since \
                 {from_where} GROUP BY i.id, r.id, r.workflow_type, r.queue \
                 ORDER BY MIN(t.blocked_since) ASC, r.id ASC LIMIT {p_limit}"
            );
            ((count_sql, binds), (list_sql, list_binds))
        };

        let mut count_query = sqlx::query::<DB>(sqlx::AssertSqlSafe(count_sql.0));
        for bind in count_sql.1 {
            count_query = match bind {
                BulkBind::Text(value) => count_query.bind(value),
                BulkBind::Time(value) => count_query.bind(DB::bind_time(value)),
                BulkBind::Int(value) => count_query.bind(value),
            };
        }
        let count_row = count_query.fetch_one(&mut *tx).await?;
        let matched = DB::number(&count_row, "n")?;

        let mut list_query = sqlx::query::<DB>(sqlx::AssertSqlSafe(list_sql.0));
        for bind in list_sql.1 {
            list_query = match bind {
                BulkBind::Text(value) => list_query.bind(value),
                BulkBind::Time(value) => list_query.bind(DB::bind_time(value)),
                BulkBind::Int(value) => list_query.bind(value),
            };
        }
        let rows = list_query.fetch_all(&mut *tx).await?;
        tx.commit().await?;

        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            candidates.push(BulkRepairCandidate {
                workflow_id: DB::string(&row, "workflow_id")?,
                run_id: DB::string(&row, "run_id")?,
                workflow_type: DB::string(&row, "workflow_type")?,
                queue: DB::string(&row, "queue")?,
                blocked_since: DB::optional_instant(&row, "blocked_since")?,
            });
        }
        Ok((matched, candidates))
    }
}

#[derive(Clone)]
enum BulkBind {
    Text(String),
    Time(DateTime<Utc>),
    Int(i64),
}

struct BulkRepairCandidate {
    workflow_id: String,
    run_id: String,
    workflow_type: String,
    queue: String,
    blocked_since: Option<DateTime<Utc>>,
}

struct BulkRepairRequest {
    workflow_type: Option<String>,
    queue: Option<String>,
    blocked_after: Option<DateTime<Utc>>,
    blocked_before: Option<DateTime<Utc>>,
    wake: bool,
    dry_run: bool,
    limit: i64,
}

impl BulkRepairRequest {
    fn from_body(body: &Value) -> Result<Self> {
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request");
        let object = body.as_object().ok_or_else(invalid)?;
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "workflow_type"
                    | "queue"
                    | "task_queue"
                    | "blocked_after"
                    | "blocked_before"
                    | "wake"
                    | "dry_run"
                    | "limit"
            ) {
                return Err(invalid());
            }
        }
        let optional_string = |field: &str, max_len: usize| -> Result<Option<String>> {
            match object.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() || trimmed.chars().count() > max_len {
                        Err(invalid())
                    } else {
                        Ok(Some(trimmed.to_owned()))
                    }
                }
                Some(_) => Err(invalid()),
            }
        };
        let optional_bool = |field: &str| -> Result<bool> {
            match object.get(field) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(flag)) => Ok(*flag),
                Some(_) => Err(invalid()),
            }
        };
        let optional_time = |field: &str| -> Result<Option<DateTime<Utc>>> {
            match object.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => parse_time(text).map(Some).ok_or_else(invalid),
                Some(_) => Err(invalid()),
            }
        };
        let workflow_type = optional_string("workflow_type", 255)?;
        let queue_field = optional_string("queue", 128)?;
        let task_queue_field = optional_string("task_queue", 128)?;
        let queue = match (queue_field, task_queue_field) {
            (Some(a), Some(b)) if a != b => return Err(invalid()),
            (Some(a), _) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let blocked_after = optional_time("blocked_after")?;
        let blocked_before = optional_time("blocked_before")?;
        if let (Some(after), Some(before)) = (blocked_after, blocked_before)
            && after > before
        {
            return Err(invalid());
        }
        let wake = optional_bool("wake")?;
        if wake && (blocked_after.is_some() || blocked_before.is_some()) {
            return Err(invalid());
        }
        let dry_run = optional_bool("dry_run")?;
        let limit = match object.get("limit") {
            None | Some(Value::Null) => BULK_REPAIR_DEFAULT_LIMIT,
            Some(value) => value
                .as_i64()
                .filter(|limit| (1..=BULK_REPAIR_MAX_LIMIT).contains(limit))
                .ok_or_else(invalid)?,
        };
        Ok(Self {
            workflow_type,
            queue,
            blocked_after,
            blocked_before,
            wake,
            dry_run,
            limit,
        })
    }
}

/// An RFC 3339 instant in a history payload.
fn parse_time(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at).ok().map(|at| at.with_timezone(&Utc))
}

/// What one accepted repair records.
struct Repair<'a, Row> {
    liveness: Option<&'a str>,
    wait_kind: Option<&'a str>,
    payload: &'a str,
    task: Option<&'a Row>,
    target: Option<TargetedRetry<'a>>,
}

#[derive(Clone, Copy)]
struct TargetedRetry<'a> {
    task_id: &'a str,
    request_id: &'a str,
    run_id: Option<&'a str>,
}

impl<'a> TargetedRetry<'a> {
    fn from_body(body: &'a Value, run_id: Option<&'a str>) -> Result<Option<Self>> {
        let Some(value) = body.get("retry_task_id").filter(|value| !value.is_null()) else {
            return Ok(None);
        };
        let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request");
        let task_id = value.as_str().filter(|id| ulid::Ulid::from_string(id).is_ok()).ok_or_else(invalid)?;
        let request_id = command_intent::caller_key(body).filter(|id| !id.trim().is_empty()).ok_or_else(invalid)?;
        Ok(Some(Self { task_id, request_id, run_id }))
    }

    fn scope(self) -> &'static str {
        if self.run_id.is_some() { "run" } else { "instance" }
    }

    fn intent(self, context: &Value) -> String {
        use crate::codec::Value as Payload;
        let text = |value: &Value| value.as_str().map_or(Payload::Null, |text| Payload::String(text.to_owned()));
        command_intent::digest("repair", "workflow-task-fault-backoff", &[
            Payload::String(self.task_id.to_owned()),
            text(&context["principal"]["type"]),
            text(&context["principal"]["id"]),
            text(&context["auth"]["principal"]["tenant"]),
        ], self.run_id)
    }
}
