//! Takes back a signal that the workflow can't read (Server #2331).
//!
//! The Server applies a signal when it hands out a workflow task, and only the
//! worker learns whether the arguments fit the workflow. If they don't, the
//! worker reports [`UNFIT`], and the run goes on as if the signal hadn't come.
//!
//! One `SignalRejected` names the events that no longer count, in [`WITHDRAWN`]:
//! the signal's receipt and application, and the time limit and the race that
//! it ended.
//!
//! What the workflow did after it took the signal can't be taken back. Such a
//! signal stays, and the run waits for a worker that can read it.
use crate::runtime::transaction::Transaction;
use crate::runtime::withdrawn_events::{UNFIT, WITHDRAWN, withdrawn};
use crate::runtime::{Result, text};
use serde_json::{Value, json};

/// What the Server records for a workflow task when it applies and rejects messages.
const APPLICATION: [&str; 6] =
    ["SignalApplied", "UpdateApplied", "TimerCancelled", "SelectionResolved", "MessageCursorAdvanced", "SignalRejected"];
const EVENTS_SINCE: &str = "SELECT e.id,e.sequence,e.event_type,e.payload,CASE WHEN t.task_type='workflow' THEN 1 ELSE 0 END AS by_workflow FROM workflow_history_events e LEFT JOIN workflow_tasks t ON t.id=e.workflow_task_id WHERE e.workflow_run_id=$1 AND e.sequence>$2 ORDER BY e.sequence";
const RECEIPT: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=$2 AND event_type='SignalReceived'";
const RESERVED_WAIT: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_command_id=$2 AND event_type='SignalReceived'";

struct Event {
    id: String,
    sequence: i64,
    kind: String,
    payload: Value,
    by_workflow: bool,
}

impl Event {
    fn is_message(&self) -> bool {
        matches!(self.kind.as_str(), "SignalApplied" | "UpdateApplied")
    }
}

store_methods! {
    /// Takes back the signal that was received at this place in the history,
    /// and returns its ID if that was still possible. If the signal ended a wait,
    /// the messages applied after it go back, too: the next task applies them
    /// again, in the same order, to the waits that are then open.
    pub(in crate::runtime) async fn withdraw_signal(tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, received: i64) -> Result<Option<Value>> {
        let Some(receipt) = Self::query(RECEIPT).bind(run_id).bind(received).fetch_optional(&mut **tx).await? else { return Ok(None) };
        let signal = DB::document_row(&receipt, "payload")?["signal_id"].clone();
        // A task that finished has read what it was handed out with.
        let finished = Self::finished_claim(tx, run_id).await?.unwrap_or(0);
        let mut events = Vec::new();
        for row in Self::query(EVENTS_SINCE).bind(run_id).bind(finished).fetch_all(&mut **tx).await? {
            events.push(Event { id: DB::string(&row, "id")?, sequence: DB::number(&row, "sequence")?, kind: DB::string(&row, "event_type")?,
                payload: DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null), by_workflow: DB::number(&row, "by_workflow")? == 1 });
        }
        let gone = withdrawn(events.iter().map(|event| (event.kind.as_str(), &event.payload)));
        events.retain(|event| !gone.contains(&event.sequence));
        let Some(first) = events.iter().position(|event| event.kind == "SignalApplied" && event.payload["signal_id"] == signal) else {
            return Ok(None);
        };
        if events[first..].iter().any(|event| event.by_workflow && !APPLICATION.contains(&event.kind.as_str())) {
            return Ok(None);
        }
        let ended_wait = events[first].payload["signal_wait_id"].is_string();
        let messages: Vec<&Event> = events[first..].iter().filter(|event| event.is_message()).take(if ended_wait { usize::MAX } else { 1 }).collect();
        let waits: Vec<&str> = messages.iter().filter_map(|event| event.payload["signal_wait_id"].as_str()).collect();
        let limits: Vec<&Event> = events.iter().filter(|event| event.kind == "TimerCancelled" && event.payload["timer_kind"] == "signal_timeout"
            && event.payload["signal_wait_id"].as_str().is_some_and(|wait| waits.contains(&wait))).collect();
        let races: Vec<&Event> = events.iter().filter(|event| event.kind == "SelectionResolved"
            && messages.iter().any(|message| event.payload["resolution_event_id"] == message.id.as_str())).collect();

        for message in messages.iter().filter(|message| message.payload["signal_id"] != signal || message.kind == "UpdateApplied") {
            Self::return_message(tx, run_id, message).await?;
        }
        for limit in &limits {
            let timer = text(&limit.payload, "timer_id")?;
            Self::query("UPDATE workflow_run_timers SET status='pending' WHERE id=$1").bind(timer).execute(&mut **tx).await?;
            Self::query(DB::REOPEN_TIMER_TASK_SQL).bind(run_id).bind(timer).execute(&mut **tx).await?;
        }
        let mut sequences: Vec<i64> = [&messages, &limits, &races].into_iter().flatten().map(|event| event.sequence).chain([received]).collect();
        sequences.sort_unstable();
        let record = Self::query("SELECT id,workflow_command_id,signal_name,signal_wait_id,command_sequence FROM workflow_signal_records WHERE workflow_run_id=$1 AND id=$2")
            .bind(run_id).bind(signal.as_str().unwrap_or_default()).fetch_one(&mut **tx).await?;
        Self::reject_signal(tx, run_id, &record, "rejected_invalid_arguments", UNFIT, json!({ (WITHDRAWN): sequences }), Some(task_id)).await?;
        tx.forget_history();
        for race in races {
            let since = events.iter().filter(|event| event.sequence > race.sequence).map(|event| (event.kind.as_str(), event.id.as_str(), &event.payload));
            Self::settle_race_again(tx, run_id, &race.payload["selection_group_id"], since).await?;
        }
        Ok(Some(signal))
    }

    /// The message waits for a task again, as before it was applied.
    async fn return_message(tx: &mut Transaction<'_, DB>, run_id: &str, message: &Event) -> Result<()> {
        let command = text(&message.payload, "workflow_command_id")?;
        if message.kind == "SignalApplied" {
            let receipt = Self::query(RESERVED_WAIT).bind(run_id).bind(command).fetch_one(&mut **tx).await?;
            Self::query("UPDATE workflow_signal_records SET status='received',signal_wait_id=$1,workflow_sequence=NULL,applied_at=NULL,closed_at=NULL WHERE id=$2")
                .bind(DB::document_row(&receipt, "payload")?["signal_wait_id"].as_str()).bind(text(&message.payload, "signal_id")?)
                .execute(&mut **tx).await?;
        } else {
            let update = text(&message.payload, "update_id")?;
            Self::query("UPDATE workflow_updates SET workflow_sequence=NULL,applied_at=NULL WHERE id=$1").bind(update).execute(&mut **tx).await?;
            Self::query("UPDATE workflow_run_waits SET task_id=NULL,task_type=NULL,task_status=NULL,task_backed=FALSE WHERE workflow_run_id=$1 AND wait_id=$2 AND kind='update' AND status='open'")
                .bind(run_id).bind(format!("update:{update}")).execute(&mut **tx).await?;
        }
        Self::query("UPDATE workflow_commands SET applied_at=NULL WHERE id=$1").bind(command).execute(&mut **tx).await?;
        Ok(())
    }
}
