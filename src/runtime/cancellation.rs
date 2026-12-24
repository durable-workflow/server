//! Immediate cancellation or termination of root runs and immediate
//! cancellation of direct child runs. Propagation trees and broader
//! propagation dependencies remain refused until their fixtures qualify.
use super::transaction::Transaction;
use super::{
    Result, RuntimeError,
    backend::Backend,
    children::ChildResolution,
    refuse,
    store::{Store, id, now},
};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// `cancellation_reason` of an activity its run's own close cancelled
/// (Core `ClosingRunOpenWork::CANCELLATION_REASON`, Server #1193). Such a
/// cancellation never decides a selection, a parallel group or an outcome:
/// the workflow had already moved past the operation when it closed.
pub(super) const CLOSED_RUN_CANCELLATION: &str = "run_closed";

// Frozen PHP HTTP runs Laravel TrimStrings before cancellation validation.
// Pin its reviewed character set rather than a changing Unicode whitespace
// predicate. Internal characters and the embedded API's reasons stay intact.
pub(super) fn normalize_http_reason(reason: &str) -> &str {
    super::validation::trimmed(reason)
}

/// The two immediate terminal commands. Published PHP runs both through one
/// implementation; they differ only in the identity they record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TerminalCommand {
    Cancel,
    Terminate,
}

impl TerminalCommand {
    pub(super) fn command_type(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Terminate => "terminate",
        }
    }

    /// The outcome, run status, closed reason, failure category and
    /// propagation kind, which PHP records as one word.
    pub(super) fn closed(self) -> &'static str {
        match self {
            Self::Cancel => "cancelled",
            Self::Terminate => "terminated",
        }
    }

    fn events(self) -> (&'static str, &'static str) {
        match self {
            Self::Cancel => ("CancelRequested", "WorkflowCancelled"),
            Self::Terminate => ("TerminateRequested", "WorkflowTerminated"),
        }
    }

    fn failure_type(self) -> &'static str {
        match self {
            Self::Cancel => super::failure_commands::WORKFLOW_CANCELLED,
            Self::Terminate => super::failure_commands::WORKFLOW_TERMINATED,
        }
    }

    pub(super) fn propagation_unavailable(self) -> &'static str {
        match self {
            Self::Cancel => "cancellation_propagation_not_available",
            Self::Terminate => "termination_propagation_not_available",
        }
    }
}

/// What a closed run says: how it ended, and the reason the caller gave.
pub(super) fn closed_message(closed_as: &str, reason: Option<&str>) -> Result<String> {
    let message = match reason {
        Some(reason) => format!("Workflow {closed_as}: {reason}"),
        None => format!("Workflow {closed_as}."),
    };
    // Corrected PHP stores the entire diagnostic as one JSON string
    // literal when NUL would truncate or invalidate a SQL text value.
    // Keep the original reason in history and ordinary messages unchanged.
    Ok(if message.contains('\0') { serde_json::to_string(&message)? } else { message })
}

pub(super) async fn prepare_reason(
    body: &Value,
    semaphore: Arc<Semaphore>,
) -> Result<(Option<String>, Option<String>)> {
    // Laravel validates only its rules' fields and ignores the rest, such
    // as a client's `request_id` or identity fields a gateway adds.
    let reason = match body.get("reason").filter(|v| !v.is_null()) {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .map(normalize_http_reason)
                .filter(|s| s.chars().count() <= 1000)
                .ok_or_else(|| {
                    refuse(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_cancellation_reason",
                    )
                })?
                .to_owned(),
        ),
    }
    .filter(|s| !s.is_empty());
    let Some(value) = reason.clone() else {
        return Ok((None, None));
    };
    let permit = semaphore.acquire_owned().await.map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "cancellation_codec_unavailable",
        )
    })?;
    let blob = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        use crate::codec::{Value as Datum, ValueCodec};
        ValueCodec::new()
            .and_then(|codec| {
                codec.encode(&Datum::Map(std::collections::BTreeMap::from([(
                    "reason".into(),
                    Datum::String(value),
                )])))
            })
            .map_err(|_| {
                refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_cancellation_reason",
                )
            })
    })
    .await
    .map_err(|_| {
        refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "cancellation_codec_unavailable",
        )
    })??;
    Ok((reason, Some(blob)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reviewed_reasons() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/Fixtures/Normalization/cancellation-reasons.json"
        ))
        .unwrap()
    }

    #[test]
    fn cancellation_boundary_trim_matches_the_frozen_php_character_set() {
        let expected: std::collections::BTreeSet<_> = reviewed_reasons()["trimmed_codepoints"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| u32::from_str_radix(&point.as_str().unwrap()[2..], 16).unwrap())
            .collect();
        for point in 0..=0x10ffff {
            if let Some(ch) = char::from_u32(point) {
                assert_eq!(
                    normalize_http_reason(&ch.to_string()).is_empty(),
                    expected.contains(&point),
                    "U+{point:04X}"
                );
            }
        }
    }

    #[tokio::test]
    async fn cancellation_reason_normalizes_before_nullable_unicode_length_validation() {
        let semaphore = Arc::new(Semaphore::new(1));
        for case in reviewed_reasons()["cases"].as_array().unwrap() {
            let (reason, blob) =
                prepare_reason(&json!({"reason":case["input"]}), semaphore.clone())
                    .await
                    .unwrap();
            assert_eq!(json!(reason), case["expected"]);
            assert_eq!(blob.is_some(), reason.is_some());
        }
        assert_eq!(
            prepare_reason(&json!({}), semaphore.clone()).await.unwrap(),
            (None, None)
        );
        let valid = format!("\u{a0}{}\u{200b}", "λ".repeat(1000));
        assert_eq!(
            prepare_reason(&json!({"reason":valid}), semaphore.clone())
                .await
                .unwrap()
                .0
                .unwrap(),
            "λ".repeat(1000)
        );
        for invalid in [json!("λ".repeat(1001)), json!(1), json!([])] {
            assert!(
                prepare_reason(&json!({"reason":invalid}), semaphore.clone())
                    .await
                    .is_err()
            );
        }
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
    pub(crate) async fn close_workflow(
        &self,
        command: TerminalCommand,
        workflow_id: &str,
        selected_run: Option<&str>,
        reason: Option<String>,
        blob: Option<String>,
        context: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut tx = self.begin().await?;
        let answer = self.close_workflow_in(&mut tx, command, workflow_id, selected_run, reason, blob, context).await?;
        tx.commit().await?;
        if answer.0 == StatusCode::OK {
            self.wake.notify_waiters();
        }
        Ok(answer)
    }

    /// [`close_workflow`](Self::close_workflow) in the caller's transaction,
    /// in this store's namespace. A service call whose cancellation
    /// propagates cancels its linked workflow this way (Server #1746).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn close_workflow_in(
        &self,
        tx: &mut Transaction<'_, DB>,
        command: TerminalCommand,
        workflow_id: &str,
        selected_run: Option<&str>,
        reason: Option<String>,
        blob: Option<String>,
        context: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let run = Self::query("SELECT r.* FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1 AND i.namespace=$2")
            .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let run_id = DB::string(&run, "id")?;
        if selected_run.is_some_and(|id| id != run_id) {
            return Err(RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"workflow_id":workflow_id,"run_id":selected_run,
                    "reason":"historical_run_command_rejected","target_scope":"run"}),
            });
        }
        let closed = !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        );
        // A cancelled or terminated child resolves its parent with
        // ChildRunCancelled or ChildRunTerminated, as in PHP. Open children
        // follow their parent-close policies below. Like PHP's close, it
        // reads no incoming link and no live query to decide whether the run
        // may close.
        let command_id = id();
        let command_sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let at = now();
        let status = if closed { "rejected" } else { "accepted" };
        let rejection = if closed { Some("run_not_active") } else { None };
        let outcome = if closed { None } else { Some(command.closed()) };
        // The frozen HTTP selected-run route guards the current run but records
        // an instance-scoped command. Preserve this public receipt representation.
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,target_scope,source,status,outcome,rejection_reason,workflow_type,payload_codec,payload,command_sequence,accepted_at,applied_at,rejected_at,context) VALUES ($1,$2,$3,$4,$5,'instance','control_plane',$6,$7,$8,$9,'avro',$10,$11,CASE WHEN $12='accepted' THEN $13 ELSE NULL END,CASE WHEN $14='accepted' THEN $15 ELSE NULL END,CASE WHEN $16='rejected' THEN $17 ELSE NULL END,$18)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(command.command_type()).bind(status).bind(outcome).bind(rejection)
            .bind(DB::string(&run,"workflow_type")?).bind(if closed {None} else {blob.as_deref()}).bind(command_sequence)
            .bind(status).bind(DB::bind_time(at)).bind(status).bind(DB::bind_time(at))
            .bind(status).bind(DB::bind_time(at)).bind(DB::optional_document(context.as_ref().unwrap_or(&Value::Null)))
            .execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(command_sequence)
            .bind(&run_id)
            .execute(&mut **tx)
            .await?;
        let response = json!({"workflow_id":workflow_id,"run_id":run_id,"requested_run_id":null,"resolved_run_id":run_id,
            "workflow_type":DB::string(&run,"workflow_type")?,"command_id":command_id,"command_sequence":command_sequence,
            "command_status":status,"command_source":"control_plane","target_scope":"instance","outcome":if closed {Some("rejected_not_active")} else {outcome},
            "reason":if closed {rejection} else {reason.as_deref()},"rejection_reason":rejection,"validation_errors":{}});
        if closed {
            return Ok((StatusCode::CONFLICT, response));
        }
        Self::finish_close(tx, &run, command, &command_id, reason.as_deref(), at, 0).await?;
        Ok((StatusCode::OK, response))
    }

    /// The close itself once its command is recorded: the requested and
    /// terminal events, its open work cancelled, its failure, its own
    /// parent-close policies and the resolution of its parent.
    pub(super) async fn finish_close(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        command: TerminalCommand,
        command_id: &str,
        reason: Option<&str>,
        at: DateTime<Utc>,
        depth: u8,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        let workflow_id = DB::string(run, "workflow_instance_id")?;
        // `attemptTerminalCommand` cancels every open activity and timer.
        let activities = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND status IN ('pending','running') ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        let timers = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        let mut identity = json!({"workflow_command_id":command_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id});
        if let Some(reason) = reason {
            identity["reason"] = json!(reason);
        }
        let (requested_event, terminal_event) = command.events();
        let mut requested = identity.clone();
        requested["command_type"] = json!(command.command_type());
        Self::append(
            tx,
            &run_id,
            requested_event,
            requested,
            None,
            Some(command_id),
        )
        .await?;
        Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE workflow_run_id=$1 AND status IN ('ready','leased')")
            .bind(&run_id).execute(&mut **tx).await?;
        Self::cancel_open_activities(tx, &run_id, Some(command_id), activities, at, None).await?;
        for timer in timers {
            let timer_id = DB::string(&timer, "id")?;
            Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE id=$1")
                .bind(&timer_id)
                .execute(&mut **tx)
                .await?;
            let payload = Self::timer_cancellation_payload(tx, &run_id, &timer, at).await?;
            Self::append(
                tx,
                &run_id,
                "TimerCancelled",
                payload,
                None,
                Some(command_id),
            )
            .await?;
        }
        let failure_id = id();
        let closed_as = command.closed();
        let message = closed_message(closed_as, reason)?;
        Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,$4,$5,FALSE,'',$6,'',0,'',$7,$8)")
            .bind(&failure_id).bind(&run_id).bind(&run_id).bind(closed_as).bind(closed_as).bind(super::workflow_failures::stored_message(&message).as_ref())
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        let mut terminal = identity;
        terminal["failure_id"] = json!(failure_id);
        terminal["failure_category"] = json!(closed_as);
        terminal["closed_reason"] = json!(closed_as);
        terminal["exception_type"] = json!(command.failure_type());
        terminal["message"] = json!(message);
        // A hard cancel or terminate ends deadline-triggered cleanup early.
        if let Some(preempted) = Self::preempted_timeout_cleanup(tx, run, at).await? {
            terminal[super::timeout_cleanup::STARTED_KEY] = preempted;
        }
        Self::query("UPDATE workflow_runs SET status=$1,closed_reason=$2,closed_at=$3,last_progress_at=$4 WHERE id=$5")
            .bind(closed_as).bind(closed_as).bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        Self::append(
            tx,
            &run_id,
            terminal_event,
            terminal.clone(),
            None,
            Some(command_id),
        )
        .await?;
        Self::close_pending_updates(tx, &run_id, None).await?;
        Box::pin(Self::enforce_parent_close_policies(tx, run, closed_as, depth)).await?;
        let resolution = match command {
            TerminalCommand::Cancel => ChildResolution::Cancelled(&terminal),
            TerminalCommand::Terminate => ChildResolution::Terminated(&terminal),
        };
        Self::resolve_child(tx, run, resolution, at).await?;
        tx.summary_changed(&run_id);
        Ok(())
    }

    pub(super) async fn timer_cancellation_payload(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        timer: &DB::Row,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Value> {
        let timer_id = DB::string(timer, "id")?;
        let scheduled = Self::query(DB::TIMER_SCHEDULE_SQL)
            .bind(run_id)
            .bind(&timer_id)
            .fetch_optional(&mut **tx)
            .await?
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()?
            .unwrap_or(Value::Null);
        let mut payload = json!({"timer_id":timer_id,"sequence":DB::number(timer,"sequence")?,
            "delay_seconds":DB::number(timer,"delay_seconds")?,"fire_at":DB::instant(timer,"fire_at")?,"cancelled_at":at});
        for key in ["sequence", "delay_seconds"] {
            if let Some(value) = scheduled[key].as_i64() {
                payload[key] = json!(value);
            }
        }
        for key in [
            "fire_at",
            "timer_kind",
            "condition_wait_id",
            "condition_wait_occurrence_id",
            "condition_key",
            "condition_definition_fingerprint",
            "signal_wait_id",
            "signal_name",
        ] {
            if scheduled[key]
                .as_str()
                .is_some_and(|value| !value.is_empty())
            {
                payload[key] = scheduled[key].clone();
            }
        }
        let kind = match scheduled["timer_kind"].as_str() {
            Some("signal_timeout") => "signal",
            Some("condition_timeout") => "condition",
            _ => "timer",
        };
        let metadata = super::selections::metadata(&scheduled, kind)?;
        super::selections::merge(&mut payload, &metadata);
        Ok(payload)
    }

    pub(super) async fn cancel_open_activities(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        command_id: Option<&str>,
        activities: Vec<DB::Row>,
        at: chrono::DateTime<chrono::Utc>,
        cancellation_reason: Option<&str>,
    ) -> Result<()> {
        for activity in activities {
            let activity_id = DB::string(&activity, "id")?;
            let attempt_id = DB::optional_string(&activity, "current_attempt_id")?;
            Self::query("UPDATE activity_executions SET status='cancelled',closed_at=COALESCE(closed_at,$1) WHERE id=$2")
                .bind(DB::bind_time(at)).bind(&activity_id).execute(&mut **tx).await?;
            let mut attempt_snapshot = Value::Null;
            let mut task_id = None;
            if let Some(attempt_id) = &attempt_id {
                Self::query("UPDATE activity_attempts SET status='cancelled',lease_expires_at=NULL,closed_at=COALESCE(closed_at,$1) WHERE id=$2 AND activity_execution_id=$3 AND workflow_run_id=$4")
                    .bind(DB::bind_time(at)).bind(attempt_id).bind(&activity_id).bind(run_id).execute(&mut **tx).await?;
                let attempt = Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND activity_execution_id=$2 AND workflow_run_id=$3")
                    .bind(attempt_id).bind(&activity_id).bind(run_id).fetch_one(&mut **tx).await?;
                task_id = Some(DB::string(&attempt, "workflow_task_id")?);
                attempt_snapshot = json!({"id":attempt_id,"activity_execution_id":activity_id,"task_id":task_id,
                    "attempt_number":DB::number(&attempt,"attempt_number")?,"status":"cancelled",
                    "lease_owner":DB::optional_string(&attempt,"lease_owner")?,
                    "started_at":DB::optional_instant(&attempt,"started_at")?,"closed_at":DB::optional_instant(&attempt,"closed_at")?});
            }
            let cancelled = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(&activity_id)
                .fetch_one(&mut **tx)
                .await?;
            let mut payload = Self::activity_payload(&cancelled)?;
            payload["workflow_command_id"] = json!(command_id);
            payload["activity_attempt_id"] = json!(attempt_id);
            payload["attempt_number"] = json!(DB::number(&cancelled, "attempt_count")?);
            payload["cancelled_at"] = json!(DB::optional_instant(&cancelled, "closed_at")?);
            payload["activity_attempt"] = attempt_snapshot;
            if let Some(reason) = cancellation_reason {
                payload["cancellation_reason"] = json!(reason);
            }
            Self::append(
                tx,
                run_id,
                "ActivityCancelled",
                payload,
                task_id.as_deref(),
                command_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Core `ClosingRunOpenWork::settle` (Server #1193, workflow#1117): the
    /// run's own code is closing it by completing, failing or continuing as
    /// new. Every activity and timer it still has open is cancelled in the
    /// closing transaction, before the terminal event, so nothing is ever
    /// appended after that event. An activity cancellation carries
    /// `cancellation_reason: run_closed`, which replay never treats as an
    /// outcome the workflow observed. The run's other open tasks end with it,
    /// also a workflow task that a later wake left behind: one task takes
    /// everything that arrived, so a second one may be ready when the first
    /// closes the run. The closing workflow task is the caller's.
    /// An activity under the abandon cancellation policy is cancelled here
    /// too. Native keeps one running only past a cooperative cancellation's
    /// close (#971), so no `abandoned_activities` list is written. Children
    /// follow their parent-close policy as before.
    pub(super) async fn settle_closing_open_work(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        closing_task_id: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        // Read first: an update that finds no row would lock the gap on MySQL.
        let open = Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased') AND id<>$2 ORDER BY id")
            .bind(run_id).bind(closing_task_id).fetch_all(&mut **tx).await?;
        for task in open {
            Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE id=$1")
                .bind(DB::string(&task, "id")?).execute(&mut **tx).await?;
        }
        let activities = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND status IN ('pending','running') ORDER BY sequence, id")
            .bind(run_id).fetch_all(&mut **tx).await?;
        let timers = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' ORDER BY sequence, id")
            .bind(run_id).fetch_all(&mut **tx).await?;
        Self::cancel_open_activities(tx, run_id, None, activities, at, Some(CLOSED_RUN_CANCELLATION)).await?;
        for timer in timers {
            let timer_id = DB::string(&timer, "id")?;
            Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE id=$1")
                .bind(&timer_id)
                .execute(&mut **tx)
                .await?;
            let payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
            Self::append(tx, run_id, "TimerCancelled", payload, Some(closing_task_id), None).await?;
        }
        Ok(())
    }

    /// `WorkflowExecutor::timeoutRun`: a workflow task finished after the
    /// run's execution or run deadline, so the run fails as timed out. Open
    /// tasks, activities and timers are cancelled, pending updates close and
    /// a parent sees the child fail. Returns the worker's refusal.
    pub(super) async fn time_out_run(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        attempt: &Value,
    ) -> Result<Value> {
        Self::time_out_run_with(tx, run, task, attempt, None).await
    }

    /// `timeoutRun` with the timeout cleanup outcome (Server #1201) a caller
    /// already decided. Without one, an opted-in run's hard timeout records
    /// how its cleanup ended; a run without the opt-in closes as before.
    pub(super) async fn time_out_run_with(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        attempt: &Value,
        closing: Option<super::timeout_cleanup::Closing>,
    ) -> Result<Value> {
        let run_id = DB::string(run, "id")?;
        let task_id = DB::string(task, "id")?;
        let at = now();
        let closing = match closing {
            Some(closing) => Some(closing),
            None => Self::hard_deadline_closing(tx, run, at).await?,
        };
        let (timeout_cleanup, cancellation_cleanup) =
            closing.map_or((None, None), |closing| (closing.timeout_cleanup, closing.cancellation_cleanup));
        let execution_deadline = DB::optional_instant(run, "execution_deadline_at")?;
        let run_deadline = DB::optional_instant(run, "run_deadline_at")?;
        let iso = |time: Option<chrono::DateTime<chrono::Utc>>| time.map(|time| time.format("%Y-%m-%dT%H:%M:%S+00:00").to_string());
        // The cleanup's kind wins: cleanup may end before its hard deadline.
        let execution_timed_out = match timeout_cleanup.as_ref().and_then(|cleanup| cleanup["timeout_kind"].as_str()) {
            Some(kind) => kind == "execution",
            None => execution_deadline.is_some_and(|deadline| deadline <= at),
        };
        let (timeout_kind, mut message) = if execution_timed_out {
            ("execution_timeout", format!("Workflow execution deadline expired at {}.", iso(execution_deadline).unwrap_or_default()))
        } else {
            ("run_timeout", format!("Workflow run deadline expired at {}.", iso(run_deadline).unwrap_or_default()))
        };
        // The failure row's message is what describe, the export and the
        // failure list show.
        if let Some(summary) = timeout_cleanup.as_ref().and_then(super::timeout_cleanup::summary) {
            message = format!("{message} {summary}");
        }
        if let Some(reason) = timeout_cleanup.as_ref().and_then(|cleanup| cleanup["reason"].as_str()) {
            message = format!("{message} {reason}");
        }
        let activities = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND status IN ('pending','running') ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        let timers = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending' ORDER BY id")
            .bind(&run_id).fetch_all(&mut **tx).await?;
        Self::query("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL,last_error=NULL WHERE workflow_run_id=$1 AND status IN ('ready','leased') AND id<>$2")
            .bind(&run_id).bind(&task_id).execute(&mut **tx).await?;
        Self::cancel_open_activities(tx, &run_id, None, activities, at, None).await?;
        for timer in timers {
            let timer_id = DB::string(&timer, "id")?;
            Self::query("UPDATE workflow_run_timers SET status='cancelled' WHERE id=$1")
                .bind(&timer_id)
                .execute(&mut **tx)
                .await?;
            let payload = Self::timer_cancellation_payload(tx, &run_id, &timer, at).await?;
            Self::append(tx, &run_id, "TimerCancelled", payload, None, None).await?;
        }
        let failure_id = id();
        Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,handled,exception_class,message,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,'timeout','timeout',FALSE,'',$4,'',0,'',$5,$6)")
            .bind(&failure_id).bind(&run_id).bind(&run_id).bind(super::workflow_failures::stored_message(&message).as_ref())
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET status='failed',closed_reason='timed_out',closed_at=$1,last_progress_at=$2 WHERE id=$3")
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        let mut timed_out = json!({"failure_id":failure_id,"timeout_kind":timeout_kind,"failure_category":"timeout",
            "message":message,"exception_type":super::failure_commands::WORKFLOW_TIMED_OUT,"execution_deadline_at":iso(execution_deadline),
            "run_deadline_at":iso(run_deadline)});
        if let Some(cleanup) = timeout_cleanup {
            timed_out[super::timeout_cleanup::STARTED_KEY] = cleanup;
        }
        if let Some(cleanup) = cancellation_cleanup {
            timed_out["cancellation_cleanup"] = cleanup;
        }
        timed_out["task"] = Self::task_snapshot(task)?;
        Self::append(tx, &run_id, "WorkflowTimedOut", timed_out.clone(), Some(&task_id), None).await?;
        Self::close_pending_updates(tx, &run_id, Some(task)).await?;
        Self::enforce_parent_close_policies(tx, run, "timed_out", 0).await?;
        Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
            .bind(&task_id)
            .execute(&mut **tx)
            .await?;
        Self::resolve_child(tx, run, ChildResolution::Failed(&timed_out), at).await?;
        tx.summary_changed(&run_id);
        Ok(json!({"task_id":task_id,"workflow_task_attempt":attempt,"outcome":"completed","recorded":false,
            "run_id":run_id,"run_status":"failed","created_task_ids":[],"reason":"run_timed_out",
            "protocol_version":super::WORKER_PROTOCOL_VERSION,"server_capabilities":super::store::capabilities_slot()}))
    }

    pub(super) async fn cancelled_activity_outcome(
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        body: &Value,
    ) -> Result<()> {
        if DB::string(task, "status")? != "cancelled" {
            return Ok(());
        }
        let attempt_id = super::text(body, "activity_attempt_id")?;
        let owner = super::text(body, "lease_owner")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let run =
            Self::query("SELECT status,closed_reason,closed_at FROM workflow_runs WHERE id=$1")
                .bind(&run_id)
                .fetch_one(&mut **tx)
                .await?;
        let attempt = Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_task_id=$2 AND workflow_run_id=$3")
            .bind(attempt_id).bind(DB::string(task,"id")?).bind(&run_id).fetch_optional(&mut **tx).await?;
        let run_status = DB::string(&run, "status")?;
        let reason = match run_status.as_str() {
            "cancelled" => "run_cancelled",
            "terminated" => "run_terminated",
            // The run's own code closed it (Server #1193): Core refuses any
            // late outcome on a completed or failed run with run_closed and
            // appends nothing after its terminal event.
            "completed" | "failed" => "run_closed",
            // A deadline, not the run, cancelled this task. The caller
            // answers the late outcome with PHP's stale attempt receipt.
            _ => return Ok(()),
        };
        if let Some(attempt) = attempt {
            if DB::string(&attempt, "status")? == "cancelled"
                && DB::optional_string(&attempt, "lease_owner")?.as_deref() == Some(owner)
            {
                let activity = Self::query(
                    "SELECT status FROM activity_executions WHERE id=$1 AND workflow_run_id=$2",
                )
                .bind(DB::string(&attempt, "activity_execution_id")?)
                .bind(&run_id)
                .fetch_one(&mut **tx)
                .await?;
                return Err(RuntimeError::Protocol {
                    status: StatusCode::CONFLICT,
                    response: json!({"task_id":DB::string(task,"id")?,"activity_attempt_id":attempt_id,
                    "outcome":"ignored","recorded":false,"reason":reason,"next_task_id":null,
                    "cancel_requested":true,"can_continue":false,"run_status":run_status,
                    "run_closed_reason":DB::optional_string(&run,"closed_reason")?,"run_closed_at":DB::optional_instant(&run,"closed_at")?,
                    "activity_status":DB::string(&activity,"status")?,"attempt_status":"cancelled","task_status":"cancelled",
                    "lease_owner":owner,"lease_expires_at":null}),
                });
            }
        }
        Err(refuse(StatusCode::CONFLICT, "stale_attempt"))
    }
}
