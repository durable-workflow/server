//! The history that a query and an update validation replay (Server #2345).
//!
//! Both read a run up to a fixed end and change nothing, so a worker reads
//! that history as it reads a workflow task's: a first page with the task,
//! the rest page by page, and only the events after the ones it still has.
use super::{Result, history_pages::HistoryPages, sticky_execution};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// A signal's late `workflow_sequence`, once its application is in the
/// history through `$3` (Server #1922).
pub(super) const APPLIED_SIGNAL_SQL: &str = "SELECT s.workflow_sequence FROM workflow_signal_records s WHERE s.id=$1 AND s.workflow_run_id=$2 AND s.workflow_sequence IS NOT NULL AND EXISTS (SELECT 1 FROM workflow_history_events e WHERE e.workflow_run_id=s.workflow_run_id AND e.event_type='SignalApplied' AND e.workflow_command_id=s.workflow_command_id AND e.sequence<=$3)";

/// What the worker's request says about pages.
#[derive(Clone, Copy)]
pub(super) struct PageRequest {
    size: i64,
    encoding: Option<&'static str>,
}

impl PageRequest {
    pub(super) fn read(body: &Value, pages: HistoryPages) -> Result<Self> {
        Ok(Self {
            size: pages.size(super::history_pages::requested_size(body)?),
            encoding: super::history_pages::requested(body)?,
        })
    }
}

/// One task's part of its run's history.
#[derive(Clone, Copy)]
pub(super) struct Extent<'a> {
    pub(super) run_id: &'a str,
    pub(super) namespace: &'a str,
    pub(super) after: i64,
    pub(super) through: i64,
}

store_methods! {
    /// Writes one page of `extent` into `answer`, as a workflow task's page.
    pub(super) async fn write_replay_page(
        connection: &mut DB::Connection, extent: Extent<'_>, request: PageRequest, answer: &mut Value,
    ) -> Result<()> {
        let (mut events, next) = Self::task_history_page_through(
            connection, extent.run_id, extent.after, request.size, extent.through, Some(extent.namespace)).await?;
        Self::with_applied_signal_sequences(connection, extent.run_id, &mut events, extent.through).await?;
        answer["history_events"] = json!(events);
        answer["next_history_page_token"] = json!(next.map(super::history_pages::encode_cursor));
        super::history_pages::compress(answer, request.encoding)
    }

    /// The event through which this worker still has the run, as it said when
    /// it completed the run's last workflow task (Server #1181). `0`: it reads
    /// from the first event. `None`: it doesn't take a part of a history.
    pub(super) async fn kept_through(
        connection: &mut DB::Connection, worker: &DB::Row, run_id: &str, mode: Option<&str>, last: i64,
    ) -> Result<Option<i64>> {
        let capabilities = DB::optional_document_row(worker, "capabilities")?;
        let manifest = DB::optional_document_row(worker, "capability_manifest")?;
        if !sticky_execution::takes_suffixes(capabilities.as_ref())
            || !sticky_execution::registration_supports(capabilities.as_ref(), manifest.as_ref(), sticky_execution::CAPABILITY)
        {
            return Ok(None);
        }
        if mode != Some(sticky_execution::STICKY_HIT_EXPECTED) {
            return Ok(Some(0));
        }
        let completed = Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' AND lease_owner=$2 \
            AND leased_at=(SELECT MAX(leased_at) FROM workflow_tasks WHERE workflow_run_id=$3 AND task_type='workflow' AND status='completed' AND lease_owner=$4)")
            .bind(run_id).bind(DB::string(worker, "worker_id")?.as_str())
            .bind(run_id).bind(DB::string(worker, "worker_id")?.as_str()).fetch_all(connection).await?;
        // Of several at the same time the latest one kept the most.
        let kept = completed.iter().map(|row| DB::optional_document_row(row, "payload")).collect::<Result<Vec<_>>>()?;
        Ok(Some(kept.into_iter().flatten()
            .filter_map(|payload| payload[sticky_execution::CACHED_THROUGH_KEY].as_i64()).max()
            .filter(|through| (1..=last).contains(through))
            .unwrap_or(0)))
    }

    /// Fixes what a query or validation of `run` replays, at its claim.
    pub(super) async fn fix_replay_extent(
        connection: &mut DB::Connection, worker: &DB::Row, run: &DB::Row, through: i64, at: DateTime<Utc>, task: &mut Value,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        let mode = sticky_execution::claim_mode(DB::optional_string(run, "sticky_worker_id")?.as_deref(),
            DB::optional_instant(run, "sticky_until")?, &DB::string(worker, "worker_id")?, at);
        task["last_history_sequence"] = json!(through);
        task["sticky_replay_mode"] = json!(mode);
        for field in ["history_after_sequence", "history_last_sequence"] {
            task.as_object_mut().expect("a task").shift_remove(field);
        }
        if let Some(after) = Self::kept_through(connection, worker, &run_id, Some(mode), through).await? {
            task["history_after_sequence"] = json!(after);
            task["history_last_sequence"] = json!(through);
        }
        Ok(())
    }
}
