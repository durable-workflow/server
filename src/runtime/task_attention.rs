//! What an operator has to look at: workflow tasks that lose their lease again
//! and again before completing, runs that no worker can replay, and tasks that
//! the Server can't hand out.
use super::{
    Result, backend::Backend, claim_faults, store::{Store, now}, task_queues::json_time, transaction::Transaction,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, btree_map::Entry};

pub(super) const DEFAULT_THRESHOLD: i64 = 3;
pub(super) const VISIBILITY_FILTER_CAPABILITY: &str = "task_attention_workflow_list";

const BLOCKED_NEXT_STEP: &str = "Run a worker with code that fits this run: correct what the message names, or roll back the last change. \
    The Server tries again by itself; repairing the run tries at once.";

const HAND_OUT_NEXT_STEP: &str = "The Server tries again by itself, and other runs go on. Its log has a line with the task's ID each time. \
    If it stays this way, terminate the run, or cancel it: it closes without a cleanup if that can't be handed out either.";

/// The longest pause between two tries to hand out the same task.
const MAX_HAND_OUT_PAUSE_MS: i64 = 300_000;

/// A second, then twice the last pause, and up to a quarter less, so that many
/// runs that failed together don't come back together.
fn hand_out_pause(run_id: &str, last: Option<Duration>) -> Duration {
    let doubled = last.map_or(1_000, |last| last.num_milliseconds().saturating_mul(2)).clamp(1_000, MAX_HAND_OUT_PAUSE_MS);
    Duration::milliseconds(doubled - doubled * super::task_failures::spread(run_id) / 1_024)
}

pub(super) struct TaskAttentionMetrics {
    pub(super) runs: i64,
    pub(super) tasks: i64,
    pub(super) max_losses: i64,
}

macro_rules! open_tasks {
    () => { open_tasks!("$1") };
    ($namespace:literal) => {
        concat!(" FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id \
         WHERE r.namespace=", $namespace, " AND r.status IN ('pending','running','waiting') \
         AND (t.task_type='workflow' OR t.last_claim_error IS NOT NULL) AND t.status IN ('ready','leased')")
    };
}

/// Which open tasks `t` need attention: one that the Server couldn't hand out,
/// one that no worker could replay, and one that lost its lease at least the
/// threshold times.
macro_rules! needs_attention {
    ($threshold:literal) => {
        concat!("(t.blocked_since IS NOT NULL OR t.last_claim_error IS NOT NULL OR t.lost_lease_count >= ", $threshold, ")")
    };
}

/// What [`Store::attention_value`] reads besides the task's ID.
macro_rules! attention_columns {
    () => { "t.lost_lease_count,t.last_lease_lost_at,t.blocked_since,t.last_error,t.available_at,t.status,t.payload,t.task_type,t.last_claim_failed_at,t.last_claim_error" };
}

/// The page's workflow tasks that need attention. The list reads them in one statement with the ready task types
/// (`page_task_decorations`), so the placeholders are parameters.
macro_rules! attention_rows {
    ($columns:expr, $namespace:literal, $threshold:literal, $members:expr) => {
        concat!(
            "SELECT ", $columns,
            open_tasks!($namespace),
            " AND ", needs_attention!($threshold), " AND r.id IN (",
            $members,
            ")"
        )
    };
}
pub(super) use {attention_columns, attention_rows, needs_attention, open_tasks};

macro_rules! attention_for_runs {
    ($members:literal) => {
        concat!(
            attention_rows!(concat!("t.id,t.workflow_run_id,", attention_columns!()), "$1", "$2", $members),
            " ORDER BY CASE WHEN t.blocked_since IS NULL THEN 1 ELSE 0 END,t.lost_lease_count DESC,t.id"
        )
    };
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
    /// Record the loss on the same transaction that recovers the held lease.
    pub(super) async fn record_workflow_lease_loss(
        tx: &mut Transaction<'_, DB>,
        task_id: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        Self::query(
            "UPDATE workflow_tasks SET lost_lease_count=CASE WHEN lost_lease_count < 9223372036854775807 THEN lost_lease_count+1 ELSE lost_lease_count END,last_lease_lost_at=$1 WHERE id=$2 AND task_type='workflow' AND status='leased'",
        )
        .bind(DB::bind_time(at))
        .bind(task_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Marks a task that can't be handed out and offers it again after a pause,
    /// in a transaction of its own: the poll that met it has been rolled back
    /// (Server #2210). Returns whether the task was to deliver the cancellation
    /// of its run.
    pub(super) async fn set_aside(&self, fault: &claim_faults::Fault, until: tokio::time::Instant) -> Result<bool> {
        // What breaks the task can also break the run's summary. The mark
        // counts more.
        match self.mark_hand_out_failure(fault, until, true).await {
            Err(error) if claim_faults::of_task(&error).is_some() => self.mark_hand_out_failure(fault, until, false).await,
            marked => marked,
        }
    }

    async fn mark_hand_out_failure(&self, fault: &claim_faults::Fault, until: tokio::time::Instant, summary: bool) -> Result<bool> {
        let task = &fault.task;
        let (queued, mut connection) = self.queue_budgeted_transition(Some(until)).await?;
        let mut tx = self.begin_on(connection.get(), queued).await?;
        let at = now();
        let row = Self::query("SELECT t.task_type,t.status,t.available_at,t.lease_expires_at,t.last_claim_failed_at,t.last_claim_error,r.cancellation_requested_at \
            FROM workflow_tasks t LEFT JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1")
            .bind(&task.task_id).fetch_optional(&mut *tx).await?;
        let mut cancelled = false;
        if let Some(row) = row {
            cancelled = DB::string(&row, "task_type")? == "workflow" && DB::optional_instant(&row, "cancellation_requested_at")?.is_some();
            let available = DB::optional_instant(&row, "available_at")?;
            let leased = DB::string(&row, "status")? == "leased";
            let offered = available.is_none_or(|available| available <= at)
                && (!leased || DB::optional_instant(&row, "lease_expires_at")?.is_some_and(|expires| expires <= at));
            // Another poll may have been faster.
            if offered {
                if leased {
                    Self::record_workflow_lease_loss(&mut tx, &task.task_id, at).await?;
                }
                let failed = DB::optional_string(&row, "last_claim_error")?.and(DB::optional_instant(&row, "last_claim_failed_at")?);
                let pause = hand_out_pause(&task.run_id, failed.zip(available).map(|(failed, available)| available - failed));
                Self::query("UPDATE workflow_tasks SET last_claim_failed_at=$1,ready_origin_at=CASE WHEN status='leased' THEN $2 ELSE ready_origin_at END,status='ready',leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,last_claim_error=$3,available_at=$4 WHERE id=$5 AND status IN ('ready','leased')")
                    .bind(DB::bind_time(at)).bind(DB::bind_time(at)).bind(&fault.why).bind(DB::bind_time(at + pause)).bind(&task.task_id)
                    .execute(&mut *tx).await?;
                if summary {
                    tx.summary_changed(&task.run_id);
                }
            }
        }
        tx.commit().await?;
        connection.finish().await;
        Ok(cancelled)
    }

    /// Fetch all positive diagnostics for the already selected run page in one query.
    pub(super) async fn task_attention_for_runs(
        &self,
        connection: &mut DB::Connection,
        run_ids: &[String],
    ) -> Result<BTreeMap<String, Value>> {
        if run_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let sql = match DB::NAME {
            "PostgreSQL" => {
                attention_for_runs!("SELECT jsonb_array_elements_text(CAST($3 AS jsonb))")
            }
            "MySQL" => attention_for_runs!(
                "SELECT ids.id FROM JSON_TABLE($3, '$[*]' COLUMNS (id VARCHAR(255) COLLATE utf8mb4_unicode_ci PATH '$')) ids"
            ),
            _ => attention_for_runs!("SELECT value FROM json_each($3)"),
        };
        let threshold = self.workflow_task_lost_lease_attention_threshold;
        let ids = serde_json::to_string(run_ids)?;
        let mut attention = BTreeMap::new();
        for row in Self::query(sql)
            .bind(self.namespace.as_ref())
            .bind(threshold)
            .bind(ids.as_str())
            .fetch_all(&mut *connection)
            .await?
        {
            let run_id = DB::string(&row, "workflow_run_id")?;
            if let Entry::Vacant(slot) = attention.entry(run_id) {
                slot.insert(Self::attention_value(&row, "id", threshold)?);
            }
        }
        Ok(attention)
    }

    /// One run's `task_attention` from its first qualifying task row.
    pub(super) fn attention_value(row: &DB::Row, task_id: &str, threshold: i64) -> Result<Value> {
        if let Some(error) = DB::optional_string(row, "last_claim_error")? {
            let kind = DB::string(row, "task_type")?;
            return Ok(json!({
                "reason": "task_hand_out_failed",
                "message": format!("The Server can't hand out the {kind} task. {error}"),
                "task_id": DB::string(row, task_id)?,
                "task_type": kind,
                "last_failed_at": json_time(DB::optional_instant(row, "last_claim_failed_at")?),
                "next_try_at": json_time(DB::optional_instant(row, "available_at")?),
                "next_step": HAND_OUT_NEXT_STEP,
            }));
        }
        if let Some(since) = DB::optional_instant(row, "blocked_since")? {
            let payload = DB::optional_document_row(row, "payload")?.unwrap_or(Value::Null);
            let waits = DB::string(row, "status")? == "ready";
            return Ok(json!({
                "reason": "workflow_replay_blocked",
                "message": DB::optional_string(row, "last_error")?,
                "failure_type": payload["failure_type"],
                "blocked_since": json_time(Some(since)),
                "consecutive": payload[super::task_failures::CONSECUTIVE_FAULTS],
                "workflow_task_id": DB::string(row, task_id)?,
                "next_try_at": json_time(DB::optional_instant(row, "available_at")?.filter(|_| waits)),
                "next_step": BLOCKED_NEXT_STEP,
            }));
        }
        Ok(json!({
            "reason": "workflow_task_lease_lost",
            "consecutive": DB::number(row, "lost_lease_count")?,
            "threshold": threshold,
            "workflow_task_id": DB::string(row, task_id)?,
            "last_lease_lost_at": json_time(DB::optional_instant(row, "last_lease_lost_at")?),
        }))
    }

    pub(super) async fn task_attention_for_run(
        &self,
        connection: &mut DB::Connection,
        run_id: &str,
    ) -> Result<Value> {
        Ok(self
            .task_attention_for_runs(connection, &[run_id.to_owned()])
            .await?
            .remove(run_id)
            .unwrap_or(Value::Null))
    }

    pub(super) async fn task_attention_metrics(&self) -> Result<TaskAttentionMetrics> {
        let threshold = self.workflow_task_lost_lease_attention_threshold;
        let counts = concat!(
            "WITH open_task_losses AS (SELECT r.id AS run_id,t.lost_lease_count AS losses,COALESCE(t.last_claim_failed_at,t.blocked_since) AS blocked_since",
            open_tasks!(),
            " AND (t.lost_lease_count > 0 OR t.blocked_since IS NOT NULL OR t.last_claim_error IS NOT NULL)) ",
            "SELECT COUNT(DISTINCT CASE WHEN blocked_since IS NOT NULL OR losses >= $2 THEN run_id END) AS runs,",
            "COUNT(CASE WHEN losses >= $3 THEN 1 END) AS tasks,",
            "COALESCE(MAX(losses),0) AS max_losses FROM open_task_losses"
        );
        let row = Self::query(counts)
            .bind(self.namespace.as_ref())
            .bind(threshold)
            .bind(threshold)
            .fetch_one(&self.pool)
            .await?;
        Ok(TaskAttentionMetrics {
            runs: DB::number(&row, "runs")?,
            tasks: DB::number(&row, "tasks")?,
            max_losses: DB::number(&row, "max_losses")?,
        })
    }
}
