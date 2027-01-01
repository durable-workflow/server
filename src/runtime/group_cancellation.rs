//! Apply the first failure's sibling cancellations under the writer transaction.
use super::{
    Result,
    activity_attempts::timestamp,
    all_groups::{AllHistory, CancellationSibling, cancel_remaining_frame},
    backend::Backend,
    child_cancellation::{ChildBoundary, PARENT_CLOSE_CLEANUP_SECONDS},
    store::{Store, now},
    transaction::Transaction,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::sync::Arc;
use tokio::sync::Semaphore;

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
    /// before the caller can enqueue the first wake. A later outcome cancels
    /// nothing, and neither does one after a cancellation that has ended the
    /// whole group.
    ///
    /// Nothing here refuses the outcome. Its worker can't change what the
    /// parent has recorded, and would stand still with every attempt. A sibling
    /// that is no longer open stays as it is.
    pub(super) async fn cancel_remaining_siblings(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        metadata: &Value,
        successful: bool,
    ) -> Result<()> {
        if successful {
            return Ok(());
        }
        let Some(group) = cancel_remaining_frame(metadata) else {
            return Ok(());
        };
        let (Some(group_id), Some(first_step), Some(&boundary)) = (group["parallel_group_id"].as_str(),
            group["parallel_group_base_sequence"].as_i64(), tx.history_sequences.get(run_id))
        else {
            return Ok(());
        };
        let mut history = AllHistory::default();
        let rows = Self::query(DB::PARALLEL_GROUP_HISTORY_SQL)
            .bind(run_id).bind(boundary).bind(group_id).fetch_all(&mut **tx).await?;
        for row in rows {
            if !history.apply(&DB::string(&row, "event_type")?, &DB::document_row(&row, "payload")?) {
                return Ok(());
            }
        }
        let Some((failed_member_index, siblings)) = history.cancel_remaining_plan(metadata) else {
            return Ok(());
        };
        if Self::cancellation_delivered_within(tx, run_id, first_step..=first_step).await? {
            return Ok(());
        }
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
                _ => Self::cancel_group_child(tx, run_id, &sibling, &cause).await?,
            }
        }
        Ok(())
    }

    async fn cancel_group_activity(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        identity: &str,
        cause: &Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let Some(activity) = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND id=$2 AND status IN ('pending','running')")
            .bind(run_id).bind(identity).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        let attempt = if let Some(id) = DB::optional_string(&activity, "current_attempt_id")? {
            Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_run_id=$2 AND activity_execution_id=$3")
                .bind(&id).bind(run_id).bind(identity).fetch_optional(&mut **tx).await?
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
        let Some(timer) = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND id=$2 AND status='pending'")
            .bind(run_id).bind(timer_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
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
        let wait = waits.conditions.iter().find(|wait| wait.id == sibling.identity && wait.is_open());
        let Some((wait, opening)) = wait.and_then(|wait| Some((wait, waits.condition_opening(&wait.id)?))) else {
            return Ok(());
        };
        let mut payload = super::wait_timeouts::wait_fields(&opening.payload);
        payload["sequence"] = json!(sibling.sequence);
        if let Some(timer) = wait.timer_id.as_deref() {
            payload["timer_id"] = json!(timer);
        }
        super::selections::merge(&mut payload, &sibling.metadata);
        payload[CAUSE] = cause.clone();
        Self::append(tx, run_id, "ConditionWaitCancelled", payload, None, None).await?;
        if let Some(timer) = wait.timer_id.as_deref() {
            Self::cancel_group_timer(tx, run_id, timer, cause, at).await?;
        }
        Ok(())
    }

    /// A group failure asks a try-cancel child to cooperate while the
    /// parent stays open. The failure event identifies the request's root.
    async fn cancel_group_child(
        tx: &mut Transaction<'_, DB>,
        parent_run: &str,
        sibling: &CancellationSibling,
        cause: &Value,
    ) -> Result<()> {
        let Some(call) = Self::query("SELECT resolved_child_instance_id,resolved_child_run_id,metadata FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2 AND status IN ('scheduled','started')")
            .bind(parent_run).bind(sibling.sequence).fetch_optional(&mut **tx).await?
        else {
            return Ok(());
        };
        let child_instance = DB::string(&call, "resolved_child_instance_id")?;
        let child_run = DB::string(&call, "resolved_child_run_id")?;
        let Some(current) = Self::current_child_run(tx, &child_run, &child_instance).await? else {
            return Ok(());
        };
        let boundary = ChildBoundary {
            child_instance,
            child_run: DB::string(&current, "id")?,
            policy: "try_cancel".into(),
        };
        let failure = Self::query("SELECT e.id,e.recorded_at,r.workflow_instance_id FROM workflow_history_events e JOIN workflow_runs r ON r.id=e.workflow_run_id WHERE e.workflow_run_id=$1 AND e.sequence=$2")
            .bind(parent_run).bind(cause["failure_event_sequence"].as_i64().unwrap_or_default()).fetch_one(&mut **tx).await?;
        let instance = DB::string(&failure, "workflow_instance_id")?;
        let origin = DB::string(&failure, "id")?;
        let at = DB::instant(&failure, "recorded_at")?;
        let context = json!({"schema": "durable-workflow.cancellation-context/v1", "request_id": origin,
            "root_request_id": origin, "root_workflow_instance_id": instance, "root_workflow_run_id": parent_run,
            "parent_request_id": null, "reason": "A member of the parallel group failed.",
            "requester": {"type": "workflow", "id": instance, "label": "Parallel group"},
            "source": "parallel_group", "requested_at": timestamp(at),
            "cleanup_deadline_at": timestamp(at + chrono::Duration::seconds(PARENT_CLOSE_CLEANUP_SECONDS)),
            "lineage": [{"request_id": origin, "workflow_instance_id": instance, "workflow_run_id": parent_run}]});
        let caller = json!({"caller": {"type": "workflow", "label": "Workflow"},
            "auth": {"status": "not_applicable", "method": "none"},
            "workflow": {"parent_instance_id": instance, "parent_run_id": parent_run,
                "sequence": sibling.sequence, "child_call_id": sibling.identity}});
        let result = Self::request_child_cancellation_from_parent(
            tx, &boundary, &context, Some(&caller), Arc::new(Semaphore::new(1)),
        ).await?;
        let mut payload = Self::child_cancellation_payload(tx, sibling.sequence, &boundary, &context).await?;
        payload["child_call_id"] = json!(sibling.identity);
        payload["request_outcome"] = json!(result.outcome);
        payload["rejection_reason"] = json!(result.rejection);
        payload["cancellation"] = context;
        super::selections::merge(&mut payload, &sibling.metadata);
        payload[CAUSE] = cause.clone();
        Self::append(tx, parent_run, "ChildCancellationRequested", payload, None, None).await
    }
}
