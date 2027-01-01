//! `POST /api/worker/workflow-tasks/{taskId}/cancellation-scopes/checkpoint`:
//! Server's `WorkerController::checkpointCancellationScopePrefix` and Core's
//! `DefaultWorkflowTaskBridge::checkpointCancellationScopePrefix`.
//!
//! A cooperative worker that recorded commands earlier in its turn (a side
//! effect, a version marker, a memo or search-attribute upsert, an activity,
//! timer or child, or an open wait) checkpoints them before it opens or delivers a
//! cancellation scope. The commands are applied as a completion applies them,
//! under the same claim: the task stays leased with its lease unchanged, and
//! no history event of its own is written. The task payload keeps one
//! receipt, `portable_scope_checkpoint`, which an identical retry returns
//! with `duplicate: true`.
//!
//! The receipt's `fingerprint` is a SHA-256 over the checkpointed commands.
//! It identifies a retry of the same prefix on this server. Core hashes its
//! own normalized command arrays; native hashes the validated request
//! commands, so the two servers' values differ for the same commands. No
//! client computes or compares it (Server #325).
use super::validation::{self, Rule};
use super::store::now;
use super::transaction::Transaction;
use super::{Result, RuntimeError};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// The checkpoint fields Server validates before the completion's own rules,
/// in its order (`mutateWorkflowTaskCommands`).
pub(super) const RULES: &validation::Rules = &[
    ("checkpoint_id", &[Rule::Required, Rule::String, Rule::Max(255)]),
    ("start_sequence", &[Rule::Required, Rule::Integer, Rule::Min(1)]),
    ("message_stream_cursors", &[Rule::Prohibited]),
    ("message_stream_waits", &[Rule::Prohibited]),
    ("sticky_cache", &[Rule::Prohibited]),
];

/// Which retained-claim prefix a checkpoint commits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `…/cancellation-scopes/checkpoint`, before a scope opens or delivers.
    Scope,
    /// `…/local-activities/checkpoint`, before a prepared local activity
    /// (`checkpointLocalActivityPrefix`, Server #1827).
    Local,
    /// `…/local-activities/checkpoint-group`: a group of prepared local
    /// activities admitted together (`checkpointLocalActivityGroup`).
    Group,
    /// Of a refused completion or checkpoint, the commands up to its last
    /// finished local activity (.github#989). No worker asks for it.
    Finished,
}

impl Kind {
    /// Core's `$checkpointName`, which prefixes its refusal reasons.
    fn name(self) -> &'static str {
        match self {
            Kind::Scope => "cancellation_scope",
            Kind::Local | Kind::Group | Kind::Finished => "local_activity",
        }
    }

    /// The task payload key of the retained receipt.
    fn receipt(self) -> &'static str {
        match self {
            Kind::Scope => "portable_scope_checkpoint",
            Kind::Local | Kind::Finished => "portable_local_checkpoint",
            Kind::Group => "portable_local_group_checkpoint",
        }
    }
}

/// The validated checkpoint request.
pub(crate) struct Checkpoint {
    pub(crate) id: String,
    pub(crate) start_sequence: i64,
    pub(crate) kind: Kind,
    /// For a group, each `prepare_local_activity` as sent, by its command
    /// index. The completion rules see its scheduling shadow instead.
    pub(crate) members: std::collections::BTreeMap<usize, Value>,
}

impl Checkpoint {
    /// The finished part of a request that was refused with this text.
    pub(super) fn finished(refusal: &str, sent: &Value) -> Self {
        Self { id: refusal.to_owned(), start_sequence: sent["start_sequence"].as_i64().unwrap_or(0), kind: Kind::Finished, members: std::collections::BTreeMap::new() }
    }

    /// The validated fields of a normalized body that passed [`RULES`].
    pub(super) fn of(body: &Value, kind: Kind) -> Self {
        Self {
            id: body["checkpoint_id"].as_str().unwrap_or_default().to_owned(),
            start_sequence: body["start_sequence"].as_i64().unwrap_or_default(),
            kind,
            members: std::collections::BTreeMap::new(),
        }
    }
}

/// The reason a checkpoint answer carries, and the status Server answers it
/// with (`workflowOutcomeStatus`).
pub(super) fn status(response: &Value) -> StatusCode {
    match response["reason"].as_str() {
        None => StatusCode::OK,
        Some("task_not_found") => StatusCode::NOT_FOUND,
        Some(_) => StatusCode::CONFLICT,
    }
}

/// Core's refused checkpoint.
fn refused(task_id: &str, reason: &str) -> Value {
    json!({"checkpointed": false, "duplicate": false, "task_id": task_id, "reason": reason})
}

/// A checkpoint over the budget of one transaction, with the limit, the value
/// and the message that a refused completion names.
fn over_budget(task_id: &str, refusal: &Value) -> Value {
    let mut answer = refused(task_id, "history_transaction_limit_exceeded");
    for field in ["message", "limit_kind", "current_value", "configured_limit"] {
        answer[field] = refusal[field].clone();
    }
    answer
}

/// Commands that cannot be part of a retained-claim prefix: one that closes
/// the run. A local report is finished work, so a scope can open right after it
/// (Server #2101); before a prepared local activity it stays with the
/// completion. Every other step can stand before a local activity, and what it
/// ends or starts is then recorded before the activity runs (sdk-typescript#272).
fn excluded(command: &Value, kind: Kind) -> bool {
    if command["type"] == super::local_activities::COMMAND {
        return kind != Kind::Scope;
    }
    matches!(
        command["type"].as_str(),
        Some("complete_workflow" | "fail_workflow" | "continue_as_new")
    )
}

/// The task that a checkpoint's steps ask for behind this one, in its payload:
/// the outcome of a signal to another workflow, the admission of a service call
/// or a child's start. The end of the same attempt creates it. A later attempt
/// finds what they brought in its history.
const START_TURN: &str = "checkpoint_start_turn";

/// The task that an earlier checkpoint of this attempt asked for.
pub(super) fn start_turn(task_payload: &Value, attempt: &Value) -> Option<Value> {
    let kept = &task_payload[START_TURN];
    (kept.is_object() && kept["workflow_task_attempt"] == *attempt).then(|| kept["task"].clone())
}

/// How many commands end with the last local activity that has finished. The
/// workflow has passed all of them.
pub(super) fn finished_local_activities(commands: &[Value]) -> usize {
    commands.iter().rposition(|command| command["type"] == super::local_activities::COMMAND).map_or(0, |last| last + 1)
}

/// A context's RFC 3339 instant.
fn instant(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok()).map(|at| at.with_timezone(&Utc))
}

store_methods! {
    /// `PortableLocalActivityCleanup::snapshot` for the run's own request: a
    /// prefix may follow a root cancellation request only after the request
    /// was delivered, starting after it, with the
    /// delivery's context the request's own.
    async fn root_cleanup_proved(tx: &mut Transaction<'_, DB>, run: &DB::Row, start_sequence: i64) -> Result<bool> {
        let Some(request_id) = DB::optional_string(run, "cancellation_request_command_id")? else {
            return Ok(false);
        };
        let run_id = DB::string(run, "id")?;
        let event = |kind: &'static str| {
            Self::query("SELECT sequence,payload,recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type=$2 AND workflow_command_id=$3 ORDER BY sequence LIMIT 1")
                .bind(run_id.clone()).bind(kind).bind(request_id.clone())
        };
        let request = event("CooperativeCancellationRequested").fetch_optional(&mut **tx).await?;
        let delivery = event("CooperativeCancellationDelivered").fetch_optional(&mut **tx).await?;
        let (Some(request), Some(delivery)) = (request, delivery) else {
            return Ok(false);
        };
        let payload = DB::document_row(&delivery, "payload")?;
        let delivered_at = DB::optional_instant(run, "cancellation_delivered_at")?;
        let Some(sequence) = payload["sequence"].as_i64() else {
            return Ok(false);
        };
        if DB::number(&delivery, "sequence")? <= DB::number(&request, "sequence")?
            || payload["workflow_command_id"].as_str() != Some(request_id.as_str())
            || payload["workflow_run_id"].as_str() != Some(run_id.as_str())
            || DB::optional_number(run, "cancellation_delivery_sequence")? != Some(sequence)
            || delivered_at.is_none_or(|delivered_at| DB::optional_instant(&delivery, "recorded_at").ok().flatten()
                .is_none_or(|recorded_at| recorded_at < delivered_at))
        {
            return Ok(false);
        }
        // A group that never started counts as one step or as its whole span,
        // which `authored_sequence` knows for each SDK.
        if start_sequence <= sequence {
            return Ok(false);
        }
        let requested = &DB::document_row(&request, "payload")?["cancellation"];
        let delivered = &payload["cancellation"];
        let deadline = DB::optional_instant(run, "cancellation_deadline_at")?;
        Ok(requested.is_object() && delivered.is_object()
            && requested["request_id"].as_str() == Some(request_id.as_str())
            && requested["root_request_id"] == delivered["root_request_id"]
            && requested["request_id"] == delivered["request_id"]
            && instant(&requested["requested_at"]).is_some_and(|at| Some(at) == instant(&delivered["requested_at"]))
            && instant(&requested["cleanup_deadline_at"]).is_some_and(|at| {
                Some(at) == instant(&delivered["cleanup_deadline_at"]) && Some(at) == deadline
            }))
    }

    /// The local activities of a refused completion or checkpoint have run:
    /// the commands up to the last outcome are recorded, so the next worker's
    /// history has it. Returns the task as they left it, or `None` when there
    /// is nothing to keep.
    pub(super) async fn record_finished_local_activities(
        &self, tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, attempt: &Value, commands: &[Value],
        recorded: &super::store::RecordedCommands<'_>,
    ) -> Result<Option<DB::Row>> {
        let run_id = DB::string(run, "id")?;
        let task_id = DB::string(task, "id")?;
        let mut sequence = Self::authored_sequence(tx, &run_id).await?;
        let commands = &commands[..finished_local_activities(commands)];
        if commands.is_empty() || recorded.flagged {
            return Ok(None);
        }
        if Self::condition_ended_since_claim(tx, &run_id, task, commands).await?.is_some()
            || Self::cancellation_scope_completion_refusal(tx, &run_id, &commands.iter().collect::<Vec<_>>(), Some(sequence)).await?.0.is_some()
        {
            return Ok(None);
        }
        Self::validate_update_commands(tx, &run_id, commands).await?;
        tx.meter = Some(super::history_meter::Meter::new(recorded.limits, &task_id, attempt));
        Self::record_task_inputs(tx, &run_id, &task_id, &DB::document_row(task, "payload")?).await?;
        let apply = super::store::Apply {
            codec: recorded.codec, run, task, task_id: &task_id, run_id: &run_id, attempt, limits: recorded.limits,
            external: recorded.external, local: recorded.local, exceptions: recorded.exceptions,
            start_turn: &std::sync::Mutex::new(None), resolved_waits: &super::condition_waits::resolved_waits(commands), worker: recorded.worker,
        };
        let mut created = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            if command["type"] != super::local_activities::COMMAND {
                Self::write_local_activities(tx).await?;
            }
            self.apply_non_terminal(tx, &apply, index, command, &mut sequence, &mut created).await?;
        }
        Self::write_local_activities(tx).await?;
        Ok(Some(self.task_row(tx, &task_id).await?))
    }

    /// Hands the task out again because a wait that these commands name ended
    /// after the claim. The workflow goes another way from that wait on, so of
    /// the commands only the finished local activities before it are kept.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn release_behind_condition(
        &self, tx: &mut Transaction<'_, DB>, run: &DB::Row, task: &DB::Row, attempt: &Value, commands: &[Value], ended: i64,
        recorded: &super::store::RecordedCommands<'_>,
    ) -> Result<Value> {
        let run_id = DB::string(run, "id")?;
        let mut passed = commands;
        while let Some(resolved) = passed.iter().rposition(|command| command["type"] == super::condition_waits::RESOLVE)
            && Self::condition_ended_since_claim(tx, &run_id, task, passed).await?.is_some()
        {
            passed = &passed[..resolved];
        }
        let kept = self.record_finished_local_activities(tx, run, task, attempt, passed, recorded).await?;
        Self::release_behind_resolution(tx, &run_id, kept.as_ref().unwrap_or(task), attempt, ended, super::condition_waits::ENDED,
            "A condition wait ended after the history this task was delivered. The task is delivered again with that end.").await
    }

    /// Records the commands of a refused request up to the last finished local
    /// activity, so that none runs again. The claim ends with that: the worker
    /// still has these commands and could send them once more. The next one
    /// goes on behind them at once.
    pub(super) async fn keep_finished(&self, mut tx: Transaction<'_, DB>, task: &DB::Row, body: &Value, commands: &[Value],
        checkpoint: &Checkpoint, recorded: &super::store::RecordedCommands<'_>) -> Result<Value> {
        let run = Self::active_run(&mut tx, &DB::string(task, "workflow_run_id")?).await?;
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter().flatten().any(|deadline| deadline <= now())
        {
            return Err(super::refuse(StatusCode::CONFLICT, "run_deadline_expired"));
        }
        let run_id = DB::string(&run, "id")?;
        // A checkpoint says where its commands begin.
        if checkpoint.start_sequence > 0 && Self::authored_sequence(&mut tx, &run_id).await? + 1 != checkpoint.start_sequence {
            return Err(super::refuse(StatusCode::CONFLICT, super::refused_commands::OTHER_START));
        }
        let attempt = &body["workflow_task_attempt"];
        let kept = self.record_finished_local_activities(&mut tx, &run, task, attempt, commands, recorded).await?;
        if let Some(task) = &kept {
            let text = super::report_columns::text(&checkpoint.id);
            Self::release_behind_resolution(&mut tx, &run_id, task, attempt, 0, &text, &text).await?;
            tx.commit().await?;
            self.wake.notify_waiters();
        }
        Ok(json!({"checkpointed": kept.is_some()}))
    }

    /// Marks the run as blocked by its refused completion, for the claim that
    /// sent it. The worker's report ends the task.
    pub(crate) async fn block_refused_completion(&self, task_id: &str, body: Value, text: &str) -> Result<()> {
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        self.workflow_task_guard(&mut tx, &task, &body).await?;
        let text = super::report_columns::text(text);
        let mut payload = DB::document_row(&task, "payload")?;
        payload[super::refused_commands::MARK] = json!({"workflow_task_attempt": body["workflow_task_attempt"], "message": text});
        let since = DB::optional_instant(&task, "blocked_since")?.unwrap_or_else(now);
        tx.summary_changed(&DB::string(&task, "workflow_run_id")?);
        Self::query("UPDATE workflow_tasks SET last_error=$1,payload=$2,blocked_since=$3 WHERE id=$4")
            .bind(text.as_ref()).bind(DB::document(&payload)).bind(DB::bind_time(since)).bind(task_id)
            .execute(&mut *tx).await?;
        tx.commit().await
    }

    /// Core's `checkpointCommands` for a cancellation scope prefix, after
    /// Server's guards: refusals answer Core's refused checkpoint and change
    /// nothing; an accepted prefix commits its commands and the receipt.
    ///
    /// Not an `async fn`: builds and boxes the checkpoint future so callers do
    /// not carry its state on debug test threads' 2 MiB stacks (Server #2075).
    pub(super) fn checkpoint_prefix<'a, 'tx: 'a>(
        &'a self,
        tx: Transaction<'tx, DB>,
        task: DB::Row,
        body: &'a Value,
        commands: &'a [Value],
        checkpoint: &'a Checkpoint,
        recorded: &'a super::store::RecordedCommands<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.checkpoint_prefix_inner(tx, task, body, commands, checkpoint, recorded))
    }

    pub(super) async fn checkpoint_prefix_inner(
        &self,
        mut tx: Transaction<'_, DB>,
        task: DB::Row,
        body: &Value,
        commands: &[Value],
        checkpoint: &Checkpoint,
        recorded: &super::store::RecordedCommands<'_>,
    ) -> Result<Value> {
        let limits = recorded.limits;
        let task_id = DB::string(&task, "id")?;
        // Server: the claim must be the cooperative claim it issued, and for
        // a local prefix one issued to a prepared-local worker
        // (`PreparedLocalActivityPolicy::currentClaim`).
        if !Self::claim_supports_cancellation(&task)? {
            tx.rollback().await?;
            if checkpoint.kind == Kind::Group {
                let (status, response) = super::prepared_local::refused(body, &["worker_claim_capability"], super::prepared_local::Capability::Groups);
                return Err(RuntimeError::Protocol { status, response });
            }
            if checkpoint.kind == Kind::Local {
                let (status, response) = super::prepared_local::refused(body, &["worker_claim_capability"], super::prepared_local::Capability::Prepared);
                return Err(RuntimeError::Protocol { status, response });
            }
            return Ok(json!({"checkpointed": false, "reason": "active_claim_cancellation_not_supported"}));
        }
        if checkpoint.kind == Kind::Local && !super::prepared_local::claim_prepared(&DB::document_row(&task, "payload")?) {
            tx.rollback().await?;
            let (status, response) = super::prepared_local::refused(body, &["worker_claim_capability"], super::prepared_local::Capability::Prepared);
            return Err(RuntimeError::Protocol { status, response });
        }
        // A group needs a claim issued to a worker that registered groups.
        if checkpoint.kind == Kind::Group && !super::prepared_local::claim_groups(&DB::document_row(&task, "payload")?) {
            tx.rollback().await?;
            let (status, response) = super::prepared_local::refused(body, &["worker_claim_capability"], super::prepared_local::Capability::Groups);
            return Err(RuntimeError::Protocol { status, response });
        }
        let name = checkpoint.kind.name();
        let invalid_commands = format!("invalid_{name}_checkpoint_commands");
        let refusal = |reason: &str| Ok(refused(&task_id, reason));
        let owner = body["lease_owner"].as_str().unwrap_or_default();
        let attempt = body["workflow_task_attempt"].as_i64().unwrap_or_default();
        // Core's argument checks. Its command-count bound (100) is already
        // the completion's, refused before this point.
        if attempt < 1 || owner.is_empty() || checkpoint.id.trim().is_empty() || checkpoint.id.len() > 255 {
            tx.rollback().await?;
            return refusal(&format!("invalid_{name}_checkpoint"));
        }
        if commands.iter().any(|command| excluded(command, checkpoint.kind)) {
            tx.rollback().await?;
            return refusal(&invalid_commands);
        }
        let fingerprint = super::json_order::request_digest(&json!(commands));
        // The claim, read in this transaction.
        let expires = DB::optional_instant(&task, "lease_expires_at")?;
        if DB::string(&task, "task_type")? != "workflow" || DB::string(&task, "status")? != "leased"
            || DB::optional_string(&task, "lease_owner")?.as_deref() != Some(owner)
            || DB::number(&task, "attempt_count")? != attempt
        {
            tx.rollback().await?;
            return refusal("workflow_claim_mismatch");
        }
        let Some(expires) = expires.filter(|expires| *expires > now()) else {
            tx.rollback().await?;
            return refusal("workflow_claim_expired");
        };
        let run_id = DB::string(&task, "workflow_run_id")?;
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_one(&mut *tx).await?;
        if super::run_observation_store::terminal(&DB::string(&run, "status")?) {
            tx.rollback().await?;
            return refusal("run_closed");
        }
        if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
            .into_iter()
            .flatten()
            .any(|deadline| deadline <= now())
        {
            tx.rollback().await?;
            return refusal("run_deadline_expired");
        }
        // A retry of the retained receipt.
        let payload = DB::document_row(&task, "payload")?;
        let receipt = &payload[checkpoint.kind.receipt()];
        if receipt.is_object() && receipt["checkpoint_id"].as_str() == Some(checkpoint.id.as_str()) {
            tx.rollback().await?;
            if receipt["workflow_task_attempt"].as_i64() != Some(attempt)
                || receipt["lease_owner"].as_str() != Some(owner)
                || receipt["start_sequence"].as_i64() != Some(checkpoint.start_sequence)
                || receipt["fingerprint"].as_str() != Some(fingerprint.as_str())
            {
                return refusal(&format!("{name}_checkpoint_mismatch"));
            }
            let mut response = receipt.clone();
            response["checkpointed"] = json!(true);
            response["duplicate"] = json!(true);
            response["reason"] = Value::Null;
            return Ok(response);
        }
        if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() && checkpoint.kind == Kind::Group {
            // Its local activities belong to the cleanup, so the request is
            // delivered, and then its other members may start too.
            if let Some(reason) = Box::pin(Self::group_cleanup_refusal(&mut tx, &run, &checkpoint.members, recorded.external, checkpoint.start_sequence)).await? {
                tx.rollback().await?;
                return refusal(reason);
            }
        } else if DB::optional_string(&run, "cancellation_request_command_id")?.is_some() {
            // Until the delivery, a prefix records what a completion does
            // (Server #2085). Afterwards only cleanup is.
            let admitted = if DB::optional_number(&run, "cancellation_delivery_sequence")?.is_none() {
                Self::carried_cancellation(&task)?
                    || super::store::refused_under_request(commands, false, checkpoint.start_sequence - 1).is_none()
            } else {
                Self::root_cleanup_proved(&mut tx, &run, checkpoint.start_sequence).await?
            };
            if !admitted {
                tx.rollback().await?;
                return refusal("cancellation_requested");
            }
            if DB::optional_instant(&run, "cancellation_deadline_at")?.is_none_or(|deadline| deadline <= now()) {
                tx.rollback().await?;
                return refusal("cancellation_deadline_expired");
            }
        }
        let mut sequence = Self::authored_sequence(&mut tx, &run_id).await?;
        if sequence + 1 != checkpoint.start_sequence {
            tx.rollback().await?;
            return refusal(&format!("{name}_checkpoint_sequence_mismatch"));
        }
        if let Some(ended) = Self::condition_ended_since_claim(&mut tx, &run_id, &task, commands).await? {
            let mut answer = Box::pin(self.release_behind_condition(&mut tx, &run, &task, &body["workflow_task_attempt"], commands, ended, recorded)).await?;
            tx.commit().await?;
            self.wake.notify_waiters();
            answer["checkpointed"] = json!(false);
            answer["duplicate"] = json!(false);
            return Ok(answer);
        }
        let members: Vec<&Value> = commands.iter().collect();
        let (scope_refusal, _) = Box::pin(Self::cancellation_scope_completion_refusal(&mut tx, &run_id, &members, Some(sequence))).await?;
        if let Some(reason) = scope_refusal {
            tx.rollback().await?;
            return refusal(reason);
        }
        match Self::validate_update_commands(&mut tx, &run_id, commands).await {
            Err(RuntimeError::Refused { reason, .. }) => {
                tx.rollback().await?;
                return refusal(reason);
            }
            other => other?,
        }
        // Metered like a completion (Workflow #930).
        tx.meter = Some(super::history_meter::Meter::new(limits, &task_id, &body["workflow_task_attempt"]));
        Self::record_task_inputs(&mut tx, &run_id, &task_id, &DB::document_row(&task, "payload")?).await?;
        let next_task = std::sync::Mutex::new(start_turn(&payload, &body["workflow_task_attempt"]));
        let apply = super::store::Apply {
            codec: recorded.codec,
            run: &run,
            task: &task,
            task_id: &task_id,
            run_id: &run_id,
            attempt: &body["workflow_task_attempt"],
            limits,
            external: recorded.external,
            local: recorded.local,
            exceptions: recorded.exceptions,
            start_turn: &next_task,
            resolved_waits: &super::condition_waits::resolved_waits(commands),
            worker: recorded.worker,
        };
        let mut created = Vec::new();
        let mut members = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            if let Some(raw) = checkpoint.members.get(&index) {
                Self::guard_pending(&mut tx, &run_id, super::memo_limits::Pending::Activities, limits, &task_id, &body["workflow_task_attempt"]).await?;
                match Box::pin(self.admit_group_member(&mut tx, &run, &task, &mut sequence, raw, command, recorded.external, &checkpoint.id, &fingerprint, attempt)).await? {
                    Ok(member) => members.push(member),
                    Err(reason) => {
                        tx.rollback().await?;
                        return refusal(reason);
                    }
                }
                continue;
            }
            match Box::pin(self.apply_non_terminal(&mut tx, &apply, index, command, &mut sequence, &mut created)).await {
                Ok(()) => {}
                // `parallelCommandsMatchSequences`, and the meter's refusal.
                Err(RuntimeError::Refused { reason: "parallel_sequence_mismatch", .. }) => {
                    tx.rollback().await?;
                    return refusal(&invalid_commands);
                }
                Err(RuntimeError::Protocol { response, .. })
                    if response["reason"] == "history_transaction_limit_exceeded" =>
                {
                    tx.rollback().await?;
                    return Ok(over_budget(&task_id, &response));
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(error) = tx.meter.as_ref().and_then(|meter| meter.tripped()) {
            tx.rollback().await?;
            return match error {
                RuntimeError::Protocol { response, .. } => Ok(over_budget(&task_id, &response)),
                error => Err(error),
            };
        }
        // Before the receipt: the history that it points to ends with them.
        Self::write_local_activities(&mut tx).await?;
        // Command application can change the task payload (a consumed
        // signal): keep that, and add the receipt.
        let current = Self::query("SELECT payload FROM workflow_tasks WHERE id=$1").bind(&task_id).fetch_one(&mut *tx).await?;
        let mut payload = DB::document_row(&current, "payload")?;
        if !payload.is_object() {
            payload = json!({});
        }
        // This try got further than the failed ones before it.
        super::task_failures::forget_tries(&mut payload);
        let mut receipt = json!({
            "checkpoint_id": checkpoint.id,
            "task_id": task_id,
            "workflow_run_id": run_id,
            "workflow_task_attempt": attempt,
            "lease_owner": owner,
            "lease_expires_at": super::cancellation_scopes::iso(expires),
            "start_sequence": checkpoint.start_sequence,
            "next_sequence": sequence + 1,
            "fingerprint": fingerprint,
            "created_task_ids": created,
            "recorded_at": super::cancellation_scopes::iso(now()),
        });
        if checkpoint.kind == Kind::Group {
            receipt["local_activities"] = json!(members);
        }
        if let Some(ordinal) = payload[super::workflow_turns::CLAIM_ORDINAL].as_i64() {
            let run = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                .bind(&run_id).fetch_one(&mut *tx).await?;
            let last = DB::number(&run, "last_history_sequence")?;
            let snapshot = Self::workflow_turn_history_snapshot(&mut tx, &run_id, ordinal, last).await?;
            let cursor = super::workflow_turns::HistoryCursor::new(&task_id, attempt, snapshot, 0);
            let key = super::text(&payload, super::workflow_turns::CLAIM_CURSOR_KEY)?;
            receipt["history_refresh_page_token"] = json!(cursor.token(key)?);
            payload[super::workflow_turns::CLAIM_SNAPSHOT] = json!(snapshot);
        }
        payload[checkpoint.kind.receipt()] = receipt.clone();
        if let Some(next) = next_task.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
            payload[START_TURN] = json!({"workflow_task_attempt": attempt, "task": next});
        }
        if DB::optional_instant(&task, "blocked_since")?.is_some() {
            tx.summary_changed(&run_id);
        }
        Self::query("UPDATE workflow_tasks SET payload=$1,blocked_since=NULL WHERE id=$2")
            .bind(DB::document(&payload))
            .bind(&task_id)
            .execute(&mut *tx)
            .await?;
        // Core projects the run at completion, not at a checkpoint: the status
        // of a run that wasn't blocked stays as the claim found it.
        tx.commit().await?;
        self.wake.notify_waiters();
        let mut response = receipt;
        response["checkpointed"] = json!(true);
        response["duplicate"] = json!(false);
        response["reason"] = Value::Null;
        Ok(response)
    }
}
