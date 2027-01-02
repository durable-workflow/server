//! Atomic worker-authored terminal failure, distinct from retryable task failure.
use super::{
    Result,
    backend::Backend,
    children::ChildResolution,
    refuse,
    store::{Store, id, now},
    transaction::Transaction,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};


pub(super) struct WorkflowFailure {
    message: String,
    class: Option<String>,
    exception_type: Option<String>,
    exception: Value,
    category: &'static str,
    non_retryable: bool,
    activity_boundary: Option<(i64, String)>,
}

fn string(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// A failure's message, type or class as the worker sent it, when it says
/// something.
fn said(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// What a cancelled run's message says of the error that ended its cleanup.
/// The error in full is in the closing event.
pub(super) fn cleanup_failure_note(failure: &Value) -> String {
    let message: String = failure["message"].as_str().unwrap_or_default().chars().take(1000).collect();
    match failure["type"].as_str() {
        Some(kind) => format!("The cleanup failed: {kind}: {message}"),
        None => format!("The cleanup failed: {message}"),
    }
}

pub(super) fn validate_batch(commands: &[Value]) -> Result<()> {
    // A second terminal command is the bridge's 409, after the ownership
    // checks (`Store::complete_workflow`).
    // PHP parseCommands removes terminal commands before group validation.
    let members: std::borrow::Cow<'_, [Value]> = if commands
        .iter()
        .any(|command| command["type"] == "fail_workflow")
    {
        std::borrow::Cow::Owned(
            commands
                .iter()
                .filter(|command| command["type"] != "fail_workflow")
                .cloned()
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(commands)
    };
    super::selections::validate_batch(&members)
}

pub(super) fn validate(command: &Value) -> Result<WorkflowFailure> {
    let exception = &command["exception"];
    let text = said(&exception["message"])
        .or_else(|| said(&command["message"]))
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_workflow_failure"))?;
    let class = said(&exception["class"]).or_else(|| said(&command["exception_class"]));
    let exception_type = said(&exception["type"]).or_else(|| said(&command["exception_type"]));
    if command
        .get("non_retryable")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
        || (!exception.is_null() && !super::validation::object(exception.clone()).is_object())
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_workflow_failure",
        ));
    }
    let sequence = command.get("failed_step_sequence").filter(|v| !v.is_null());
    let activity = command
        .get("failed_activity_execution_id")
        .filter(|v| !v.is_null());
    let activity_boundary = match (sequence, activity) {
        (None, None) => None,
        (Some(sequence), Some(activity))
            if sequence.as_i64().is_some_and(|n| n > 0) && string(activity).is_some() =>
        {
            Some((sequence.as_i64().unwrap(), string(activity).unwrap().into()))
        }
        _ => {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_activity_failure_identity",
            ));
        }
    };
    let mut structured = json!({"class":class,"type":exception_type,
        "message":text,"code":0,"file":"","line":0,"trace":[],"properties":[]});
    if let Some(fields) = exception.as_object() {
        structured.as_object_mut().unwrap().extend(fields.clone());
    }
    Ok(WorkflowFailure {
        message: text.into(),
        class: class.map(str::to_owned),
        exception_type: exception_type.map(str::to_owned),
        exception: structured,
        category: super::failure_commands::category(class.unwrap_or_default(), text),
        non_retryable: command["non_retryable"]
            .as_bool()
            .unwrap_or_else(|| super::failure_commands::default_non_retryable(class.unwrap_or_default())),
        activity_boundary,
    })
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
    pub(super) async fn apply_workflow_failure(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        command: &Value,
        too_late: Option<&Value>,
    ) -> Result<bool> {
        let task_id = DB::string(task, "id")?;
        // Server #1201: the marker is a closed set, refused before any write.
        let marker = super::timeout_cleanup::interruption_marker(command)?;
        let interrupted = marker == Some(super::timeout_cleanup::INTERRUPTION);
        if Self::active_timeout_cleanup(tx, run).await?.is_some() {
            Self::fail_timeout_cleanup(tx, run, task, command, interrupted).await?;
            return Ok(false);
        }
        if interrupted {
            return Err(refuse(StatusCode::CONFLICT, "timeout_cleanup_interruption_not_active"));
        }
        if Self::cancellation_request(run)?.is_some() && (too_late.is_none() || marker.is_some()) {
            // Server #2195: the marker says that the cancellation itself ended
            // the workflow. Any other error is the cleanup's failure.
            let failure = match marker {
                Some(_) => None,
                None => Some(Self::cleanup_failure(tx, run, &validate(command)?).await?),
            };
            Self::finish_root_cancellation(tx, run, Some(task), None, failure).await?;
            return Ok(false);
        }
        if marker.is_some() {
            return Err(refuse(StatusCode::CONFLICT, "cancellation_interruption_not_active"));
        }
        let mut failure = validate(command)?;
        let run_id = DB::string(run, "id")?;
        // An activity's error that the workflow didn't handle can be retried no
        // more than it could in the activity, unless the worker says so.
        let activity = match &failure.activity_boundary {
            Some((_, activity)) => Self::failed_activity(tx, &run_id, activity).await?,
            None => None,
        };
        if let Some(activity) = activity.as_ref().filter(|_| !command["non_retryable"].is_boolean()) {
            failure.non_retryable = activity["non_retryable"] == true;
        }
        let failure_id = id();
        let at = now();
        let attributed = if let Some((sequence, activity)) = &failure.activity_boundary {
            let event=Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type<>'CooperativeCancellationRequested' ORDER BY sequence DESC LIMIT 1")
                .bind(&run_id).fetch_optional(&mut **tx).await?;
            event
                .map(|event| -> Result<bool> {
                    let payload = DB::document_row(&event, "payload")?;
                    Ok(matches!(DB::string(&event, "event_type")?.as_str(), "ActivityFailed" | "ActivityTimedOut")
                        && payload["sequence"] == *sequence
                        && payload["activity_execution_id"] == *activity)
                })
                .transpose()?
                .unwrap_or(false)
        } else {
            false
        };
        // Attribution reads the last event the workflow saw, so the run's
        // open work is settled only after it (Server #1193).
        Self::settle_closing_open_work(tx, &run_id, &task_id, at).await?;
        Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,exception_class,message,non_retryable,handled,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,'terminal',$4,$5,$6,CASE WHEN $7='true' THEN TRUE ELSE FALSE END,FALSE,'',0,'',$8,$9)")
            .bind(&failure_id).bind(&run_id).bind(&run_id).bind(failure.category).bind(super::report_columns::name(failure.class.as_deref().unwrap_or_default()).as_ref()).bind(super::report_columns::text(&failure.message).as_ref())
            .bind(if failure.non_retryable {"true"} else {"false"}).bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
        let mut payload = json!({"failure_id":failure_id,"source_kind":"workflow_run","source_id":run_id,
            "failure_category":failure.category,"non_retryable":failure.non_retryable,"exception_type":failure.exception_type,
            "exception_class":failure.class,"message":failure.message,"exception":failure.exception,"task":Self::task_snapshot(task)?});
        if let Some(too_late) = too_late {
            payload[super::claims::TOO_LATE] = too_late.clone();
        }
        if activity.is_some() {
            payload["failed_activity_execution_id"] = json!(failure.activity_boundary.as_ref().unwrap().1);
        }
        if attributed {
            payload["failed_step_sequence"] = json!(failure.activity_boundary.as_ref().unwrap().0);
            payload["failed_step_kind"] = json!("activity");
        }
        Self::query("UPDATE workflow_runs SET status='failed',closed_reason='failed',closed_at=$1,last_progress_at=$2 WHERE id=$3")
            .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&run_id).execute(&mut **tx).await?;
        Self::append(
            tx,
            &run_id,
            "WorkflowFailed",
            payload.clone(),
            Some(&task_id),
            None,
        )
        .await?;
        Self::close_pending_updates(tx, &run_id, Some(task)).await?;
        Self::enforce_parent_close_policies(tx, run, "failed", 0).await?;
        Self::query("UPDATE workflow_tasks SET status='failed',lease_expires_at=NULL WHERE id=$1")
            .bind(&task_id)
            .execute(&mut **tx)
            .await?;
        Self::resolve_child(tx, run, ChildResolution::Failed(&payload), at).await?;
        Ok(true)
    }

    /// The error that ended the cleanup of a cancelled run, for its closing
    /// event, with the activity it came from.
    async fn cleanup_failure(tx: &mut Transaction<'_, DB>, run: &DB::Row, failure: &WorkflowFailure) -> Result<Value> {
        let mut error = json!({"type": failure.exception_type.as_ref().or(failure.class.as_ref()), "message": failure.message});
        if let Some((sequence, activity)) = &failure.activity_boundary
            && let Some(row) = Self::query("SELECT activity_type FROM activity_executions WHERE id=$1 AND workflow_run_id=$2 AND sequence=$3")
                .bind(activity).bind(DB::string(run, "id")?).bind(*sequence).fetch_optional(&mut **tx).await?
        {
            error["activity_execution_id"] = json!(activity);
            error["activity_type"] = json!(DB::string(&row, "activity_type")?);
            error["sequence"] = json!(sequence);
        }
        Ok(error)
    }

    /// `fail_workflow` while the engine's timeout request is open (Server
    /// #1201). Only the reserved interruption marker, from a claim that
    /// negotiated timeout cleanup, means the interruption went uncaught, so
    /// cleanup completed. Any other failure is recorded and linked as the
    /// cleanup's failure. Either way the run closes timed out.
    async fn fail_timeout_cleanup(tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, command: &Value,
        interrupted: bool) -> Result<()> {
        let at = now();
        let outcome = if interrupted {
            let payload = DB::document_row(task, "payload")?;
            let capable = payload[super::cooperative::CLAIM_KEY]["capabilities"].as_array()
                .is_some_and(|items| items.iter().any(|item| item == super::timeout_cleanup::CAPABILITY));
            if !Self::claim_supports_cancellation(task)? || !capable {
                return Err(refuse(StatusCode::CONFLICT, "timeout_cleanup_not_supported"));
            }
            Self::timeout_cleanup_outcome(tx, run, "completed", None, at).await?
        } else {
            let failure = validate(command)?;
            let run_id = DB::string(run, "id")?;
            let failure_id = id();
            Self::query("INSERT INTO workflow_failures(id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,exception_class,message,non_retryable,handled,file,line,trace_preview,created_at,updated_at) VALUES ($1,$2,'workflow_run',$3,'timeout_cleanup',$4,$5,$6,TRUE,FALSE,'',0,'',$7,$8)")
                .bind(&failure_id).bind(&run_id).bind(&run_id).bind(failure.category).bind(super::report_columns::name(failure.class.as_deref().unwrap_or_default()).as_ref()).bind(super::report_columns::text(&failure.message).as_ref())
                .bind(DB::bind_time(at)).bind(DB::bind_time(at)).execute(&mut **tx).await?;
            Self::timeout_cleanup_outcome(tx, run, "failed", Some(&failure_id), at).await?
        };
        let closing = super::timeout_cleanup::Closing { timeout_cleanup: Some(outcome), cancellation_cleanup: None };
        Self::time_out_run_with(tx, run, task, &Value::Null, Some(closing)).await?;
        Ok(())
    }
}
