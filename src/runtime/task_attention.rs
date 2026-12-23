//! What an operator has to look at: workflow tasks that lose their lease again
//! and again before completing, and runs that no worker can replay.
use super::{
    Result, backend::Backend, store::Store, task_queues::json_time, transaction::Transaction,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, btree_map::Entry};

pub(super) const DEFAULT_THRESHOLD: i64 = 3;
pub(super) const VISIBILITY_FILTER_CAPABILITY: &str = "task_attention_workflow_list";

const BLOCKED_NEXT_STEP: &str = "Run a worker with code that can replay this run, for example by rolling back the last change. \
    The Server tries again by itself; repairing the run tries at once.";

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
         AND t.task_type='workflow' AND t.status IN ('ready','leased')")
    };
}

/// Which open workflow tasks `t` need attention: one that lost its lease at
/// least the threshold times, and one that no worker could replay.
macro_rules! needs_attention {
    ($threshold:literal) => {
        concat!("(t.blocked_since IS NOT NULL OR t.lost_lease_count >= ", $threshold, ")")
    };
}

/// What [`Store::attention_value`] reads besides the task's ID.
macro_rules! attention_columns {
    () => { "t.lost_lease_count,t.last_lease_lost_at,t.blocked_since,t.last_error,t.available_at,t.status,t.payload" };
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
            "WITH open_task_losses AS (SELECT r.id AS run_id,t.lost_lease_count AS losses,t.blocked_since",
            open_tasks!(),
            " AND (t.lost_lease_count > 0 OR t.blocked_since IS NOT NULL)) ",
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
