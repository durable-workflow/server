//! Child workflow calls of a run imported from Workflow (Server #2037).
//!
//! An export has a run's child links and history, but not the call rows this
//! Server keeps for them. The child runs come in bundles of their own. The
//! import takes a child first and its parent after it, so a child may close
//! or continue as new here before its parent arrives. The parent's import
//! catches up with what the child did.
use super::children::ChildResolution;
use super::workflow_import::{list, text, TargetRefusal};
use super::php_value::Php;
use super::transaction::Transaction;
use super::{workflow_import, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const CLOSED: [(&str, &str); 4] = [("ChildRunCompleted", "completed"), ("ChildRunFailed", "failed"),
    ("ChildRunCancelled", "cancelled"), ("ChildRunTerminated", "terminated")];

/// A child run an open run still waits for: its workflow and its run.
pub(crate) type OpenChild = (String, String);

/// The child runs that the bundle's history starts and doesn't close.
pub(super) fn open_children(bundle: &Php) -> Vec<OpenChild> {
    let mut open: BTreeMap<i64, OpenChild> = BTreeMap::new();
    for event in list(bundle.get("history_events")) {
        let field = |name: &str| event.at(&["payload", name]);
        let (Some(kind), Some(sequence)) = (text(event.get("type")), workflow_import::int(field("sequence"))) else { continue };
        if kind == "ChildWorkflowScheduled" {
            let id = |name: &str| text(field(name)).unwrap_or_default().to_owned();
            open.insert(sequence, (id("child_workflow_instance_id"), id("child_workflow_run_id")));
        } else if CLOSED.iter().any(|(closed, _)| *closed == kind) {
            open.remove(&sequence);
        }
    }
    open.into_values().collect()
}

store_methods! {
    /// An open run needs its open children here first. Without them nothing
    /// could ever resolve its calls.
    pub(super) async fn open_child_refusal(
        connection: &mut DB::Connection,
        children: &[OpenChild],
        namespace: &str,
    ) -> Result<Option<TargetRefusal>> {
        for (workflow, run) in children {
            let found = Self::query("SELECT id FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
                .bind(run).bind(workflow).bind(namespace).fetch_optional(&mut *connection).await?;
            if found.is_none() {
                return Ok(Some(TargetRefusal {
                    rule: "open_run.child_not_imported",
                    message: format!("The open run waits for its child workflow [{workflow}], and that child's run [{run}] isn't in this namespace. Import the child run first, then import this run."),
                }));
            }
        }
        Ok(None)
    }

    /// Writes the call row for each child the run's history starts, and gives
    /// its links what the export's links leave out. A call that has a row
    /// keeps it, so this can also complete a run an older Server imported.
    pub(super) async fn write_imported_child_calls(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        let events = Self::query("SELECT event_type,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('ChildWorkflowScheduled','ChildRunCompleted','ChildRunFailed','ChildRunCancelled','ChildRunTerminated') ORDER BY sequence")
            .bind(run_id).fetch_all(&mut **tx).await?;
        let mut calls: BTreeMap<i64, (Value, DateTime<Utc>, Option<(&str, Value, DateTime<Utc>)>)> = BTreeMap::new();
        for event in &events {
            let payload = DB::document_row(event, "payload")?;
            let at = DB::instant(event, "recorded_at")?;
            let Some(sequence) = payload["sequence"].as_i64() else { continue };
            let kind = DB::string(event, "event_type")?;
            match CLOSED.iter().find(|(closed, _)| *closed == kind) {
                None => { calls.insert(sequence, (payload, at, None)); }
                Some((_, status)) => {
                    if let Some(call) = calls.get_mut(&sequence) {
                        call.2 = Some((status, payload, at));
                    }
                }
            }
        }
        if calls.is_empty() {
            return Ok(());
        }
        let run = Self::query("SELECT workflow_instance_id,queue FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await?;
        let instance = DB::string(&run, "workflow_instance_id")?;
        for (sequence, (call, scheduled, closed)) in calls {
            let known = Self::query("SELECT id FROM workflow_child_calls WHERE parent_workflow_run_id=$1 AND sequence=$2")
                .bind(run_id).bind(sequence).fetch_optional(&mut **tx).await?;
            if known.is_some() {
                continue;
            }
            let field = |name: &str| call[name].as_str().map(str::to_owned);
            let child_run = field("child_workflow_run_id");
            let child = Self::query("SELECT queue,arguments FROM workflow_runs WHERE id=$1")
                .bind(child_run.as_deref()).fetch_optional(&mut **tx).await?;
            let (queue, arguments) = match &child {
                Some(child) => (DB::optional_string(child, "queue")?, DB::optional_string(child, "arguments")?),
                None => (DB::optional_string(&run, "queue")?, None),
            };
            let kind = field("child_workflow_type").unwrap_or_default();
            let class = field("child_workflow_class").unwrap_or_else(|| kind.clone());
            let parent_close = field("parent_close_policy").unwrap_or_else(|| "abandon".into());
            let cancellation = field("cancellation_policy").unwrap_or_else(|| "abandon".into());
            let metadata = json!({"child_call_id":call["child_call_id"],"attempt_count":1,"cancellation_policy":cancellation});
            let (status, closed_at) = closed.as_ref().map_or(("started", None), |(status, _, at)| (*status, Some(*at)));
            let failure = closed.as_ref().and_then(|(_, payload, _)| payload["failure_id"].as_str());
            Self::query("INSERT INTO workflow_child_calls(parent_workflow_run_id,parent_workflow_instance_id,sequence,child_workflow_type,child_workflow_class,resolved_child_instance_id,resolved_child_run_id,parent_close_policy,cancellation_propagation,queue,status,failure_reference,closed_reason,scheduled_at,started_at,closed_at,arguments,metadata,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,($9<>'abandon'),$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)")
                .bind(run_id).bind(&instance).bind(sequence).bind(&kind).bind(&class)
                .bind(field("child_workflow_instance_id").as_deref()).bind(child_run.as_deref()).bind(&parent_close).bind(&cancellation)
                .bind(queue.as_deref()).bind(status).bind(failure).bind(closed_at.map(|_| status))
                .bind(DB::bind_time(scheduled)).bind(DB::bind_time(scheduled)).bind(DB::optional_time(closed_at))
                .bind(DB::document(&json!({"payload":arguments}))).bind(DB::document(&metadata))
                .bind(DB::bind_time(scheduled)).bind(DB::bind_time(closed_at.unwrap_or(scheduled))).execute(&mut **tx).await?;
            let group = call.get("parallel_group_path").filter(|path| path.as_array().is_some_and(|path| !path.is_empty()));
            Self::query("UPDATE workflow_links SET parent_close_policy=$1,parallel_group_path=$2 WHERE parent_workflow_run_id=$3 AND sequence=$4 AND link_type='child_workflow'")
                .bind(&parent_close).bind(group.map(DB::document)).bind(run_id).bind(sequence).execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// Gives the imported run what its children did here before it arrived:
    /// each run a child continued into, then each child's result, in the
    /// order they closed.
    pub(super) async fn catch_up_with_children(tx: &mut Transaction<'_, DB>, children: &[OpenChild]) -> Result<()> {
        let mut closed = Vec::new();
        for (_, first) in children {
            let mut run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(first).fetch_one(&mut **tx).await?;
            while DB::optional_string(&run, "closed_reason")?.as_deref() == Some("continued") {
                let old = DB::string(&run, "id")?;
                let event = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowContinuedAsNew' ORDER BY sequence DESC LIMIT 1")
                    .bind(&old).fetch_one(&mut **tx).await?;
                let next = DB::document_row(&event, "payload")?["continued_to_run_id"].as_str().unwrap_or_default().to_owned();
                run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&next).fetch_one(&mut **tx).await?;
                Self::continue_child_links(tx, &old, &next, DB::number(&run, "run_number")?, &DB::string(&run, "workflow_class")?,
                    &DB::string(&run, "workflow_type")?, DB::instant(&run, "started_at")?).await?;
            }
            if let Some(at) = DB::optional_instant(&run, "closed_at")? {
                closed.push((at, run));
            }
        }
        closed.sort_by_key(|(at, _)| *at);
        for (at, run) in closed {
            let status = DB::string(&run, "status")?;
            if status == "completed" {
                let output = DB::optional_string(&run, "output")?.unwrap_or_default();
                Self::resolve_child(tx, &run, ChildResolution::Completed(&output), at).await?;
                continue;
            }
            // The event that closed the run holds what its parent records.
            let event = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('WorkflowFailed','WorkflowTimedOut','WorkflowCancelled','WorkflowTerminated') ORDER BY sequence DESC LIMIT 1")
                .bind(DB::string(&run, "id")?).fetch_one(&mut **tx).await?;
            let failure = DB::document_row(&event, "payload")?;
            let resolution = match status.as_str() {
                "cancelled" => ChildResolution::Cancelled(&failure),
                "terminated" => ChildResolution::Terminated(&failure),
                _ => ChildResolution::Failed(&failure),
            };
            Self::resolve_child(tx, &run, resolution, at).await?;
        }
        Ok(())
    }
}
