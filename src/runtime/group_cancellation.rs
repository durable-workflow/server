//! Apply the first failure's sibling cancellations under the writer transaction.
use super::{
    Result,
    all_groups::{AllHistory, CancelRemainingPlan, CancellationSibling, cancel_remaining_frame, cancellation_history_incomplete},
    backend::Backend,
    store::{Store, now},
    transaction::Transaction,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

pub(super) const CAUSE: &str = "parallel_group_cancellation";
pub(super) const SCHEMA: &str = "durable-workflow.parallel-group-cancellation/v1";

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
    /// The outcome has just been appended to the parent run. Rebuild the
    /// single recorded group before that event, then cancel its siblings
    /// before the caller can enqueue the first wake. A later outcome only
    /// adds history, even when its own failure would normally trigger a wake.
    pub(super) async fn cancel_remaining_siblings(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        metadata: &Value,
        successful: bool,
    ) -> Result<bool> {
        let Some(group) = cancel_remaining_frame(metadata) else {
            return Ok(false);
        };
        let group_id = group["parallel_group_id"].as_str().ok_or_else(cancellation_history_incomplete)?;
        let boundary = *tx.history_sequences.get(run_id).ok_or_else(cancellation_history_incomplete)?;
        let mut history = AllHistory::default();
        let rows = Self::query(DB::PARALLEL_GROUP_HISTORY_SQL)
            .bind(run_id).bind(boundary).bind(group_id).fetch_all(&mut **tx).await?;
        for row in rows {
            if !history.apply(&DB::string(&row, "event_type")?, &DB::document_row(&row, "payload")?) {
                return Err(cancellation_history_incomplete());
            }
        }
        let (failed_member_index, siblings) = match history.cancel_remaining_plan(metadata, !successful)? {
            None => return Ok(false),
            Some(CancelRemainingPlan::LateOutcome) => return Ok(true),
            Some(CancelRemainingPlan::FirstFailure { failed_member_index, siblings }) => (failed_member_index, siblings),
        };
        let cause = json!({"schema": SCHEMA, "policy": "cancel_remaining",
            "failure_event_sequence": boundary, "failed_member_index": failed_member_index});
        let at = now();
        for sibling in siblings {
            match sibling.kind {
                "activity" => Self::cancel_group_activity(tx, run_id, &sibling.identity, &cause, at).await?,
                "timer" => {
                    Self::cancel_group_timer(tx, run_id, &sibling.identity, &cause, at).await?;
                }
                "condition" => Self::cancel_group_condition(tx, run_id, &sibling, &cause, at).await?,
                "child" => Self::cancel_group_child(tx, run_id, &sibling, &cause).await?,
                _ => return Err(cancellation_history_incomplete()),
            }
        }
        Ok(false)
    }

    async fn cancel_group_activity(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        identity: &str,
        cause: &Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let activity = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND id=$2 AND status IN ('pending','running')")
            .bind(run_id).bind(identity).fetch_optional(&mut **tx).await?.ok_or_else(cancellation_history_incomplete)?;
        let attempt = if let Some(id) = DB::optional_string(&activity, "current_attempt_id")? {
            Some(Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_run_id=$2 AND activity_execution_id=$3")
                .bind(&id).bind(run_id).bind(identity).fetch_optional(&mut **tx).await?.ok_or_else(cancellation_history_incomplete)?)
        } else {
            None
        };
        let (mut payload, task_id) = Self::cancel_activity_execution(tx, run_id, &activity, attempt.as_ref(), at, None, None).await?;
        payload[CAUSE] = cause.clone();
        Self::append(tx, run_id, "ActivityCancelled", payload, Some(&task_id), None).await
    }

    async fn cancel_group_timer(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        timer_id: &str,
        cause: &Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let timer = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND id=$2 AND status='pending'")
            .bind(run_id).bind(timer_id).fetch_optional(&mut **tx).await?.ok_or_else(cancellation_history_incomplete)?;
        let mut payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
        payload[CAUSE] = cause.clone();
        Self::record_timer_cancellation(tx, run_id, timer_id, payload, None).await
    }

    async fn cancel_group_condition(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sibling: &CancellationSibling,
        cause: &Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let waits = Self::waits(tx, run_id).await?;
        let wait = waits.conditions.iter().find(|wait| wait.id == sibling.identity && wait.is_open())
            .ok_or_else(cancellation_history_incomplete)?;
        let opening = waits.condition_opening(&wait.id).ok_or_else(cancellation_history_incomplete)?;
        let mut payload = super::wait_timeouts::wait_fields(&opening.payload);
        payload["sequence"] = json!(sibling.sequence);
        if let Some(timer) = wait.timer_id() {
            payload["timer_id"] = json!(timer);
        }
        super::selections::merge(&mut payload, &sibling.metadata);
        payload[CAUSE] = cause.clone();
        Self::append(tx, run_id, "ConditionWaitCancelled", payload, None, None).await?;
        if let Some(timer) = wait.timer_id().filter(|_| wait.fired_at.is_none()) {
            Self::cancel_group_timer(tx, run_id, timer, cause, at).await?;
        }
        Ok(())
    }
}
