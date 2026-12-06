//! Recover a retained cancellation release only when its original turn cut
//! and the already-created successor agree with the durable history.
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use super::{
    Result,
    backend::Backend,
    store::Store,
    transaction::Transaction,
    workflow_turns::{CLAIM_ORDINAL, CLAIM_SNAPSHOT},
};

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// The caller holds the run's ordinary write transition and has already
    /// checked that it is current, active and within its cancellation budget.
    pub(super) async fn recover_released_cancellation_turn(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
    ) -> Result<Option<DB::Row>> {
        if DB::string(run, "status")? != "waiting"
            || DB::optional_number(run, "cancellation_delivery_sequence")?.is_some()
            || DB::optional_instant(run, "cancellation_delivered_at")?.is_some()
        {
            return Ok(None);
        }
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(None);
        };
        let run_id = DB::string(run, "id")?;
        let namespace = DB::string(run, "namespace")?;
        let Some(writer) = Self::query("SELECT t.id,t.payload,u.turn_sequence,u.history_start_sequence
            FROM dw_workflow_turns u JOIN workflow_tasks t ON t.id=u.writing_task_id AND t.workflow_run_id=u.workflow_run_id
            WHERE u.workflow_run_id=$1 AND u.open_guard=1 AND u.history_end_sequence IS NULL
              AND t.namespace=$2 AND t.status='completed' AND t.task_type='workflow' AND t.lease_expires_at IS NULL
              AND NOT EXISTS (SELECT 1 FROM dw_task_completions c WHERE c.task_id=t.id)")
            .bind(&run_id).bind(&namespace).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let writer_id = DB::string(&writer, "id")?;
        let ordinal = DB::number(&writer, "turn_sequence")?;
        let start = DB::number(&writer, "history_start_sequence")?;
        let Some(payload) = DB::optional_document_row(&writer, "payload")? else {
            return Ok(None);
        };
        let Some(wake_sequence) = start.checked_add(2) else {
            return Ok(None);
        };
        if start < 1
            || payload[CLAIM_ORDINAL] != ordinal
            || payload[CLAIM_SNAPSHOT]["turn_sequence"] != ordinal
            || payload[CLAIM_SNAPSHOT]["history_sequence"] != start
            || payload["resume_source_kind"] != "cancellation_request"
            || payload["resume_source_id"] != request_id.as_str()
            || payload["workflow_command_id"] != request_id.as_str()
        {
            return Ok(None);
        }
        let mut successors = Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1
            AND namespace=$2 AND task_type='workflow' AND status IN ('ready','leased') ORDER BY id LIMIT 2")
            .bind(&run_id).bind(&namespace).fetch_all(&mut **tx).await?;
        let [successor] = successors.as_slice() else {
            return Ok(None);
        };
        if DB::string(successor, "status")? != "ready"
            || DB::number(successor, "attempt_count")? != 0
            || DB::optional_string(successor, "lease_owner")?.is_some()
            || DB::optional_instant(successor, "lease_expires_at")?.is_some()
            || DB::string(successor, "queue")? != DB::string(run, "queue")?
        {
            return Ok(None);
        }
        let events = Self::query("SELECT id,event_type,workflow_command_id,workflow_task_id,payload FROM workflow_history_events
            WHERE workflow_run_id=$1 AND sequence BETWEEN $2 AND $3 ORDER BY sequence")
            .bind(&run_id).bind(start).bind(wake_sequence).fetch_all(&mut **tx).await?;
        let [request, release, prerequisite] = events.as_slice() else {
            return Ok(None);
        };
        if DB::string(request, "event_type")? != "CooperativeCancellationRequested"
            || DB::optional_string(request, "workflow_command_id")?.as_deref()
                != Some(request_id.as_str())
            || DB::optional_string(release, "workflow_command_id")?.as_deref()
                != Some(request_id.as_str())
        {
            return Ok(None);
        }
        let Some(resume) = DB::optional_document_row(successor, "payload")? else {
            return Ok(None);
        };
        let release_payload = DB::document_row(release, "payload")?;
        let prerequisite_payload = DB::document_row(prerequisite, "payload")?;
        let proven = match resume["resume_source_kind"].as_str() {
            Some("activity_cancellation_acknowledged") => {
                DB::string(release, "event_type")? == "ActivityCancelled"
                    && DB::string(prerequisite, "event_type")? == "ActivityCancellationAcknowledged"
                    && DB::optional_string(prerequisite, "workflow_command_id")?.as_deref()
                        == Some(request_id.as_str())
                    && resume["resume_source_id"] == DB::string(prerequisite, "id")?
                    && resume["workflow_command_id"] == request_id.as_str()
                    && activity_release_matches(
                        &payload,
                        &release_payload,
                        &prerequisite_payload,
                        &DB::string(release, "id")?,
                        &request_id,
                    )
            }
            Some("child_workflow_run") => {
                DB::string(release, "event_type")? == "ChildCancellationRequested"
                    && DB::optional_string(release, "workflow_task_id")?.as_deref()
                        == Some(writer_id.as_str())
                    && DB::string(prerequisite, "event_type")? == "ChildRunCancelled"
                    && child_release_matches(
                        &resume,
                        &release_payload,
                        &prerequisite_payload,
                        &request_id,
                    )
            }
            _ => false,
        };
        if !proven {
            return Ok(None);
        }
        // The two events immediately after the frozen claim are the release
        // and its later prerequisite. Neither a redispatch nor the current
        // history tip is evidence about the original writer's end.
        tx.charge_rows(1)?;
        let changed = Self::query("UPDATE dw_workflow_turns SET history_end_sequence=$1,writing_task_id=NULL,open_guard=NULL
            WHERE workflow_run_id=$2 AND turn_sequence=$3 AND writing_task_id=$4 AND open_guard=1")
            .bind(wake_sequence - 1).bind(&run_id).bind(ordinal).bind(&writer_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Ok(None);
        }
        Ok(successors.pop())
    }
}

fn activity_release_matches(
    writer: &Value,
    release: &Value,
    prerequisite: &Value,
    release_id: &str,
    request_id: &str,
) -> bool {
    let (Some(execution), Some(attempt)) = (
        release["activity_execution_id"].as_str(),
        release["activity_attempt_id"].as_str(),
    ) else {
        return false;
    };
    let wait = &writer["cancellation_activity_wait"];
    wait["request_id"] == request_id
        && wait["execution_ids"]
            .as_array()
            .is_some_and(|ids| matches!(ids.as_slice(), [only] if only == execution))
        && prerequisite["activity_execution_id"] == execution
        && prerequisite["activity_attempt_id"] == attempt
        && prerequisite["cancellation_history_event_id"] == release_id
        && prerequisite["callback_state"] == "stopped"
        && prerequisite["received_after_deadline"] == false
}

fn child_release_matches(
    resume: &Value,
    release: &Value,
    prerequisite: &Value,
    request_id: &str,
) -> bool {
    let (Some(child), Some(call), Some(sequence)) = (
        resume["child_workflow_run_id"].as_str(),
        resume["child_call_id"].as_str(),
        resume["workflow_sequence"].as_i64(),
    ) else {
        return false;
    };
    resume["resume_source_id"] == child
        && resume["workflow_event_type"] == "ChildRunCancelled"
        && release["parent_request_id"] == request_id
        && release["policy"] == "wait_cancellation_completed"
        && release["request_outcome"] == "accepted"
        && release["child_workflow_run_id"] == child
        && release["sequence"] == sequence
        && prerequisite["child_workflow_run_id"] == child
        && prerequisite["child_call_id"] == call
        && prerequisite["sequence"] == sequence
}
