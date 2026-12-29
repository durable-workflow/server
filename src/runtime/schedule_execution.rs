//! Schedule controls and firing as published PHP's `ScheduleManager` does
//! them, with each admission committed atomically with its original run.
use super::schedule_storage::{iso8601, occurrence as occurrence_text};
use super::schedule_dispatch_summary::{Kind, Outcome, Summary, MAX_BYTES};
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    refuse, schedules,
    store::{Store, now},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The result of one trigger evaluation (`ScheduleTriggerResult`).
pub(crate) enum Trigger {
    Triggered { workflow: String, run: String },
    Buffered,
    BufferFull,
    Skipped(String),
}

/// What the locked evaluation decided before any start.
enum Decision {
    Start { policy: String },
    /// Terminate the latest run first (`terminate_other`).
    Terminate { workflow: String },
    Done(Trigger),
}

const BUFFER_FULL: &str = "Previous workflow is still running and buffer is at capacity.";

/// Why a waiting start of `cancel_other` never happened: only the start for the
/// latest time waits.
const REPLACED: &str = "replaced_by_later_start";

fn overlap_reason(policy: &str) -> String {
    format!("Schedule overlap: {policy} policy applied.")
}

fn occurrence_at(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text).ok().map(|time| time.with_timezone(&Utc))
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> Option<i64>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// Read only bounded scalar authority while holding the transition lock.
    /// SQL NULL proves an empty buffer; other legacy array contents are not
    /// parsed here. Only the operation already owning that array supplies a count.
    async fn dispatch_authority(tx: &mut Transaction<'_, DB>, key: &str) -> Result<(Summary, Option<u64>)> {
        let sql = if DB::NAME == "SQLite" {
            "SELECT CASE WHEN length(CAST(dispatch_summary AS BLOB))<=4096 THEN dispatch_summary ELSE NULL END AS dispatch_summary,CASE WHEN buffered_actions IS NULL THEN 1 ELSE 0 END AS buffer_empty FROM workflow_schedules WHERE id=$1"
        } else {
            "SELECT CASE WHEN OCTET_LENGTH(dispatch_summary)<=4096 THEN dispatch_summary ELSE NULL END AS dispatch_summary,CASE WHEN buffered_actions IS NULL THEN 1 ELSE 0 END AS buffer_empty FROM workflow_schedules WHERE id=$1"
        };
        let row = Self::query(sql).bind(key).fetch_one(&mut **tx).await?;
        let raw = DB::optional_string(&row, "dispatch_summary").ok().flatten();
        let summary = Summary::read(raw.as_deref());
        let count = if DB::number(&row, "buffer_empty")? == 1 { Some(0) } else { summary.count() };
        Ok((summary, count))
    }

    async fn record_dispatch(tx: &mut Transaction<'_, DB>, key: &str, outcome: Outcome, count: Option<u64>) -> Result<()> {
        let count = match count { Some(count) => Some(count), None => Self::dispatch_authority(tx, key).await?.1 };
        Self::query("UPDATE workflow_schedules SET dispatch_summary=$1 WHERE id=$2")
            .bind(Summary::recorded(outcome, count).encoded()).bind(key).execute(&mut **tx).await?;
        Ok(())
    }

    async fn update_dispatch_count(tx: &mut Transaction<'_, DB>, key: &str, count: u64) -> Result<()> {
        let (summary, _) = Self::dispatch_authority(tx, key).await?;
        Self::query("UPDATE workflow_schedules SET dispatch_summary=$1 WHERE id=$2")
            .bind(summary.with_count(count).encoded()).bind(key).execute(&mut **tx).await?;
        Ok(())
    }

    /// Pause, resume or delete a live schedule.
    pub(crate) async fn edit_schedule(
        &self,
        schedule: &str,
        operation: &str,
        note: Option<String>,
        context: Value,
    ) -> Result<Value> {
        let mut tx = self.begin().await?;
        let row = self.schedule_row(&mut tx, schedule, false).await?;
        let key = DB::string(&row, "id")?;
        let changed = now();
        let outcome = match operation {
            "pause" => {
                Self::pause_in(&mut tx, &key, note.as_deref(), &context).await?;
                "paused"
            }
            "resume" => {
                if DB::string(&row, "status")? != "paused" {
                    // PHP raises an unhandled LogicException (500) here.
                    return Err(RuntimeError::Protocol {
                        status: StatusCode::CONFLICT,
                        response: json!({"message":format!("Schedule [{schedule}] is not paused."),
                            "reason":"schedule_not_paused","schedule_id":schedule}),
                    });
                }
                let next = schedules::next_fire(
                    &DB::optional_document_row(&row, "spec")?.unwrap_or(Value::Null),
                    DB::number(&row, "jitter_seconds")?,
                    changed,
                )?;
                Self::set_next(&mut tx, &key, next).await?;
                Self::query("UPDATE workflow_schedules SET status='active',paused_at=NULL,updated_at=$1 WHERE id=$2")
                    .bind(DB::bind_time(changed)).bind(&key).execute(&mut *tx).await?;
                Self::append_schedule(&mut tx, &key, "ScheduleResumed",
                    json!({"next_fire_at":next.map(iso8601)}), Some(&context), None, None).await?;
                if let Some(note) = &note {
                    Self::query("UPDATE workflow_schedules SET note=$1 WHERE id=$2")
                        .bind(note.as_str()).bind(&key).execute(&mut *tx).await?;
                }
                "resumed"
            }
            "delete" => {
                Self::query("UPDATE workflow_schedules SET status='deleted',deleted_at=$1,next_fire_at=NULL,buffered_actions=NULL,updated_at=$2 WHERE id=$3")
                    .bind(DB::bind_time(changed)).bind(DB::bind_time(changed)).bind(&key).execute(&mut *tx).await?;
                Self::update_dispatch_count(&mut tx, &key, 0).await?;
                Self::append_schedule(&mut tx, &key, "ScheduleDeleted",
                    json!({"reason":"deleted","deleted_at":iso8601(changed)}), Some(&context), None, None).await?;
                "deleted"
            }
            _ => return Err(refuse(StatusCode::NOT_FOUND, "schedule_operation_not_found")),
        };
        tx.commit().await?;
        Ok(json!({"schedule_id":schedule,"outcome":outcome}))
    }

    async fn set_next(tx: &mut Transaction<'_, DB>, key: &str, next: Option<DateTime<Utc>>) -> Result<()> {
        match next {
            Some(next) => Self::query("UPDATE workflow_schedules SET next_fire_at=$1 WHERE id=$2")
                .bind(DB::bind_time(next))
                .bind(key)
                .execute(&mut **tx)
                .await?,
            None => Self::query("UPDATE workflow_schedules SET next_fire_at=NULL WHERE id=$1")
                .bind(key)
                .execute(&mut **tx)
                .await?,
        };
        Ok(())
    }

    async fn recompute_next(tx: &mut Transaction<'_, DB>, row: &DB::Row) -> Result<()> {
        let next = schedules::next_fire(
            &DB::optional_document_row(row, "spec")?.unwrap_or(Value::Null),
            DB::number(row, "jitter_seconds")?,
            now(),
        )?;
        Self::set_next(tx, &DB::string(row, "id")?, next).await
    }

    /// `ScheduleController::trigger`: one manual evaluation, optionally with
    /// another overlap policy.
    pub(crate) async fn trigger_schedule(
        &self,
        schedule: &str,
        overlap: Option<String>,
        context: Value,
    ) -> Result<Value> {
        let key = {
            let mut tx = self.begin().await?;
            let row = self.schedule_row(&mut tx, schedule, false).await?;
            DB::string(&row, "id")?
        };
        let result = match self
            .trigger_detailed(&key, overlap.as_deref(), Some(&context), None, "scheduled")
            .await
        {
            Ok(result) => result,
            Err(error) if error.is_storage_unavailable() => return Err(error),
            // PHP answers any other failure with this 500 body.
            Err(error) => {
                return Err(RuntimeError::Protocol {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    response: json!({"schedule_id":schedule,"outcome":"trigger_failed","reason":error.safe_reason()}),
                });
            }
        };
        let response = match result {
            Trigger::Triggered { workflow, run } => json!({"schedule_id":schedule,"outcome":"triggered",
                "workflow_id":workflow,"run_id":run}),
            Trigger::Buffered => {
                let row = Self::query("SELECT buffered_actions FROM workflow_schedules WHERE id=$1")
                    .bind(&key)
                    .fetch_one(&self.pool)
                    .await?;
                let depth = DB::optional_document_row(&row, "buffered_actions")?
                    .and_then(|items| items.as_array().map(Vec::len))
                    .unwrap_or(0);
                json!({"schedule_id":schedule,"outcome":"buffered","buffer_depth":depth})
            }
            Trigger::BufferFull => json!({"schedule_id":schedule,"outcome":"buffer_full","reason":BUFFER_FULL}),
            Trigger::Skipped(reason) => json!({"schedule_id":schedule,"outcome":"skipped","reason":reason}),
        };
        self.wake.notify_waiters();
        Ok(response)
    }

    async fn begin_schedule_tx<'c>(&self, connection: Option<&'c mut DB::Connection>) -> Result<Transaction<'c, DB>> {
        match connection {
            Some(connection) => {
                let queued = self.queue_transition().await?;
                self.begin_on(connection, queued).await
            }
            None => self.begin().await,
        }
    }

    /// `ScheduleManager::triggerDetailed` on the schedule row `key`.
    pub(super) async fn trigger_detailed(
        &self,
        key: &str,
        overlap: Option<&str>,
        context: Option<&Value>,
        occurrence: Option<DateTime<Utc>>,
        outcome: &str,
    ) -> Result<Trigger> {
        self.trigger_detailed_on(None, key, overlap, context, occurrence, outcome).await
    }

    async fn trigger_detailed_on(
        &self,
        mut connection: Option<&mut DB::Connection>,
        key: &str,
        overlap: Option<&str>,
        context: Option<&Value>,
        occurrence: Option<DateTime<Utc>>,
        outcome: &str,
    ) -> Result<Trigger> {
        let mut closed = false;
        loop {
            let mut tx = self.begin_schedule_tx(connection.as_deref_mut()).await?;
            let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1")
                .bind(key)
                .fetch_one(&mut *tx)
                .await?;
            let store = self.in_namespace(DB::optional_string(&row, "namespace")?.as_deref().unwrap_or("default"));
            match store
                .decide(&mut tx, &row, overlap, context, occurrence, closed, outcome == "backfilled")
                .await?
            {
                Decision::Done(result) => {
                    tx.commit().await?;
                    self.wake.notify_waiters();
                    return Ok(result);
                }
                Decision::Terminate { workflow } => {
                    // PHP closes the other run best-effort before starting.
                    drop(tx);
                    let reason = overlap_reason("terminate_other");
                    let blob = super::cooperative::encode_command_now(json!({"reason": reason}))?;
                    if let Ok(mut tx) = store.begin_schedule_tx(connection.as_deref_mut()).await
                        && let Ok(answer) = store
                            .close_workflow_in(&mut tx, super::cancellation::TerminalCommand::Terminate, &workflow, None, Some(reason), Some(blob), None)
                            .await
                        && tx.commit().await.is_ok()
                        && answer.0 == StatusCode::OK
                    {
                        self.wake.notify_waiters();
                    }
                    closed = true;
                }
                Decision::Start { policy } => {
                    let result = store
                        .start_scheduled(&mut tx, &row, occurrence, outcome, &policy, context, None)
                        .await;
                    match result {
                        Ok(result) => {
                            tx.commit().await?;
                            return Ok(result);
                        }
                        Err(RuntimeError::Refused { reason, .. }) => {
                            // The start was refused: PHP's
                            // WorkflowExecutionUnavailableException path.
                            drop(tx);
                            let mut tx = self.begin_schedule_tx(connection.as_deref_mut()).await?;
                            let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1")
                                .bind(key)
                                .fetch_one(&mut *tx)
                                .await?;
                            Self::record_skip(&mut tx, &row, reason, context, None).await?;
                            Self::recompute_next(&mut tx, &row).await?;
                            tx.commit().await?;
                            return Ok(Trigger::Skipped(reason.to_owned()));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }

    /// The checks of `triggerDetailed` before a start, on the locked row.
    async fn decide(
        &self,
        tx: &mut Transaction<'_, DB>,
        row: &DB::Row,
        overlap: Option<&str>,
        context: Option<&Value>,
        occurrence: Option<DateTime<Utc>>,
        closed: bool,
        backfill: bool,
    ) -> Result<Decision> {
        let skip = |reason: &str| Decision::Done(Trigger::Skipped(reason.to_owned()));
        // triggerForBackfill has no stale check: its occurrences are past.
        if let Some(occurrence) = occurrence.filter(|_| !backfill) {
            let next = DB::optional_instant(row, "next_fire_at")?;
            if next.is_none_or(|next| occurrence_key(next) != occurrence_key(occurrence)) {
                // PHP records a stale_occurrence skip here. Native nodes all
                // evaluate due schedules, so the occurrence another node just
                // handled is left without a spurious skip record.
                return Ok(skip("stale_occurrence"));
            }
        }
        if DB::string(row, "status")? != "active" {
            Self::record_skip(tx, row, "status_not_triggerable", context, None).await?;
            return Ok(skip("status_not_triggerable"));
        }
        if DB::optional_number(row, "remaining_actions")?.is_some_and(|remaining| remaining <= 0) {
            Self::record_skip(tx, row, "remaining_actions_exhausted", context, None).await?;
            return Ok(skip("remaining_actions_exhausted"));
        }
        if let Some(occurrence) = occurrence
            && self.has_fired(tx, row, occurrence).await?
        {
            self.skip_fired(tx, row, occurrence, context, None).await?;
            return Ok(skip("already_fired_occurrence"));
        }
        let stored = DB::string(row, "overlap_policy")?;
        let policy = overlap
            .or(Some(stored.as_str()))
            .filter(|policy| schedules::OVERLAP_POLICIES.contains(policy))
            .unwrap_or("skip")
            .to_owned();
        let mut running = self.running_workflow(tx, row).await?;
        let cancels = policy == "cancel_other";
        if cancels && let Some(workflow) = &running {
            // The other run may clean up, so this start waits until it has
            // closed: the two never run side by side. A run that refuses the
            // request goes on, and the start waits for its end as well.
            let asked = self.request_cancellation_in(tx, workflow, None, Some(overlap_reason(&policy)),
                super::cooperative::DEFAULT_CLEANUP_SECONDS, Arc::new(Semaphore::new(1)), Some(super::service_calls::cancellation::control_plane_context()), None).await;
            match asked {
                Ok(_) => running = self.running_workflow(tx, row).await?,
                Err(RuntimeError::Refused { status, .. }) if status.is_client_error() => {}
                Err(RuntimeError::Protocol { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        if (cancels || policy.starts_with("buffer_")) && running.is_some() {
            let buffered = DB::optional_document_row(row, "buffered_actions")?
                .and_then(|items| items.as_array().cloned())
                .unwrap_or_default();
            if policy == "buffer_one" && !buffered.is_empty() {
                Self::record_skip(tx, row, "buffer_full", context, Some(buffered.len() as u64)).await?;
                Self::recompute_next(tx, row).await?;
                return Ok(Decision::Done(Trigger::BufferFull));
            }
            let mut action = json!({"buffered_at":iso8601(now())});
            if let Some(occurrence) = occurrence {
                action["occurrence_time"] = json!(occurrence_text(occurrence));
            }
            let mut buffered = buffered;
            if cancels {
                // Only the start for the latest time waits.
                let later = |waiting: &Value| action["occurrence_time"].as_str().zip(waiting["occurrence_time"].as_str())
                    .is_some_and(|(this, waiting)| occurrence_at(waiting) > occurrence_at(this));
                if buffered.iter().any(later) {
                    Self::record_skip(tx, row, REPLACED, context, Some(buffered.len() as u64)).await?;
                    Self::recompute_next(tx, row).await?;
                    return Ok(skip(REPLACED));
                }
                for _ in buffered.drain(..) {
                    Self::record_skip(tx, row, REPLACED, context, Some(0)).await?;
                }
            }
            buffered.push(action);
            Self::query("UPDATE workflow_schedules SET buffered_actions=$1,updated_at=$2 WHERE id=$3")
                .bind(DB::document(&json!(buffered))).bind(DB::bind_time(now())).bind(DB::string(row, "id")?)
                .execute(&mut **tx).await?;
            Self::record_dispatch(tx, &DB::string(row, "id")?, Outcome::new(Kind::Buffered, now(), None, None, None), Some(buffered.len() as u64)).await?;
            Self::recompute_next(tx, row).await?;
            return Ok(Decision::Done(Trigger::Buffered));
        }
        let allowed = policy == "allow_all"
            || running.is_none()
            || policy == "terminate_other";
        if !allowed {
            let reason = format!("overlap_policy_{policy}");
            Self::record_skip(tx, row, &reason, context, None).await?;
            Self::recompute_next(tx, row).await?;
            return Ok(Decision::Done(Trigger::Skipped(reason)));
        }
        if !closed
            && policy == "terminate_other"
            && let Some(workflow) = DB::optional_string(row, "latest_workflow_instance_id")?
        {
            return Ok(Decision::Terminate { workflow });
        }
        Ok(Decision::Start { policy })
    }

    /// `ScheduleManager::startRun` through the server's remote starter.
    async fn start_scheduled(
        &self,
        tx: &mut Transaction<'_, DB>,
        row: &DB::Row,
        occurrence: Option<DateTime<Utc>>,
        outcome: &str,
        policy: &str,
        context: Option<&Value>,
        buffer_count: Option<u64>,
    ) -> Result<Trigger> {
        let key = DB::string(row, "id")?;
        let schedule = DB::string(row, "schedule_id")?;
        let stored_policy = DB::string(row, "overlap_policy")?;
        let spec = DB::optional_document_row(row, "spec")?.unwrap_or(Value::Null);
        let action = DB::optional_document_row(row, "action")?.map(super::previous_release::schedule_action).unwrap_or(Value::Null);
        // An occurrence's run is named for it (Server #599); a manual trigger
        // has no occurrence and keeps a generated id.
        let instance_id = occurrence.map(|occurrence| Self::occurrence_instance_id(row, occurrence)).transpose()?;
        let mut start = json!({"workflow_type":action["workflow_type"],
            "task_queue":action["task_queue"].as_str().filter(|queue| !queue.trim().is_empty()).map(str::trim).unwrap_or("default"),
            "input":action.get("input").filter(|input| !input.is_null()).cloned().unwrap_or_else(empty_arguments)});
        for field in ["execution_timeout_seconds", "run_timeout_seconds"] {
            if let Some(seconds) = action.get(field).filter(|value| !value.is_null()) {
                start[field] = seconds.clone();
            }
        }
        let memo = match DB::optional_document_row(row, "memo")?.filter(|memo| !memo.is_null()) {
            Some(memo) => super::memos::initial(memo)?,
            None => Default::default(),
        };
        // Server #1978: the run starts with the schedule's search attributes,
        // checked against the registry as it is now. A refusal fails this
        // fire as any other start refusal does.
        let attributes = match DB::optional_document_row(row, "search_attributes")? {
            Some(attributes) => Self::validate_start_search_attributes(tx, self.namespace.as_ref(), &attributes).await?,
            None => None,
        };
        let started = Self::start_in(tx, &start, &self.namespace, super::store::StartMetadata {
            memo: Some(&memo), search_attributes: attributes.as_ref(), instance_id: instance_id.as_deref(), labels: None,
        }, None, None, self.worker_stale_after_seconds).await?;
        let workflow = started["workflow_id"].as_str().unwrap_or_default().to_owned();
        let run = started["run_id"].as_str().unwrap_or_default().to_owned();
        let fires = DB::number(row, "fires_count")?;
        let trigger_number = fires
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "schedule_fire_count_exhausted"))?;
        // recordScheduleTriggered: the run's own schedule marker.
        let mut marker = json!({"schedule_id":schedule,"schedule_ulid":key,"overlap_policy":stored_policy,
            "trigger_number":trigger_number});
        if let Some(cron) = spec["cron_expressions"]
            .as_array()
            .and_then(|items| items.first())
        {
            marker["cron_expression"] = json!(match cron {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            });
        }
        if let Some(zone) = spec.get("timezone").filter(|zone| !zone.is_null()) {
            marker["timezone"] = zone.clone();
        }
        let mut audit = json!({"workflow_instance_id":workflow,"workflow_run_id":run,"outcome":outcome,
            "effective_overlap_policy":policy,"trigger_number":trigger_number});
        if let Some(occurrence) = occurrence {
            marker["occurrence_time"] = json!(occurrence_text(occurrence));
            audit["occurrence_time"] = marker["occurrence_time"].clone();
        }
        Self::append(tx, &run, "ScheduleTriggered", marker, None, None).await?;
        Self::append_schedule(tx, &key, "ScheduleTriggered", audit, context, Some(&workflow), Some(&run))
            .await?;
        // recordFire: the ten most recent actions and the next occurrence.
        let fired = now();
        let mut recent_action = json!({"workflow_id":workflow,"run_id":run,"outcome":outcome,"fired_at":iso8601(fired)});
        if let Some(occurrence) = occurrence {
            recent_action["occurrence_time"] = json!(occurrence_text(occurrence));
            let lag = (fired - occurrence).num_microseconds().unwrap_or(0) as f64 / 1000.0;
            recent_action["fire_lag_ms"] = json!((lag.round() as i64).max(0));
        }
        let recent = recent_actions::<DB>(row, recent_action)?;
        // A start for another time, or for none, leaves one that is already due
        // to the pass that handles it (Server #2200).
        let due = DB::optional_instant(row, "next_fire_at")?.filter(|due| {
            *due <= fired && occurrence.is_none_or(|occurrence| occurrence_key(occurrence) != occurrence_key(*due))
        });
        let next = match due {
            Some(due) => Some(due),
            None => schedules::next_fire(&spec, DB::number(row, "jitter_seconds")?, fired)?,
        };
        let remaining = DB::optional_number(row, "remaining_actions")?.map(|remaining| (remaining - 1).max(0));
        Self::query("UPDATE workflow_schedules SET fires_count=$1,last_fired_at=$2,latest_workflow_instance_id=$3,recent_actions=$4,remaining_actions=$5,updated_at=$6 WHERE id=$7")
            .bind(trigger_number).bind(DB::bind_time(fired)).bind(workflow.as_str()).bind(DB::document(&recent))
            .bind(remaining).bind(DB::bind_time(fired)).bind(&key).execute(&mut **tx).await?;
        Self::set_next(tx, &key, next).await?;
        if remaining.is_some_and(|remaining| remaining <= 0) {
            Self::query("UPDATE workflow_schedules SET status='deleted',deleted_at=$1,next_fire_at=NULL,buffered_actions=NULL WHERE id=$2")
                .bind(DB::bind_time(fired)).bind(&key).execute(&mut **tx).await?;
            Self::append_schedule(
                tx,
                &key,
                "ScheduleDeleted",
                json!({"reason":"max_runs_exhausted","deleted_at":iso8601(fired)}),
                context,
                None,
                None,
            )
            .await?;
        }
        let count = if remaining.is_some_and(|remaining| remaining <= 0) { Some(0) } else { buffer_count };
        Self::record_dispatch(tx, &key, Outcome::new(Kind::Started, fired, None, Some(&workflow), Some(&run)), count).await?;
        Ok(Trigger::Triggered { workflow, run })
    }

    /// `recordSkip`.
    async fn record_skip(
        tx: &mut Transaction<'_, DB>,
        row: &DB::Row,
        reason: &str,
        context: Option<&Value>,
        buffer_count: Option<u64>,
    ) -> Result<()> {
        let changed = now();
        let key = DB::string(row, "id")?;
        let current = Self::query("SELECT skipped_trigger_count FROM workflow_schedules WHERE id=$1")
            .bind(&key)
            .fetch_one(&mut **tx)
            .await?;
        let skipped = DB::number(&current, "skipped_trigger_count")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "schedule_skip_count_exhausted"))?;
        Self::query("UPDATE workflow_schedules SET skipped_trigger_count=$1,last_skip_reason=$2,last_skipped_at=$3,updated_at=$4 WHERE id=$5")
            .bind(skipped).bind(reason).bind(DB::bind_time(changed)).bind(DB::bind_time(changed)).bind(&key).execute(&mut **tx).await?;
        Self::record_dispatch(tx, &key, Outcome::new(Kind::Skipped, changed, Some(reason), None, None), buffer_count).await?;
        Self::append_schedule(
            tx,
            &key,
            "ScheduleTriggerSkipped",
            json!({"reason":reason,"skipped_trigger_count":skipped,"last_skipped_at":iso8601(changed)}),
            context,
            None,
            None,
        )
        .await
    }

    /// `recordFailure`, committed on its own after a failed evaluation.
    pub(super) async fn record_failure(&self, key: &str, reason: &str) -> Result<()> {
        self.record_failure_on(None, key, reason).await
    }

    async fn record_failure_on(&self, connection: Option<&mut DB::Connection>, key: &str, reason: &str) -> Result<()> {
        let mut tx = self.begin_schedule_tx(connection).await?;
        let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1")
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
        let failed = now();
        let recent = recent_actions::<DB>(
            &row,
            json!({"outcome":"failed","reason":reason,"fired_at":iso8601(failed)}),
        )?;
        let failures = DB::number(&row, "failures_count")?.saturating_add(1);
        Self::query("UPDATE workflow_schedules SET recent_actions=$1,failures_count=$2,last_fired_at=$3,updated_at=$4 WHERE id=$5")
            .bind(DB::document(&recent)).bind(failures).bind(DB::bind_time(failed)).bind(DB::bind_time(failed)).bind(key)
            .execute(&mut *tx).await?;
        Self::record_dispatch(&mut tx, key, Outcome::new(Kind::Failed, failed, Some(reason), None, None), None).await?;
        // A spec PHP cannot evaluate keeps its stored occurrence.
        if let Ok(next) = schedules::next_fire(
            &DB::optional_document_row(&row, "spec")?.unwrap_or(Value::Null),
            DB::number(&row, "jitter_seconds")?,
            failed,
        ) {
            Self::set_next(&mut tx, key, next).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// [`schedule_instance_id`] for a schedule row; a row without a
    /// namespace hashes the empty string, as embedded mode does.
    fn occurrence_instance_id(row: &DB::Row, occurrence: DateTime<Utc>) -> Result<String> {
        let namespace = DB::optional_string(row, "namespace")?;
        let schedule = DB::string(row, "schedule_id")?;
        Ok(schedule_instance_id(namespace.as_deref().unwrap_or(""), &schedule, occurrence))
    }

    /// `hasFiredOccurrence`, including history written without the key, or
    /// the occurrence's deterministic run already exists (Server #599): a
    /// repeated fire of one occurrence, even by a schedule recreated under
    /// the same id, resolves to its one run instead of starting another.
    async fn has_fired(
        &self,
        tx: &mut Transaction<'_, DB>,
        row: &DB::Row,
        occurrence: DateTime<Utc>,
    ) -> Result<bool> {
        let instance = Self::occurrence_instance_id(row, occurrence)?;
        if Self::query("SELECT id FROM workflow_instances WHERE id=$1")
            .bind(instance.as_str()).fetch_optional(&mut **tx).await?.is_some()
        {
            return Ok(true);
        }
        let key = DB::string(row, "id")?;
        let wanted = occurrence_key(occurrence);
        let found = Self::query("SELECT id FROM workflow_schedule_history_events WHERE workflow_schedule_id=$1 AND event_type='ScheduleTriggered' AND occurrence_at_utc=$2 LIMIT 1")
            .bind(&key).bind(wanted.as_str()).fetch_optional(&mut **tx).await?;
        if found.is_some() {
            return Ok(true);
        }
        let legacy = Self::query("SELECT payload FROM workflow_schedule_history_events WHERE workflow_schedule_id=$1 AND event_type='ScheduleTriggered' AND occurrence_at_utc IS NULL")
            .bind(&key).fetch_all(&mut **tx).await?;
        for event in legacy {
            let payload = DB::optional_document_row(&event, "payload")?.unwrap_or(Value::Null);
            if payload["occurrence_time"]
                .as_str()
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .is_some_and(|time| occurrence_key(time.with_timezone(&Utc)) == wanted)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `skipFiredOccurrence`.
    async fn skip_fired(
        &self,
        tx: &mut Transaction<'_, DB>,
        row: &DB::Row,
        occurrence: DateTime<Utc>,
        context: Option<&Value>,
        buffer_count: Option<u64>,
    ) -> Result<()> {
        Self::record_skip(tx, row, "already_fired_occurrence", context, buffer_count).await?;
        if DB::optional_instant(row, "next_fire_at")?
            .is_some_and(|next| occurrence_key(next) == occurrence_key(occurrence))
            && now().timestamp() >= occurrence.timestamp()
        {
            Self::recompute_next(tx, row).await?;
        }
        Ok(())
    }

    /// `runningRunExists`: the latest generated workflow's current run, if
    /// it is still open.
    async fn running_workflow(&self, tx: &mut Transaction<'_, DB>, row: &DB::Row) -> Result<Option<String>> {
        let Some(latest) = DB::optional_string(row, "latest_workflow_instance_id")? else {
            return Ok(None);
        };
        let run = Self::query("SELECT r.status FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1")
            .bind(latest.as_str()).fetch_optional(&mut **tx).await?;
        let open = run
            .as_ref()
            .map(|run| DB::string(run, "status"))
            .transpose()?
            .is_some_and(|status| matches!(status.as_str(), "pending" | "running" | "waiting"));
        Ok(open.then_some(latest))
    }

    /// `ScheduleManager::tick`: drain buffered actions whose run finished,
    /// then evaluate due schedules, in every namespace.
    pub(crate) async fn fire_due_schedules(&self) -> Result<()> {
        self.fire_due_schedules_batch().await.map(|_| ())
    }

    /// One cluster-serialized schedule pass (Server #2040). Returns `true`
    /// when a full batch made progress so the maintenance loop can continue
    /// immediately without waiting 250 ms.
    pub(crate) async fn fire_due_schedules_batch(&self) -> Result<bool> {
        // Fast idle probe without taking any lock on quiet ticks.
        let has_buffered = Self::query("SELECT id FROM workflow_schedules WHERE status='active' AND buffered_actions IS NOT NULL ORDER BY updated_at,id LIMIT 1")
            .fetch_optional(&self.pool).await?.is_some();
        let has_due = has_buffered
            || Self::query("SELECT id FROM workflow_schedules WHERE status='active' AND next_fire_at IS NOT NULL AND next_fire_at<=$1 ORDER BY next_fire_at,id LIMIT 1")
                .bind(DB::bind_time(now())).fetch_optional(&self.pool).await?.is_some();
        if !has_due {
            return Ok(false);
        }
        let mut connection = self.pool.acquire().await?;
        let Some(guard) = DB::try_acquire_schedule_pass(&mut connection).await? else {
            return Ok(false);
        };
        let result = self.run_schedule_pass_on(&mut connection).await;
        if DB::release_schedule_pass(&mut connection, guard).await.is_err() {
            let _ = connection.close().await;
        }
        result
    }

    async fn run_schedule_pass_on(&self, connection: &mut DB::Connection) -> Result<bool> {
        let mut progressed = false;
        let buffered = Self::query("SELECT id FROM workflow_schedules WHERE status='active' AND buffered_actions IS NOT NULL ORDER BY updated_at,id LIMIT 100")
            .fetch_all(&mut *connection).await?;
        let full_buffered = buffered.len() == 100;
        for candidate in buffered {
            let key = DB::string(&candidate, "id")?;
            match self.drain_one_on(&mut *connection, &key).await {
                Ok(drained) => progressed |= drained,
                Err(error) => {
                    self.settle_failed_admission_on(Some(&mut *connection), &key, error).await?;
                    progressed = true;
                }
            }
        }
        let due = Self::query("SELECT id,next_fire_at FROM workflow_schedules WHERE status='active' AND next_fire_at IS NOT NULL AND next_fire_at<=$1 ORDER BY next_fire_at,id LIMIT 100")
            .bind(DB::bind_time(now())).fetch_all(&mut *connection).await?;
        let full_due = due.len() == 100;
        for candidate in due {
            let key = DB::string(&candidate, "id")?;
            let occurrence = DB::optional_instant(&candidate, "next_fire_at")?;
            match self
                .trigger_detailed_on(Some(&mut *connection), &key, None, None, occurrence, "scheduled")
                .await
            {
                Ok(trigger) => {
                    if !matches!(&trigger, Trigger::Skipped(reason) if reason == "stale_occurrence") {
                        progressed = true;
                    }
                    self.wake.notify_waiters();
                }
                Err(error) => {
                    self.settle_failed_admission_on(Some(&mut *connection), &key, error).await?;
                    progressed = true;
                }
            }
        }
        Ok(progressed && (full_buffered || full_due))
    }

    #[cfg(test)]
    async fn settle_failed_admission(&self, key: &str, error: RuntimeError) -> Result<()> {
        self.settle_failed_admission_on(None, key, error).await
    }

    /// One schedule's failed admission in a maintenance tick, as PHP's
    /// `recordStartFailure` settles it (#955). A transient storage failure
    /// (lock pressure or an unavailable backend) keeps the stored occurrence
    /// and fails the tick, which retries it from durable state. Any other
    /// failure is recorded, which moves the schedule to its next occurrence,
    /// and the batch goes on. One schedule that always fails can then stop
    /// neither the other schedules, the repair pass nor readiness.
    async fn settle_failed_admission_on(&self, connection: Option<&mut DB::Connection>, key: &str, error: RuntimeError) -> Result<()> {
        if super::storage_faults::transient_reason(&error).is_some() {
            return Err(error);
        }
        // Database/IO/JSON text can carry stored payloads. The schedule's
        // visible actions get the HTTP surface's bounded reason, and the log
        // gets only the bounded driver diagnostic.
        let reason = error.safe_reason();
        // If that can't be recorded either, the occurrence is retried and the
        // batch goes on. Only a storage failure ends the tick.
        self.failed_rows
            .settle(
                "schedules",
                &super::background_rows::Due { id: key.to_owned(), run_id: None },
                self.record_failure_on(connection, key, &reason).await,
            )
            .map(|_| ())
    }

    #[cfg(test)]
    async fn drain_one(&self, key: &str) -> Result<()> {
        let mut connection = self.pool.acquire().await?;
        self.drain_one_on(&mut connection, key).await.map(|_| ())
    }

    /// One buffered action of the tick's first phase. Returns `true` when it
    /// drained or settled an action, `false` when the workflow is still running.
    async fn drain_one_on(&self, connection: &mut DB::Connection, key: &str) -> Result<bool> {
        let mut tx = self.begin_schedule_tx(Some(&mut *connection)).await?;
        let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1")
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
        let store = self.in_namespace(DB::optional_string(&row, "namespace")?.as_deref().unwrap_or("default"));
        let mut buffered = DB::optional_document_row(&row, "buffered_actions")?
            .and_then(|items| items.as_array().cloned())
            .unwrap_or_default();
        if buffered.is_empty() || store.running_workflow(&mut tx, &row).await?.is_some() {
            return Ok(false);
        }
        let action = buffered.remove(0);
        let rest = (!buffered.is_empty()).then(|| DB::document(&json!(buffered)));
        Self::query("UPDATE workflow_schedules SET buffered_actions=$1,updated_at=$2 WHERE id=$3")
            .bind(rest).bind(DB::bind_time(now())).bind(key).execute(&mut *tx).await?;
        Self::update_dispatch_count(&mut tx, key, buffered.len() as u64).await?;
        let occurrence = action["occurrence_time"].as_str().and_then(occurrence_at);
        if let Some(occurrence) = occurrence
            && store.has_fired(&mut tx, &row, occurrence).await?
        {
            store.skip_fired(&mut tx, &row, occurrence, None, Some(buffered.len() as u64)).await?;
            tx.commit().await?;
            return Ok(true);
        }
        if DB::string(&row, "status")? != "active" {
            drop(tx);
            let mut tx = self.begin_schedule_tx(Some(&mut *connection)).await?;
            let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1").bind(key).fetch_one(&mut *tx).await?;
            Self::record_skip(&mut tx, &row, "schedule_not_triggerable", None, None).await?;
            tx.commit().await?;
            return Ok(true);
        }
        let policy = DB::string(&row, "overlap_policy")?;
        match store
            .start_scheduled(&mut tx, &row, occurrence, "drained", &policy, None, Some(buffered.len() as u64))
            .await
        {
            Ok(_) => {
                tx.commit().await?;
                self.wake.notify_waiters();
                Ok(true)
            }
            Err(RuntimeError::Refused { reason, .. }) => {
                // The drained action is kept: PHP rolls the drain back too.
                drop(tx);
                let mut tx = self.begin_schedule_tx(Some(&mut *connection)).await?;
                let row = Self::query("SELECT * FROM workflow_schedules WHERE id=$1").bind(key).fetch_one(&mut *tx).await?;
                Self::record_skip(&mut tx, &row, reason, None, None).await?;
                tx.commit().await?;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> Option<i64>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// The same actual writer/rollback controls on each supported driver.
    pub(super) async fn qualify_schedule_dispatch_summary(&self) {
        let definition = schedules::definition(&json!({"schedule_id":"dispatch-summary",
            "spec":{"intervals":[{"every":"PT1H"}],"timezone":"UTC"},
            "action":{"workflow_type":"echo","task_queue":"dispatch-summary"},
            "overlap_policy":"buffer_all"})).unwrap();
        self.create_schedule(definition, json!({}), json!({})).await.unwrap();
        let initial = self.describe_schedule("dispatch-summary").await.unwrap();
        assert_eq!(initial["dispatch_summary"], json!({"version":1,"state":"never","last_outcome":null,"buffered_actions_count":0}));
        let key_row = Self::query("SELECT id FROM workflow_schedules WHERE schedule_id='dispatch-summary' AND namespace=$1")
            .bind(self.namespace.as_ref()).fetch_one(&self.pool).await.unwrap();
        let key = DB::string(&key_row, "id").unwrap();

        let started = self.trigger_schedule("dispatch-summary", None, json!({})).await.unwrap();
        let first = self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"].clone();
        assert_eq!(first["state"], "known");
        assert_eq!(first["last_outcome"]["outcome"], "started");
        assert_eq!(first["last_outcome"]["workflow_instance_id"], started["workflow_id"]);
        assert_eq!(first["last_outcome"]["workflow_run_id"], started["run_id"]);
        for depth in 1..=2 {
            self.trigger_schedule("dispatch-summary", None, json!({})).await.unwrap();
            let summary = self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"].clone();
            assert_eq!(summary["last_outcome"]["outcome"], "buffered");
            assert_eq!(summary["buffered_actions_count"], depth);
        }
        // The full-buffer decision already owns the complete array, including
        // on a legacy row. Its new skip can establish current count authority.
        Self::query("UPDATE workflow_schedules SET dispatch_summary=NULL,overlap_policy='buffer_one' WHERE id=$1")
            .bind(&key).execute(&self.pool).await.unwrap();
        let full = self.trigger_schedule("dispatch-summary", None, json!({})).await.unwrap();
        assert_eq!(full["outcome"], "buffer_full");
        let before_failure = self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"].clone();
        assert_eq!(before_failure["state"], "known");
        assert_eq!(before_failure["last_outcome"]["outcome"], "skipped");
        assert_eq!(before_failure["last_outcome"]["reason"], "buffer_full");
        assert_eq!(before_failure["buffered_actions_count"], 2);
        // Execution failure changes the current-run projection, not dispatch.
        Self::query("UPDATE workflow_runs SET status='failed' WHERE id=$1")
            .bind(started["run_id"].as_str().unwrap()).execute(&self.pool).await.unwrap();
        let page = self.list_schedules(None, "fixture-secret").await.unwrap();
        let row = page["schedules"].as_array().unwrap().iter().find(|row| row["schedule_id"]=="dispatch-summary").unwrap();
        assert_eq!(row["dispatch_summary"], before_failure);
        assert_eq!(row["current_run"]["status"], "failed");

        // A refused start rolls back the removal, then records its skip from
        // fresh locked authority. The malformed envelope is test-owned state.
        let bad_action = json!({"workflow_type":"echo","task_queue":"dispatch-summary","input":{"codec":"unsupported","blob":"fixture"}});
        Self::query("UPDATE workflow_schedules SET action=$1 WHERE id=$2")
            .bind(DB::document(&bad_action)).bind(&key).execute(&self.pool).await.unwrap();
        self.drain_one(&key).await.unwrap();
        let refused = self.describe_schedule("dispatch-summary").await.unwrap();
        assert_eq!(refused["info"]["buffered_actions"].as_array().unwrap().len(), 2);
        assert_eq!(refused["dispatch_summary"]["buffered_actions_count"], 2);
        assert_eq!(refused["dispatch_summary"]["last_outcome"]["outcome"], "skipped");
        assert_eq!(refused["dispatch_summary"]["last_outcome"]["reason"], "unsupported_payload_codec");
        assert_ne!(refused["dispatch_summary"]["last_outcome"]["id"], before_failure["last_outcome"]["id"]);

        Self::query("UPDATE workflow_schedules SET action=$1 WHERE id=$2")
            .bind(DB::document(&json!({"workflow_type":"echo","task_queue":"dispatch-summary"}))).bind(&key).execute(&self.pool).await.unwrap();
        self.drain_one(&key).await.unwrap();
        let drained = self.describe_schedule("dispatch-summary").await.unwrap();
        assert_eq!(drained["dispatch_summary"]["buffered_actions_count"], 1);
        assert_eq!(drained["dispatch_summary"]["last_outcome"]["outcome"], "started");

        let mut tx = self.begin().await.unwrap();
        let row = self.schedule_row(&mut tx, "dispatch-summary", false).await.unwrap();
        Self::record_skip(&mut tx, &row, "uncommitted", None, None).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"], drained["dispatch_summary"]);

        // An oversized new reason revokes old authority, while the original
        // failure and its complete text remain in the existing detail history.
        let oversized = "x".repeat(65);
        self.record_failure(&key, &oversized).await.unwrap();
        let failure = self.describe_schedule("dispatch-summary").await.unwrap();
        assert_eq!(failure["dispatch_summary"]["state"], "unavailable");
        assert_eq!(failure["info"]["recent_actions"].as_array().unwrap().last().unwrap()["reason"], oversized);
        // Legacy non-NULL buffers do not become a fabricated zero count.
        Self::query("UPDATE workflow_schedules SET dispatch_summary=NULL WHERE id=$1").bind(&key).execute(&self.pool).await.unwrap();
        self.record_failure(&key, "legacy").await.unwrap();
        assert_eq!(self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"]["state"], "unavailable");
        Self::query("UPDATE workflow_schedules SET buffered_actions=NULL WHERE id=$1").bind(&key).execute(&self.pool).await.unwrap();
        self.record_failure(&key, " ").await.unwrap();
        let failure = self.describe_schedule("dispatch-summary").await.unwrap();
        assert_eq!(failure["dispatch_summary"]["last_outcome"]["reason"], " ");
        assert_eq!(failure["dispatch_summary"]["buffered_actions_count"], 0);
        // Count-only clearing preserves every outcome field, including time.
        let mut tx = self.begin().await.unwrap();
        Self::update_dispatch_count(&mut tx, &key, 0).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(self.describe_schedule("dispatch-summary").await.unwrap()["dispatch_summary"], failure["dispatch_summary"]);

        for raw in ["null".to_owned(), "{}".to_owned(), "x".repeat(MAX_BYTES+1)] {
            Self::query("UPDATE workflow_schedules SET dispatch_summary=$1 WHERE id=$2").bind(raw).bind(&key).execute(&self.pool).await.unwrap();
            let page = self.list_schedules(None, "fixture-secret").await.unwrap();
            let row = page["schedules"].as_array().unwrap().iter().find(|row| row["schedule_id"]=="dispatch-summary").unwrap();
            assert_eq!(row["dispatch_summary"]["state"], "unavailable");
        }
    }
}

/// The workflow instance id of a schedule occurrence's run, as embedded
/// mode's `PhpClassScheduleStarter::instanceId` (Workflow 2.29.0) names it
/// for a scheduled, backfilled or drained occurrence (Server #599):
///
///   schedule.ns:{sha256(namespace), 32 hex}:{byte length}:{schedule_id}:backfill:{unix seconds}
///
/// Instance ids are global but schedule ids are unique per namespace, so
/// the namespace digest keeps two namespaces' schedules apart. When the id
/// would be over the 191-character instance bound or use a character
/// outside `[A-Za-z0-9._:-]`, the schedule id is replaced by
/// `h:{sha256(schedule_id)}`; `h` cannot be a length.
pub(super) fn schedule_instance_id(namespace: &str, schedule_id: &str, occurrence: DateTime<Utc>) -> String {
    use sha2::{Digest, Sha256};
    let hex = |text: &str| Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let prefix = format!("schedule.ns:{}:", &hex(namespace)[..32]);
    let suffix = format!("backfill:{}", occurrence.timestamp());
    let named = format!("{prefix}{}:{schedule_id}:{suffix}", schedule_id.len());
    let valid = named.len() <= 191 && named.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte));
    if valid { named } else { format!("{prefix}h:{}:{suffix}", hex(schedule_id)) }
}

/// `utcOccurrenceKey`.
fn occurrence_key(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

/// The empty argument list, as PHP serializes `[]`.
fn empty_arguments() -> Value {
    let blob = crate::codec::ValueCodec::new()
        .and_then(|codec| codec.encode(&crate::codec::Value::Array(vec![])))
        .unwrap_or_default();
    json!({"codec":"avro","blob":blob})
}

/// The recent-actions ring with one more action, keeping the last ten.
fn recent_actions<DB: Backend>(row: &DB::Row, action: Value) -> Result<Value>
where
    usize: ColumnIndex<DB::Row>,
{
    let mut actions = DB::optional_document_row(row, "recent_actions")?
        .and_then(|items| items.as_array().cloned())
        .unwrap_or_default();
    actions.push(action);
    let skip = actions.len().saturating_sub(10);
    Ok(json!(actions.split_off(skip)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{Value as Payload, ValueCodec};

    /// Server #599: the vectors Workflow 2.29.0's
    /// `PhpClassScheduleStarter::instanceId` computes for these inputs.
    #[test]
    fn occurrence_instance_ids_match_embedded_mode() {
        let at = DateTime::parse_from_rfc3339("2026-11-18T09:00:00Z").unwrap().with_timezone(&Utc);
        let named = |hash: &str, schedule: &str| format!("schedule.ns:{hash}:{}:{schedule}:backfill:1794992400", schedule.len());
        let hashed = |hash: &str, digest: &str| format!("schedule.ns:{hash}:h:{digest}:backfill:1794992400");
        let default = "37a8eec1ce19687d132fe29051dca629";
        for (namespace, schedule, expected) in [
            ("default", "nightly".to_owned(), named(default, "nightly")),
            // Namespaces keep equal schedule ids apart; no namespace hashes "".
            ("billing", "nightly".to_owned(), named("0c95c7ece1ce1a9750275ef1c6d7ad6b", "nightly")),
            ("", "nightly".to_owned(), named("e3b0c44298fc1c149afbf4c8996fb924", "nightly")),
            // Outside the instance id alphabet, or over 191 characters.
            ("default", "nightly report".to_owned(),
                hashed(default, "1425b8cd4af8d2ad2482d097c0cfaf75db28d2be35fbc4320a9d88de5e292271")),
            ("default", "s".repeat(122), named(default, &"s".repeat(122))),
            ("default", "s".repeat(123),
                hashed(default, "fbf3d521e095b355be5cdea6259ad695304e399e869f381485c005d0739c4ff9")),
            ("default", "é".to_owned(),
                hashed(default, "4a99557e4033c3539de2eb65472017cad5f9557f7a0625a09f1c3f6e2ba69c4c")),
        ] {
            let id = schedule_instance_id(namespace, &schedule, at);
            assert_eq!(id, expected, "{namespace} {schedule}");
            assert!(id.len() <= 191, "{id}");
        }
        // Each occurrence second has its own id.
        assert_ne!(schedule_instance_id("default", "nightly", at), schedule_instance_id("default", "nightly", at + chrono::Duration::seconds(1)));
    }

    /// A one-run interval schedule whose stored occurrence is already due.
    async fn due_schedule(store: &Store<sqlx::Sqlite>, schedule: &str, overdue_seconds: i64) -> DateTime<Utc> {
        let input = ValueCodec::new()
            .unwrap()
            .encode(&Payload::Array(vec![Payload::Long(9007199254740993)]))
            .unwrap();
        let definition = schedules::definition(&json!({"schedule_id":schedule,
            "spec":{"intervals":[{"every":"PT2S"}],"timezone":"UTC"},
            "action":{"workflow_type":"echo","task_queue":"test","input":{"codec":"avro","blob":input},
                "execution_timeout_seconds":3600,"run_timeout_seconds":600},
            "overlap_policy":"skip","jitter_seconds":0,"max_runs":1}))
        .unwrap();
        store
            .create_schedule(definition, json!({"test":"original creation"}), json!({}))
            .await
            .unwrap();
        make_due(store, schedule, overdue_seconds).await
    }

    /// Makes the schedule's stored occurrence due and returns it, in whole
    /// seconds as the schedule description reports it.
    async fn make_due(store: &Store<sqlx::Sqlite>, schedule: &str, overdue_seconds: i64) -> DateTime<Utc> {
        let occurrence = DateTime::from_timestamp(now().timestamp() - overdue_seconds, 0).unwrap();
        sqlx::query("UPDATE workflow_schedules SET next_fire_at=? WHERE schedule_id=?")
            .bind(occurrence.format("%Y-%m-%d %H:%M:%S%.6f").to_string())
            .bind(schedule)
            .execute(&store.pool)
            .await
            .unwrap();
        occurrence
    }

    async fn count(store: &Store<sqlx::Sqlite>, table: &str) -> i64 {
        // Compiled test-only table names, never request input.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&store.pool)
            .await
            .unwrap()
    }

    fn instant(value: &Value) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value.as_str().unwrap())
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn sqlite_store(file: &std::path::Path) -> Store<sqlx::Sqlite> {
        Store::<sqlx::Sqlite>::new(super::super::sqlite::open(file.to_str().unwrap()).await.unwrap())
    }

    /// The schedule's id, how often each time was started, and the times that wait.
    async fn starts(store: &Store<sqlx::Sqlite>, schedule: &str) -> (String, std::collections::BTreeMap<String, i64>, Vec<String>) {
        let (key, waiting): (String, Option<String>) = sqlx::query_as("SELECT id,buffered_actions FROM workflow_schedules WHERE schedule_id=?")
            .bind(schedule).fetch_one(&store.pool).await.unwrap();
        let events: Vec<String> = sqlx::query_scalar("SELECT payload FROM workflow_schedule_history_events WHERE workflow_schedule_id=? AND event_type='ScheduleTriggered'")
            .bind(&key).fetch_all(&store.pool).await.unwrap();
        let mut started = std::collections::BTreeMap::new();
        for event in events {
            let event: Value = serde_json::from_str(&event).unwrap();
            *started.entry(event["occurrence_time"].as_str().unwrap_or("by hand").to_owned()).or_default() += 1;
        }
        let waiting: Vec<Value> = waiting.map(|items| serde_json::from_str(&items).unwrap()).unwrap_or_default();
        (key, started, waiting.iter().map(|item| item["occurrence_time"].as_str().unwrap().to_owned()).collect())
    }

    /// Ends the run that the schedule started last.
    async fn end_run(store: &Store<sqlx::Sqlite>, schedule: &str) {
        let run: String = sqlx::query_scalar("SELECT latest_workflow_instance_id FROM workflow_schedules WHERE schedule_id=?")
            .bind(schedule).fetch_one(&store.pool).await.unwrap();
        // It may have ended already.
        let _ = store.close_workflow(super::super::cancellation::TerminalCommand::Terminate, &run, None, None, None, None).await;
    }

    // A waiting start that is made up for, or a manual one, doesn't use up a
    // time that is already due but not handled yet (Server #2200). The due one
    // starts exactly once, also when the Server restarts in between.
    async fn a_start_for_another_time_leaves_a_due_one(policy: &str) {
        for restart in [false, true] {
            let case = format!("{policy}, restart {restart}");
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("due.sqlite");
            let mut store = sqlite_store(&file).await;
            let definition = schedules::definition(&json!({"schedule_id":policy,"spec":{"intervals":[{"every":"P1D"}]},
                "action":{"workflow_type":"echo","task_queue":"test"},"overlap_policy":policy})).unwrap();
            store.create_schedule(definition, json!({}), json!({})).await.unwrap();
            let first = make_due(&store, policy, 90).await;
            store.fire_due_schedules().await.unwrap();

            // The second start waits for the first run.
            let second = make_due(&store, policy, 60).await;
            if policy == "cancel_other" {
                // Only a run that a worker has taken stays open for its cleanup;
                // here the start is put where it waits then.
                sqlx::query("UPDATE workflow_schedules SET buffered_actions=? WHERE schedule_id=?")
                    .bind(json!([{"buffered_at":iso8601(now()),"occurrence_time":occurrence_text(second)}]).to_string())
                    .bind(policy).execute(&store.pool).await.unwrap();
            } else {
                store.fire_due_schedules().await.unwrap();
            }
            let (key, started, waiting) = starts(&store, policy).await;
            assert_eq!((started.len(), waiting), (1, vec![occurrence_text(second)]), "{case}: the second start waits");

            // The first run ends when the third start is due already.
            end_run(&store, policy).await;
            let third = make_due(&store, policy, 30).await;
            if restart {
                store.drain_one(&key).await.unwrap();
                store.close().await;
                store = sqlite_store(&file).await;
            }
            store.fire_due_schedules().await.unwrap();
            let (_, started, waiting) = starts(&store, policy).await;
            assert_eq!(started[&occurrence_text(second)], 1, "{case}: the waiting start was made up for");
            if policy == "cancel_other" {
                assert_eq!((started[&occurrence_text(third)], waiting.len()), (1, 0), "{case}: the due start replaces it");
            } else {
                assert_eq!(waiting, [occurrence_text(third)], "{case}: the due start waits now");
            }
            if policy == "buffer_one" {
                make_due(&store, policy, 20).await;
                store.fire_due_schedules().await.unwrap();
                assert_eq!(starts(&store, policy).await.2, [occurrence_text(third)], "{case}: only one start waits");
            }

            // Every time has started exactly once, however often the pass runs.
            for _ in 0..3 {
                end_run(&store, policy).await;
                store.fire_due_schedules().await.unwrap();
            }
            let expected = [first, second, third].map(|time| (occurrence_text(time), 1));
            let (_, started, waiting) = starts(&store, policy).await;
            assert_eq!((started, waiting.len()), (expected.into(), 0), "{case}");

            // A start by hand leaves a due one as well.
            let fourth = make_due(&store, policy, 10).await;
            store.trigger_detailed(&key, Some("allow_all"), None, None, "scheduled").await.unwrap();
            for _ in 0..3 {
                store.fire_due_schedules().await.unwrap();
                end_run(&store, policy).await;
            }
            let (_, started, _) = starts(&store, policy).await;
            assert_eq!((started["by hand"], started.get(&occurrence_text(fourth))), (1, Some(&1)), "{case}: {started:?}");
            store.close().await;
        }
    }

    #[tokio::test]
    async fn buffer_all_keeps_a_due_start_when_a_waiting_one_is_made_up_for() {
        a_start_for_another_time_leaves_a_due_one("buffer_all").await;
    }

    #[tokio::test]
    async fn buffer_one_keeps_a_due_start_when_a_waiting_one_is_made_up_for() {
        a_start_for_another_time_leaves_a_due_one("buffer_one").await;
    }

    #[tokio::test]
    async fn cancel_other_keeps_a_due_start_when_a_waiting_one_is_made_up_for() {
        a_start_for_another_time_leaves_a_due_one("cancel_other").await;
    }

    #[tokio::test]
    async fn dispatch_summary_writer_and_rollback_controls() {
        let directory = tempfile::tempdir().unwrap();
        let store = sqlite_store(&directory.path().join("dispatch.sqlite")).await;
        store.qualify_schedule_dispatch_summary().await;
        store.close().await;
    }

    #[tokio::test]
    async fn failed_due_admission_rolls_back_start_keeps_quota_and_records_the_failure() {
        let directory = tempfile::tempdir().unwrap();
        let store = sqlite_store(&directory.path().join("schedule.sqlite")).await;
        due_schedule(&store, "atomic-occurrence", 4).await;
        // A database failure that is not transient: the trigger aborts the
        // admission's audit row (SQLITE_CONSTRAINT_TRIGGER).
        sqlx::query("CREATE TRIGGER reject_schedule_audit BEFORE INSERT ON workflow_schedule_history_events WHEN NEW.event_type='ScheduleTriggered' BEGIN SELECT RAISE(ABORT,'injected schedule audit failure: secret payload'); END")
            .execute(&store.pool).await.unwrap();
        let failed_at = now();
        store.fire_due_schedules().await.unwrap();
        for table in [
            "workflow_instances",
            "workflow_runs",
            "workflow_tasks",
            "workflow_commands",
            "workflow_history_events",
        ] {
            assert_eq!(count(&store, table).await, 0, "partial {table} survived failed schedule admission");
        }
        let after = store.describe_schedule("atomic-occurrence").await.unwrap();
        assert_eq!(after["fires_count"], 0);
        assert_eq!(after["remaining_actions"], 1, "the rolled-back start kept its quota");
        assert_eq!(after["status"], "active");
        assert_eq!(after["failures_count"], 1);
        let recent = after["info"]["recent_actions"].as_array().unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0]["outcome"], "failed");
        // The database's text, which can carry payloads, stays out of view.
        assert_eq!(recent[0]["reason"], "storage_unavailable");
        assert!(!after.to_string().contains("secret payload"));
        // As PHP's recordFailure: the schedule moves to its next occurrence.
        assert!(instant(&after["next_fire_at"]) > failed_at);
        let history = store.schedule_history("atomic-occurrence", 0, 100).await.unwrap();
        assert_eq!(history["events"].as_array().unwrap().len(), 1);
        sqlx::query("DROP TRIGGER reject_schedule_audit")
            .execute(&store.pool)
            .await
            .unwrap();
        // The kept quota starts exactly one run at the next due occurrence.
        let next = make_due(&store, "atomic-occurrence", 1).await;
        store.fire_due_schedules().await.unwrap();
        make_due(&store, "atomic-occurrence", 1).await;
        store.fire_due_schedules().await.unwrap();
        let history = store.schedule_history("atomic-occurrence", 0, 100).await.unwrap();
        assert_eq!(history["events"].as_array().unwrap().len(), 3);
        assert_eq!(history["events"][1]["payload"]["occurrence_time"], occurrence_text(next));
        assert_eq!(history["events"][2]["payload"]["reason"], "max_runs_exhausted");
        assert_eq!(count(&store, "workflow_runs").await, 1);
        store.close().await;
    }

    #[tokio::test]
    async fn a_schedule_that_always_fails_does_not_stop_the_rest_of_the_batch() {
        // #955: the failing schedule is first in due order on every tick.
        let directory = tempfile::tempdir().unwrap();
        let store = sqlite_store(&directory.path().join("schedule.sqlite")).await;
        due_schedule(&store, "always-fails", 60).await;
        due_schedule(&store, "healthy", 30).await;
        let broken: String =
            sqlx::query_scalar("SELECT id FROM workflow_schedules WHERE schedule_id='always-fails'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        // The id is a generated ULID, never request input.
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TRIGGER reject_one_schedule BEFORE INSERT ON workflow_schedule_history_events WHEN NEW.event_type='ScheduleTriggered' AND NEW.workflow_schedule_id='{broken}' BEGIN SELECT RAISE(ABORT,'injected'); END")))
            .execute(&store.pool).await.unwrap();
        for _ in 0..3 {
            store.fire_due_schedules().await.unwrap();
            make_due(&store, "always-fails", 60).await;
        }
        // Its one allowed run ends it, so its row is read directly.
        let (fires, failures): (i64, i64) = sqlx::query_as(
            "SELECT fires_count,failures_count FROM workflow_schedules WHERE schedule_id='healthy'",
        )
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(fires, 1, "the later schedule fired despite the failing one");
        assert_eq!(failures, 0);
        let failing = store.describe_schedule("always-fails").await.unwrap();
        assert_eq!(failing["fires_count"], 0);
        assert_eq!(failing["failures_count"], 3, "each tick recorded the failure and went on");
        assert_eq!(failing["remaining_actions"], 1);
        assert_eq!(count(&store, "workflow_runs").await, 1);
        store.close().await;
    }

    #[tokio::test]
    async fn backend_unavailability_keeps_the_occurrence_without_recording() {
        let directory = tempfile::tempdir().unwrap();
        let store = sqlite_store(&directory.path().join("schedule.sqlite")).await;
        let occurrence = due_schedule(&store, "outage", 4).await;
        let key: String = sqlx::query_scalar("SELECT id FROM workflow_schedules WHERE schedule_id='outage'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        // A backend-wide outage observed by one admission, settled while the
        // database is reachable again: it must still not be recorded as this
        // schedule's failure or consume the occurrence.
        for error in [sqlx::Error::PoolTimedOut, sqlx::Error::PoolClosed] {
            let error = RuntimeError::from(error);
            assert_eq!(
                super::super::storage_faults::transient_reason(&error),
                Some("backend_unavailable")
            );
            assert!(store.settle_failed_admission(&key, error).await.is_err());
        }
        let after = store.describe_schedule("outage").await.unwrap();
        assert_eq!(after["failures_count"], 0, "an outage is retried, not recorded");
        assert_eq!(after["info"]["recent_actions"], json!([]));
        assert_eq!(instant(&after["next_fire_at"]), occurrence, "the original occurrence is kept");
        store.close().await;
    }

    #[tokio::test]
    async fn lock_pressure_keeps_the_occurrence_and_fails_the_tick_without_recording() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("schedule.sqlite");
        let store = sqlite_store(&file).await;
        let occurrence = due_schedule(&store, "locked", 4).await;
        store.close().await;
        // The same database with a short busy wait, while another writer
        // holds SQLite's single write lock: SQLITE_BUSY.
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&file)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_millis(50));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options.clone())
            .await
            .unwrap();
        let store = Store::<sqlx::Sqlite>::new(pool);
        let mut holder = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(&options)
            .await
            .unwrap();
        sqlx::query("BEGIN IMMEDIATE").execute(&mut holder).await.unwrap();
        let error = store.fire_due_schedules().await.unwrap_err();
        assert_eq!(
            super::super::storage_faults::transient_reason(&error),
            Some("backend_lock_pressure")
        );
        sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
        let after = store.describe_schedule("locked").await.unwrap();
        assert_eq!(after["failures_count"], 0, "lock pressure is retried, not recorded");
        assert_eq!(after["info"]["recent_actions"], json!([]));
        assert_eq!(instant(&after["next_fire_at"]), occurrence, "the original occurrence is kept");
        // The same real BUSY error, settled once the lock is free again: the
        // transient rule, not the held lock, is what keeps it unrecorded.
        sqlx::query("BEGIN IMMEDIATE").execute(&mut holder).await.unwrap();
        let busy = RuntimeError::from(
            sqlx::query("UPDATE workflow_schedules SET updated_at=updated_at")
                .execute(&store.pool)
                .await
                .unwrap_err(),
        );
        sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
        let key: String = sqlx::query_scalar("SELECT id FROM workflow_schedules WHERE schedule_id='locked'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert!(store.settle_failed_admission(&key, busy).await.is_err());
        let after = store.describe_schedule("locked").await.unwrap();
        assert_eq!(after["failures_count"], 0);
        assert_eq!(instant(&after["next_fire_at"]), occurrence);
        // The next tick admits that same occurrence.
        store.fire_due_schedules().await.unwrap();
        let history = store.schedule_history("locked", 0, 100).await.unwrap();
        assert_eq!(history["events"][1]["payload"]["occurrence_time"], occurrence_text(occurrence));
        store.close().await;
    }
}
