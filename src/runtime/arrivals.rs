//! The signals and updates that wait for a run's next workflow task.
//!
//! When the Server hands out a workflow task, it first applies everything that
//! arrived before, in the order in which it arrived (Server #2166): one
//! `SignalApplied` or `UpdateApplied` each. The worker finds them in its
//! history, so one task sees a signal, an update and a step's result together,
//! whatever woke the run. The worker answers each update in its completion.
//!
//! Four things stay where they are, and a later task applies them:
//! - a signal that nothing in the run takes yet;
//! - a signal for a wait that a requested cancellation is about to end;
//! - what arrived after a time limit, while an earlier message can still end
//!   that wait in time (Server #2109);
//! - an update that this worker has no handler for, and what arrived after it.
mod withdrawal;

use super::claims::SEEN_THROUGH;
use super::follow_up_census::{MessageCensus, OPEN_WORKFLOW_TASKS_SQL};
use super::store::now;
use super::transaction::Transaction;
use super::wait_history::Waits;
use super::{Result, wire};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::sync::Arc;

/// The most messages that one task applies. The rest waits for the next task,
/// so that a flood doesn't hold the transition lock for long. Measured with a
/// condition for each message (#2205): a completion with 200 of them stays
/// under a second on every database, one with 400 doesn't. With 100, the whole
/// flood takes one and a half times to twice as long.
pub(super) const MESSAGES_PER_TASK: usize = if cfg!(test) { 5 } else { 200 };
const SIGNALS: &str = "SELECT s.id,s.workflow_command_id,s.signal_name,s.signal_wait_id,s.command_sequence,s.received_at,c.message_sequence FROM workflow_signal_records s JOIN workflow_commands c ON c.id=s.workflow_command_id AND c.workflow_instance_id=s.workflow_instance_id WHERE s.workflow_run_id=$1 AND s.status='received' AND s.closed_at IS NULL ORDER BY CASE WHEN s.command_sequence IS NULL THEN 1 ELSE 0 END,s.command_sequence,s.received_at,s.id";
const UPDATES: &str = "SELECT u.id,u.workflow_command_id,u.update_name,u.command_sequence,u.accepted_at,u.applied_at,c.message_sequence FROM workflow_updates u JOIN workflow_commands c ON c.id=u.workflow_command_id AND c.workflow_instance_id=u.workflow_instance_id WHERE u.workflow_run_id=$1 AND u.status='accepted' ORDER BY CASE WHEN u.command_sequence IS NULL THEN 1 ELSE 0 END,u.command_sequence,u.accepted_at,u.id";

enum Kind {
    Signal { wait_id: Option<String> },
    /// `applied`: a task applied it, and its answer is still to come.
    Update { applied: bool },
}

pub(super) struct Message {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) arrived_at: Option<DateTime<Utc>>,
    command_id: String,
    command_sequence: Option<i64>,
    /// Its place in the instance's message stream. An import may lack it.
    position: Option<i64>,
    kind: Kind,
}

/// What a run takes signals with: its waits, and the signals its workflow
/// declares a handler for.
struct Takes {
    waits: Arc<Waits>,
    declared: Vec<String>,
}

impl Takes {
    fn signal(&self, message: &Message, wait_id: Option<&str>) -> bool {
        !self.waits.signal_held(&message.name)
            && (self.waits.signal_wait(&message.name, wait_id).is_some()
                || self.waits.any_open_condition()
                || self.waits.cancelled_after(&message.id)
                || self.declared.contains(&message.name))
    }
}

store_methods! {
    /// The run's waiting messages, in the order in which they arrived.
    async fn waiting_messages(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Vec<Message>> {
        let mut messages = Vec::new();
        for row in Self::query(SIGNALS).bind(run_id).fetch_all(&mut **tx).await? {
            let kind = Kind::Signal { wait_id: DB::optional_string(&row, "signal_wait_id")? };
            messages.push(Self::message(&row, "signal_name", "received_at", kind)?);
        }
        for row in Self::query(UPDATES).bind(run_id).fetch_all(&mut **tx).await? {
            let kind = Kind::Update { applied: DB::optional_instant(&row, "applied_at")?.is_some() };
            messages.push(Self::message(&row, "update_name", "accepted_at", kind)?);
        }
        messages.sort_by(|a, b| {
            let place = |message: &Message| (message.command_sequence.is_none(), message.command_sequence, message.arrived_at);
            place(a).cmp(&place(b)).then_with(|| a.id.cmp(&b.id))
        });
        Ok(messages)
    }

    fn message(row: &DB::Row, name: &str, arrived_at: &str, kind: Kind) -> Result<Message> {
        Ok(Message {
            id: DB::string(row, "id")?,
            name: DB::string(row, name)?,
            arrived_at: DB::optional_instant(row, arrived_at)?,
            command_id: DB::string(row, "workflow_command_id")?,
            command_sequence: DB::optional_number(row, "command_sequence")?,
            position: DB::optional_number(row, "message_sequence")?,
            kind,
        })
    }

    /// `worker`: the signals its registration declares count as well. Until
    /// the run's first completion binds a contract, they are the only ones.
    async fn takes(tx: &mut Transaction<'_, DB>, run_id: &str, worker: Option<(&DB::Row, &str)>) -> Result<Takes> {
        let mut declared = Self::declared_signals(tx, run_id).await?.unwrap_or_default();
        if let Some((worker, workflow_type)) = worker {
            let contracts = DB::optional_document_row(worker, "workflow_command_contracts")?.unwrap_or(Value::Null);
            declared.extend(contracts[workflow_type]["signals"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        }
        Ok(Takes { waits: Self::waits(tx, run_id).await?, declared })
    }

    /// The first message that the run's next task applies or answers. `after_turn`:
    /// an applied update that the recorded task left open waits for a scope's
    /// delivery, which wakes the run (Server #2306).
    async fn next_message(tx: &mut Transaction<'_, DB>, run_id: &str, after_turn: bool) -> Result<Option<Message>> {
        let messages = Self::waiting_messages(tx, run_id).await?;
        let (mut takes, mut held) = (None, None);
        for message in messages {
            let due = match &message.kind {
                Kind::Update { applied: true } => !after_turn,
                Kind::Update { applied: false } => {
                    if held.is_none() {
                        held = Some(Self::updates_held(tx, run_id).await?);
                    }
                    held == Some(false)
                }
                Kind::Signal { wait_id } => {
                    if takes.is_none() {
                        takes = Some(Self::takes(tx, run_id, None).await?);
                    }
                    takes.as_ref().is_some_and(|takes: &Takes| takes.signal(&message, wait_id.as_deref()))
                }
            };
            if due {
                return Ok(Some(message));
            }
        }
        Ok(None)
    }

    /// A signal that arrived after the run's open task was handed out, and
    /// that the run takes. A close waits for it.
    pub(super) async fn waiting_signal(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<Message>> {
        let messages = Self::waiting_messages(tx, run_id).await?;
        if !messages.iter().any(|message| matches!(message.kind, Kind::Signal { .. })) {
            return Ok(None);
        }
        let takes = Self::takes(tx, run_id, None).await?;
        Ok(messages.into_iter().find(|message| match &message.kind {
            Kind::Signal { wait_id } => takes.signal(message, wait_id.as_deref()),
            Kind::Update { .. } => false,
        }))
    }

    /// Creates the workflow task for the run's next message, unless a task is
    /// open: that one applies the message when it is handed out, or its
    /// completion comes here. The run is known to be open. `after_turn`: a
    /// workflow task of the run was just recorded.
    pub(super) async fn enqueue_next_message(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        census: Option<MessageCensus>,
        after_turn: bool,
    ) -> Result<Option<String>> {
        // Server #1683: a completion's follow-up census already counted the
        // open tasks and found whether a message waits.
        let mut open = match census {
            Some(census) => census.open_workflow_tasks,
            None => Self::scalar(OPEN_WORKFLOW_TASKS_SQL).bind(run_id).fetch_one(&mut **tx).await?,
        };
        if open != 0 && after_turn {
            open -= Self::close_message_tasks(tx, run_id).await?;
        }
        if open != 0 {
            return Ok(None);
        }
        // Server #2109: a due timer whose wait nothing decides any more
        // fires before a later message gets its task.
        let at = now();
        if match census {
            Some(census) => census.overdue_timers,
            None => Self::has_overdue_timer(tx, run_id, at).await?,
        } && Box::pin(Self::settle_due_timers(tx, run_id, at)).await?
        {
            return Self::ready_turn(tx, run_id).await;
        }
        if census.is_some_and(|census| !census.accepted_updates && !census.received_signals) {
            return Ok(None);
        }
        let Some(message) = Self::next_message(tx, run_id, after_turn).await? else { return Ok(None) };
        match message.kind {
            Kind::Update { .. } => Self::create_update_task(tx, run_id, queue, &message.id, &message.command_id).await,
            Kind::Signal { .. } => Self::create_task(tx, run_id, queue, "workflow", json!({
                "workflow_wait_kind": "signal", "open_wait_id": format!("signal-application:{}", message.id),
                "resume_source_kind": "workflow_signal", "resume_source_id": message.id,
                "workflow_signal_id": message.id, "signal_name": message.name, "workflow_command_id": message.command_id,
            })).await,
        }.map(Some)
    }

    /// Applies what arrived before this task is handed out, and returns the
    /// IDs of the recorded applications.
    pub(super) async fn apply_arrivals(
        tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, worker: &DB::Row,
    ) -> Result<Vec<String>> {
        let run_id = DB::string(run, "id")?;
        let messages = Self::waiting_messages(tx, &run_id).await?;
        if messages.iter().all(|message| matches!(message.kind, Kind::Update { applied: true, .. })) {
            return Ok(Vec::new());
        }
        let workflow_type = DB::string(run, "workflow_type")?;
        let held = messages.iter().any(|message| matches!(message.kind, Kind::Update { applied: false, .. }))
            && Self::updates_held(tx, &run_id).await?;
        let task_id = DB::string(task, "id")?;
        let (mut takes, mut limit, mut step) = (None, None, None);
        let (mut events, mut position) = (Vec::new(), None);
        for message in messages {
            match &message.kind {
                Kind::Update { applied: true, .. } => continue,
                Kind::Update { .. } if held => continue,
                _ => {}
            }
            if limit.is_none() {
                limit = Some(Self::due_timers(tx, &run_id, now()).await?.first().map(|timer| DB::instant(timer, "fire_at")).transpose()?);
            }
            // The earliest time limit that something still has to decide.
            if limit.flatten().is_some_and(|limit| message.arrived_at.is_some_and(|arrived_at| limit <= arrived_at)) {
                break;
            }
            if events.len() == MESSAGES_PER_TASK {
                break;
            }
            let event = match &message.kind {
                Kind::Update { .. } => {
                    let arguments = Self::update_arguments(&mut **tx, &message.id).await?;
                    if !Self::update_worker_supported(worker, &workflow_type, &message.name, super::updates::protected_update_arguments(&arguments))? {
                        break;
                    }
                    let sequence = match step {
                        Some(sequence) => sequence,
                        None => Self::authored_sequence(tx, &run_id).await? + 1,
                    };
                    step = Some(sequence);
                    Self::apply_update(tx, run, &task_id, &message, &arguments, sequence).await?
                }
                Kind::Signal { wait_id } => {
                    if takes.is_none() {
                        takes = Some(Self::takes(tx, &run_id, Some((worker, &workflow_type))).await?);
                    }
                    let took = takes.as_ref().expect("read above");
                    if !took.signal(&message, wait_id.as_deref()) {
                        continue;
                    }
                    let wait = took.waits.signal_wait(&message.name, wait_id.as_deref())
                        .map(|wait| (wait.id.clone(), wait.sequence, took.waits.signal_opening(&message.name, &wait.id)));
                    let event = Self::apply_signal(tx, run, &task_id, &message, wait_id.as_deref(), wait.as_ref()).await?;
                    if wait.is_some() {
                        // That wait has ended, and maybe others of its race.
                        takes = None;
                        limit = None;
                    }
                    event
                }
            };
            events.push(event);
            position = position.max(message.position);
        }
        if let Some(position) = position {
            Self::advance_message_cursor(tx, run, &task_id, position).await?;
        }
        Ok(events)
    }

    /// `wait`: the signal wait that takes it, with its workflow sequence. A
    /// signal that a handler or a condition reads has none.
    async fn apply_signal(
        tx: &mut Transaction<'_, DB>, run: &DB::Row, task_id: &str, message: &Message, reserved: Option<&str>,
        wait: Option<&(String, Option<i64>, Option<&super::wait_history::Opening>)>,
    ) -> Result<String> {
        let (run_id, at) = (&DB::string(run, "id")?, now());
        let sequence = wait.and_then(|(_, sequence, _)| *sequence);
        Self::query("UPDATE workflow_commands SET applied_at=$1 WHERE id=$2").bind(DB::bind_time(at)).bind(&message.command_id)
            .execute(&mut **tx).await?;
        Self::query("UPDATE workflow_signal_records SET status='applied',signal_wait_id=$1,workflow_sequence=$2,applied_at=$3,closed_at=$4 WHERE id=$5")
            .bind(wait.map(|(id, ..)| id.as_str()).or(reserved)).bind(DB::optional_integer(sequence)).bind(DB::bind_time(at))
            .bind(DB::bind_time(at)).bind(&message.id).execute(&mut **tx).await?;
        let mut payload = json!({"workflow_command_id": message.command_id, "signal_id": message.id, "signal_name": message.name,
            SEEN_THROUGH: DB::number(run, SEEN_THROUGH)?});
        let Some((wait_id, _, opening)) = wait else {
            return Self::append_application(tx, run_id, task_id, "SignalApplied", payload, &message.command_id).await;
        };
        payload["signal_wait_id"] = json!(wait_id);
        if let Some(sequence) = sequence {
            payload["sequence"] = json!(sequence);
            Self::cancel_wait_timeout(tx, run_id, &json!({"sequence": sequence, "signal_wait_id": wait_id}), task_id, at).await?;
        }
        let group = opening.map(|opening| super::activity_metadata::payload_for_path(&opening.payload)).unwrap_or_default();
        payload.as_object_mut().expect("an object").extend(group.clone());
        let event = Self::append_application(tx, run_id, task_id, "SignalApplied", payload, &message.command_id).await?;
        Self::claim_wait_selection(tx, run_id, &group, "signal", wait_id, "SignalApplied").await?;
        Ok(event)
    }

    /// `sequence`: the workflow's next step, before which it sees the update.
    async fn apply_update(
        tx: &mut Transaction<'_, DB>, run: &DB::Row, task_id: &str, message: &Message, arguments: &str, sequence: i64,
    ) -> Result<String> {
        let (run_id, at) = (DB::string(run, "id")?, now());
        Self::query("UPDATE workflow_commands SET applied_at=$1 WHERE id=$2").bind(DB::bind_time(at)).bind(&message.command_id)
            .execute(&mut **tx).await?;
        Self::query("UPDATE workflow_updates SET workflow_sequence=$1,applied_at=$2 WHERE id=$3")
            .bind(sequence).bind(DB::bind_time(at)).bind(&message.id).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_run_waits SET task_id=$1,task_type='workflow',task_status='leased',task_backed=TRUE WHERE workflow_run_id=$2 AND wait_id=$3 AND kind='update' AND status='open'")
            .bind(task_id).bind(&run_id).bind(format!("update:{}", message.id)).execute(&mut **tx).await?;
        Self::append_application(tx, &run_id, task_id, "UpdateApplied", json!({
            "workflow_command_id": message.command_id, "update_id": message.id,
            "workflow_instance_id": DB::string(run, "workflow_instance_id")?, "workflow_run_id": run_id,
            "update_name": message.name, "sequence": sequence, "arguments": wire(arguments), SEEN_THROUGH: DB::number(run, SEEN_THROUGH)?,
        }), &message.command_id).await
    }

    /// `MessageStreamCursor::advanceCursor`: it only moves forward. An
    /// imported run's cursor is already behind every message of its export.
    pub(super) async fn advance_message_cursor(tx: &mut Transaction<'_, DB>, run: &DB::Row, task_id: &str, position: i64) -> Result<()> {
        let (run_id, previous) = (DB::string(run, "id")?, DB::number(run, "message_cursor_position")?);
        if position <= previous {
            return Ok(());
        }
        Self::query("UPDATE workflow_runs SET message_cursor_position=$1 WHERE id=$2").bind(position).bind(&run_id).execute(&mut **tx).await?;
        Self::append(tx, &run_id, "MessageCursorAdvanced", json!({
            "stream_key": format!("instance:{}", DB::string(run, "workflow_instance_id")?),
            "previous_position": previous, "new_position": position,
        }), Some(task_id), None).await
    }

    /// Closes the ready tasks that were made for a message which another task
    /// of the run applied, and returns how many. Nothing is left for them to
    /// do: the update that one was made for is answered, or it waits for a
    /// scope's delivery.
    async fn close_message_tasks(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<i64> {
        let messages = Self::waiting_messages(tx, run_id).await?;
        let mut closed = 0;
        for row in Self::query("SELECT id,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready'")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null);
            let made_for = payload["workflow_signal_id"].as_str().or_else(|| payload["workflow_update_id"].as_str());
            if made_for.is_some_and(|id| messages.iter().all(|message| message.id != id || matches!(message.kind, Kind::Update { applied: true }))) {
                Self::query("UPDATE workflow_tasks SET status='cancelled',updated_at=$1 WHERE id=$2")
                    .bind(DB::bind_time(now())).bind(DB::string(&row, "id")?).execute(&mut **tx).await?;
                closed += 1;
            }
        }
        Ok(closed)
    }

    /// They can be large, so only what applies or delivers an update reads them.
    async fn update_arguments(connection: &mut DB::Connection, update_id: &str) -> Result<String> {
        let row = Self::query("SELECT arguments FROM workflow_updates WHERE id=$1").bind(update_id).fetch_one(connection).await?;
        DB::string(&row, "arguments")
    }

    /// Whether the worker has a handler for every update that the run has
    /// applied and not answered, and for `own`, the one the task was made for.
    pub(super) async fn answers_updates(
        connection: &mut DB::Connection, worker: &DB::Row, run_id: &str, workflow_type: &str, own: Option<&str>,
    ) -> Result<bool> {
        for row in Self::query("SELECT id,update_name,applied_at FROM workflow_updates WHERE workflow_run_id=$1 AND status='accepted'")
            .bind(run_id).fetch_all(&mut *connection).await?
        {
            let id = DB::string(&row, "id")?;
            if own != Some(id.as_str()) && DB::optional_instant(&row, "applied_at")?.is_none() {
                continue;
            }
            let protected = super::updates::protected_update_arguments(&Self::update_arguments(&mut *connection, &id).await?);
            if !Self::update_worker_supported(worker, workflow_type, &DB::string(&row, "update_name")?, protected)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
