//! What an open run's summary says: the run's open task, what it waits for,
//! and whether it needs a repair.
//!
//! It reads the run's tasks and the wait rows that `wait_projection.rs` writes
//! with each event. Every open run gets a summary (Server #2129, #2069).
use super::{
    Result,
    backend::Backend,
    store::now,
    transaction::Transaction,
};
use chrono::{DateTime, Utc};

/// What the summary needs to know about all of the run's rows, read with one
/// scan of each table.
const CENSUS: &str = "SELECT waits.*,tasks.*,(SELECT COUNT(*) FROM workflow_signal_records WHERE workflow_run_id=$1 AND status='received') AS received_signals,(SELECT COUNT(*) FROM workflow_failures WHERE workflow_run_id=$2) AS failures FROM \
    (SELECT COUNT(CASE WHEN status='open' OR source_status='timed_out' THEN 1 END) AS waits,COUNT(CASE WHEN kind='update' AND status='open' THEN 1 END) AS updates FROM workflow_run_waits WHERE workflow_run_id=$3) waits CROSS JOIN \
    (SELECT COUNT(CASE WHEN repair_count>0 THEN 1 END) AS repairs,COUNT(CASE WHEN status IN ('ready','leased') AND blocked_since IS NOT NULL THEN 1 END) AS blocked_tasks,MAX(CASE WHEN status='completed' THEN leased_at END) AS last_turn FROM workflow_tasks WHERE workflow_run_id=$4 AND task_type='workflow') tasks";
const STOPPING_ACTIVITY: &str = "SELECT e.activity_type,p.attempt_number FROM activity_attempts p JOIN activity_executions e ON e.id=p.activity_execution_id WHERE p.workflow_run_id=$1 AND p.status='cancelled' AND p.lease_expires_at IS NOT NULL ORDER BY e.sequence LIMIT 1";
const TASK: &str = "SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND status IN ('ready','leased') ORDER BY CASE WHEN status='leased' AND lease_expires_at<=$2 THEN 0 ELSE 1 END,CASE WHEN status='leased' THEN 0 ELSE 1 END,CASE WHEN available_at IS NULL THEN 1 ELSE 0 END,available_at,CASE WHEN created_at IS NULL THEN 1 ELSE 0 END,created_at,id LIMIT 1";
const LAST_TURN: &str = "SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' ORDER BY leased_at DESC,id DESC LIMIT 1";
const BLOCKED_TASK: &str = "SELECT last_error FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') AND blocked_since IS NOT NULL ORDER BY id DESC LIMIT 1";
/// The wait that describes the run: of several conditions or signals the
/// latest, of other kinds the first. A signal wait whose timeout fired is
/// resolved at once, but the run waits until a turn has applied it.
const FIRST_WAIT: &str = "SELECT wait_id,kind,source_status,target_name,target_type,opened_at,deadline_at,resume_source_kind,resume_source_id,task_id FROM workflow_run_waits \
    WHERE workflow_run_id=$1 AND (status='open' OR (kind='signal' AND status='resolved' AND source_status='timed_out' AND ($2=1 OR resolved_at>=$3))) AND (kind<>'update' OR $4=0) \
    ORDER BY CASE kind WHEN 'update' THEN 0 WHEN 'activity' THEN 1 WHEN 'timer' THEN 2 WHEN 'child' THEN 3 WHEN 'condition' THEN 4 WHEN 'signal' THEN 5 ELSE 6 END,CASE WHEN kind IN ('condition','signal') THEN -sequence ELSE sequence END,command_sequence,deadline_at,wait_id LIMIT 1";
const SERVICE_CALL: &str = "SELECT id,operation_name,accepted_at FROM workflow_service_calls WHERE caller_workflow_run_id=$1 AND status NOT IN ('completed','failed','cancelled') ORDER BY accepted_at,id LIMIT 1";
/// The latest child that closed after the workflow's last turn began.
const CLOSED_CHILD: &str = "SELECT wait_id,target_type,resolved_at,resume_source_id FROM workflow_run_waits WHERE workflow_run_id=$1 AND kind='child' AND status<>'open' AND resolved_at>=$2 \
    ORDER BY CASE WHEN source_status='completed' THEN 1 ELSE 0 END,resolved_at DESC,sequence DESC LIMIT 1";

pub(super) struct ActiveSummary {
    pub(super) state: String,
    pub(super) reason: String,
    pub(super) task_id: Option<String>,
    pub(super) task_type: Option<String>,
    pub(super) task_status: Option<String>,
    pub(super) available_at: Option<DateTime<Utc>>,
    pub(super) lease_expires_at: Option<DateTime<Utc>>,
    pub(super) wait: Option<SummaryWait>,
    pub(super) repair_blocked: Option<&'static str>,
    pub(super) problem: bool,
}

pub(super) struct Census {
    /// Waits that are open, or that ended with a timeout.
    waits: i64,
    /// Accepted updates.
    updates: i64,
    /// Workflow tasks that a repair created or offered again.
    repairs: i64,
    /// Open workflow tasks that no worker could replay.
    blocked_tasks: i64,
    received_signals: i64,
    pub(super) failures: i64,
    /// When the latest completed workflow task was leased.
    last_turn: Option<DateTime<Utc>>,
}

pub(super) struct SummaryWait {
    pub(super) kind: &'static str,
    pub(super) id: String,
    pub(super) reason: String,
    pub(super) started_at: Option<DateTime<Utc>>,
    pub(super) deadline_at: Option<DateTime<Utc>>,
    pub(super) source_kind: &'static str,
    pub(super) source_id: Option<String>,
}

fn json_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

fn capitalized(kind: &str) -> String {
    let mut letters = kind.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

impl ActiveSummary {
    fn needs_repair(&mut self, reason: String) {
        self.state = "repair_needed".into();
        self.reason = reason;
        self.repair_blocked = None;
    }

    fn waits(&mut self, state: String, reason: String) {
        self.state = state;
        self.reason = reason;
        self.repair_blocked = Some("repair_not_needed");
    }
}

store_methods! {
    pub(super) async fn summary_census(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Census> {
        let row = Self::query(CENSUS).bind(run_id).bind(run_id).bind(run_id).bind(run_id).fetch_one(&mut **tx).await?;
        let count = |field| DB::number(&row, field);
        Ok(Census {
            waits: count("waits")?,
            updates: count("updates")?,
            repairs: count("repairs")?,
            blocked_tasks: count("blocked_tasks")?,
            received_signals: count("received_signals")?,
            failures: count("failures")?,
            last_turn: DB::optional_instant(&row, "last_turn")?,
        })
    }

    pub(super) async fn open_run_summary(tx: &mut Transaction<'_, DB>, run: &DB::Row, census: &Census) -> Result<ActiveSummary> {
        let run_id = &DB::string(run, "id")?;
        let at = now();
        let mut summary = ActiveSummary {
            state: "repair_needed".into(),
            reason: "Run is non-terminal but has no durable next-resume source.".into(),
            task_id: None,
            task_type: None,
            task_status: None,
            available_at: None,
            lease_expires_at: None,
            wait: None,
            repair_blocked: None,
            problem: census.repairs > 0,
        };
        let task = Self::query(TASK).bind(run_id).bind(DB::bind_time(at)).fetch_optional(&mut **tx).await?;
        if let Some(task) = &task {
            Self::apply_summary_task(&mut summary, task, at, None)?;
        }
        let blocked = if census.blocked_tasks > 0 { Self::replay_blocked_reason(tx, run_id).await? } else { None };
        if let Some(reason) = &blocked {
            summary.state = "workflow_replay_blocked".into();
            summary.reason.clone_from(reason);
            summary.repair_blocked = Some("unsupported_history");
            summary.problem = true;
        }
        let idle = task.is_none() && blocked.is_none();
        let first_turn = i64::from(census.last_turn.is_none());
        // A cancelled run gets its next turn once its steps have confirmed
        // that they stopped. What arrives until then waits with it.
        let stopping = idle && DB::optional_instant(run, "cancellation_requested_at")?.is_some()
            && DB::optional_instant(run, "cancellation_delivered_at")?.is_none();
        if idle && !stopping && census.received_signals > 0
            && let Some(signal) = Self::waiting_signal(tx, run_id).await?
        {
            summary.needs_repair(format!("Accepted signal {} is received without an open workflow task.", signal.name));
            summary.problem = true;
            summary.wait = Some(SummaryWait {
                kind: "signal",
                id: format!("signal-application:{}", signal.id),
                reason: format!("Waiting to apply signal {}", signal.name),
                started_at: signal.arrived_at,
                deadline_at: None,
                source_kind: "workflow_signal",
                source_id: Some(signal.id),
            });
            return Ok(summary);
        }
        // A cancelled scope, too, is delivered once its steps have stopped.
        let scope_until = DB::optional_instant(run, "cancellation_scope_recovery_until")?.filter(|until| *until > at);
        // An update that a task left open for that delivery is answered after it (Server #2306).
        let held = census.updates > 0 && (Self::updates_held(tx, run_id).await?
            || idle && scope_until.is_some() && Self::leaves_an_update_open(tx, run_id, &[]).await?);
        let wait = if census.waits == 0 { None } else {
            Self::query(FIRST_WAIT).bind(run_id).bind(first_turn).bind(DB::optional_time(census.last_turn))
                .bind(i64::from(held)).fetch_optional(&mut **tx).await?
        };
        if wait.is_none() && (stopping || idle && scope_until.is_some()) {
            let what = if stopping { "run" } else { "cancellation scope" };
            let deadline = if stopping && scope_until.is_none() { DB::optional_instant(run, "cancellation_deadline_at")? } else { scope_until };
            let steps = match Self::query(STOPPING_ACTIVITY).bind(run_id).fetch_optional(&mut **tx).await? {
                Some(activity) => format!("activity {} (attempt {}) has stopped", DB::string(&activity, "activity_type")?, DB::number(&activity, "attempt_number")?),
                None => match Self::query(SERVICE_CALL).bind(run_id).fetch_optional(&mut **tx).await?.filter(|_| stopping) {
                    Some(call) => format!("service call {} has closed", DB::optional_string(&call, "operation_name")?.unwrap_or_default()),
                    None => "its steps have stopped".into(),
                },
            };
            let until = deadline.map(|at| format!(", at the latest until {}", json_time(at))).unwrap_or_default();
            summary.waits("waiting_for_cancellation".into(), format!("The {what} was cancelled. The Server waits until {steps}{until}."));
            summary.wait = Some(SummaryWait {
                kind: "cancellation",
                id: format!("cancellation:{run_id}"),
                reason: "Waiting for cancelled steps to stop".into(),
                started_at: if stopping { DB::optional_instant(run, "cancellation_requested_at")? } else { None },
                deadline_at: deadline,
                source_kind: "workflow_command",
                source_id: if stopping { DB::optional_string(run, "cancellation_request_command_id")? } else { None },
            });
            return Ok(summary);
        }
        if idle && wait.is_none()
            && let Some(call) = Self::query(SERVICE_CALL).bind(run_id).fetch_optional(&mut **tx).await?
        {
            let (id, name) = (DB::string(&call, "id")?, DB::optional_string(&call, "operation_name")?.unwrap_or_default());
            summary.waits("waiting_for_service_call".into(), format!("Waiting for service call {name}."));
            summary.wait = Some(SummaryWait {
                kind: "service_call",
                id: format!("service-call:{id}"),
                reason: format!("Waiting for service call {name}"),
                started_at: DB::optional_instant(&call, "accepted_at")?,
                deadline_at: None,
                source_kind: "service_call",
                source_id: Some(id),
            });
            return Ok(summary);
        }
        // Nothing is open that could start the next turn.
        if idle && wait.is_none()
            && let Some(since) = census.last_turn
        {
            if let Some(child) = Self::query(CLOSED_CHILD).bind(run_id).bind(DB::bind_time(since)).fetch_optional(&mut **tx).await? {
                let label = DB::optional_string(&child, "target_type")?.unwrap_or_default();
                summary.needs_repair(format!("Child workflow {label} is resolved without an open workflow task."));
                summary.wait = Some(SummaryWait {
                    kind: "child",
                    id: DB::string(&child, "wait_id")?,
                    reason: format!("Waiting to apply child workflow {label} result"),
                    started_at: DB::optional_instant(&child, "resolved_at")?,
                    deadline_at: None,
                    source_kind: "child_workflow_run",
                    source_id: DB::optional_string(&child, "resume_source_id")?,
                });
            } else if Self::last_turn_was_for_an_idle_run(tx, run_id).await? {
                // Another turn would end the same way. That's no fault: a
                // workflow may wait for a promise of its own language, which
                // a signal or an update then resolves.
                summary.state = super::claims::WAITS_FOR_UNKNOWN.into();
                summary.reason = "Nothing is open that the Server knows of. A signal or an update continues the run.".into();
                summary.problem = false;
                return Ok(summary);
            }
            summary.problem = true;
            return Ok(summary);
        }
        match wait {
            Some(wait) => Self::describe_wait(tx, run_id, &wait, task.as_ref(), blocked.is_some(), at, &mut summary).await?,
            None => summary.problem |= task.is_none(),
        }
        Ok(summary)
    }

    /// Whether the run got its latest turn while nothing was open. A task that
    /// only waited too long for a worker, or lost one, counts as repaired
    /// too, but was no attempt to continue an idle run.
    async fn last_turn_was_for_an_idle_run(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<bool> {
        let turn = Self::query(LAST_TURN).bind(run_id).fetch_optional(&mut **tx).await?;
        Ok(match turn {
            Some(turn) => DB::optional_document_row(&turn, "payload")?.is_some_and(|payload| payload[super::claims::IDLE_REPAIR] == true),
            None => false,
        })
    }

    async fn replay_blocked_reason(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<String>> {
        let Some(task) = Self::query(BLOCKED_TASK).bind(run_id).fetch_optional(&mut **tx).await? else { return Ok(None) };
        let error = DB::optional_string(&task, "last_error")?.unwrap_or_else(|| "Workflow replay is blocked.".into());
        Ok(Some(error.trim().to_owned()))
    }

    /// Describes the run by its first wait. An open task keeps the state it
    /// gave the run, except where the wait says more than the task does.
    async fn describe_wait(tx: &mut Transaction<'_, DB>, run_id: &str, wait: &DB::Row, task: Option<&DB::Row>, blocked: bool, at: DateTime<Utc>, summary: &mut ActiveSummary) -> Result<()> {
        let id = DB::string(wait, "wait_id")?;
        let kind = DB::string(wait, "kind")?;
        let status = DB::optional_string(wait, "source_status")?.unwrap_or_default();
        let name = DB::optional_string(wait, "target_name")?.unwrap_or_default();
        let target = DB::optional_string(wait, "target_type")?.unwrap_or_default();
        let deadline = DB::optional_instant(wait, "deadline_at")?;
        let source_id = DB::optional_string(wait, "resume_source_id")?;
        let fired = matches!(status.as_str(), "timeout_fired" | "timed_out");
        let (label, kind) = match kind.as_str() {
            "update" => (format!("update {name}"), "update"),
            "activity" => (format!("activity {target}"), "activity"),
            "timer" => ("timer".into(), "timer"),
            "child" => (format!("child workflow {target}"), "child"),
            "condition" if name.is_empty() => ("condition".into(), "condition"),
            "condition" => (format!("condition {name}"), "condition"),
            "signal" => (format!("signal {name}"), "signal"),
            // Only an imported history holds another kind.
            _ => (kind, "other"),
        };
        let external = matches!(kind, "condition" | "signal");
        summary.wait = Some(SummaryWait {
            kind,
            id: id.clone(),
            reason: match (fired, external && deadline.is_some()) {
                (true, _) => format!("Waiting to apply {label} timeout"),
                (_, true) => format!("Waiting for {label} or timeout"),
                _ => format!("Waiting for {label}"),
            },
            started_at: DB::optional_instant(wait, "opened_at")?,
            deadline_at: deadline,
            source_kind: match (kind, deadline) {
                ("update", _) => "workflow_update",
                ("activity", _) => "activity_execution",
                ("child", _) => "child_workflow_run",
                ("timer", _) | (_, Some(_)) => "timer",
                ("signal", _) => "signal",
                _ => "external_input",
            },
            source_id: source_id.clone(),
        });
        // A blocked replay and a task that needs a repair say more than the wait.
        let task_needs_repair = task.is_some() && summary.state == "repair_needed";
        if blocked || task_needs_repair && kind != "update" {
            return Ok(());
        }
        let source = source_id.unwrap_or_default();
        match kind {
            "update" => {
                // Without a task of its own, the update gets its turn after the
                // workflow task that is open.
                let own = DB::optional_string(wait, "task_id")?.unwrap_or_default();
                let turn = Self::query("SELECT * FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') ORDER BY CASE WHEN id=$2 THEN 0 ELSE 1 END,CASE WHEN status='leased' THEN 0 ELSE 1 END,available_at,id LIMIT 1")
                    .bind(run_id).bind(own.as_str()).fetch_optional(&mut **tx).await?;
                let shown = summary.wait.take();
                if let Some(turn) = &turn {
                    let label = (DB::string(turn, "id")? == own).then_some("Update");
                    Self::apply_summary_task(summary, turn, at, label)?;
                } else {
                    (summary.task_id, summary.task_type, summary.task_status) = (None, None, None);
                    (summary.available_at, summary.lease_expires_at) = (None, None);
                    summary.problem = true;
                    summary.needs_repair(format!("Accepted update {name} is open without an open workflow task."));
                }
                summary.wait = shown;
            }
            "activity" => match task {
                Some(task) => {
                    let shown = summary.wait.take();
                    Self::apply_summary_task(summary, task, at, Some("Activity"))?;
                    summary.wait = shown;
                }
                None if status == "running" => summary.waits(
                    "activity_running_without_task".into(),
                    format!("Activity {source} is already running without an open activity task. Repair is deferred to avoid duplicating in-flight work."),
                ),
                None => summary.needs_repair(format!("Activity {source} is {status} without an open activity task.")),
            },
            "timer" => match (summary.task_id.clone(), summary.task_status.as_deref()) {
                (Some(task), Some("leased")) => summary.waits("timer_task_leased".into(), format!("Timer task {task} is leased to a worker.")),
                (Some(task), _) => summary.waits("timer_scheduled".into(), format!("Timer task {task} is scheduled to fire at {}.", deadline.map(json_time).unwrap_or_default())),
                (None, _) => summary.needs_repair(format!("Timer {source} is pending without an open timer task.")),
            },
            "child" if task.is_none() => summary.waits("waiting_for_child".into(), format!("Waiting for child workflow {target}.")),
            "condition" | "signal" if fired => match task {
                Some(task) => {
                    let shown = summary.wait.take();
                    Self::apply_summary_task(summary, task, at, Some(&format!("{} timeout", capitalized(kind))))?;
                    summary.wait = shown;
                }
                None => summary.needs_repair(format!("{} wait {id} has a fired timeout without an open workflow task.", capitalized(kind))),
            },
            "condition" | "signal" => match (deadline, task) {
                (Some(_), None) => summary.needs_repair(format!("{} wait {id} is open without an open timeout task.", capitalized(kind))),
                (Some(at), Some(_)) if kind == "condition" => summary.waits("waiting_for_condition".into(), format!("Waiting for condition-changing input or timeout at {}.", json_time(at))),
                (Some(at), Some(_)) => summary.waits("waiting_for_signal".into(), format!("Waiting for signal {name} or timeout at {}.", json_time(at))),
                (None, _) if kind == "condition" => summary.waits("waiting_for_condition".into(), "Waiting for a condition-changing durable input.".into()),
                (None, None) => summary.waits("waiting_for_signal".into(), format!("Waiting for signal {name}.")),
                (None, Some(_)) => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn apply_summary_task(
        summary: &mut ActiveSummary,
        task: &DB::Row,
        at: DateTime<Utc>,
        label: Option<&str>,
    ) -> Result<()> {
        let kind = DB::string(task, "task_type")?;
        let id = DB::string(task, "id")?;
        let status = DB::string(task, "status")?;
        let expires = DB::optional_instant(task, "lease_expires_at")?;
        let transport = TaskTransport::read::<DB>(task, &status, at)?;
        let label = label.unwrap_or(match kind.as_str() {
            "timer" => "Timer",
            "activity" => "Activity",
            _ => "Workflow",
        });
        let json_time = |at: Option<DateTime<Utc>>| {
            at.map_or_else(
                || "an unknown time".to_owned(),
                |at| at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            )
        };
        // A ready task only waits for a worker, however long that takes.
        // System health counts the overdue ones.
        (summary.state, summary.reason) = if transport.lease_expired {
            (
                "repair_needed".into(),
                format!("{label} task {id} lease expired at {}.", json_time(expires)),
            )
        } else if let Some(error) = &transport.dispatch_failed {
            (
                "repair_needed".into(),
                format!(
                    "{label} task {id} could not be dispatched at {}. {error}",
                    json_time(transport.last_dispatch_attempt_at)
                ),
            )
        } else if let Some(error) = &transport.claim_failed {
            (
                format!("{kind}_task_claim_failed"),
                format!(
                    "{label} task {id} could not be claimed by a worker at {}. {error}",
                    json_time(transport.last_claim_failed_at)
                ),
            )
        } else if status == "leased" {
            (
                format!("{kind}_task_{status}"),
                format!("{label} task {id} is leased to a worker."),
            )
        } else {
            (
                format!("{kind}_task_{status}"),
                format!("{label} task {id} is ready to run."),
            )
        };
        // PHP's wait reason checks the same states in another order.
        let wait_reason = if transport.dispatch_failed.is_some() {
            "Workflow task dispatch failed"
        } else if transport.claim_failed.is_some() {
            "Workflow task claim failed"
        } else if transport.lease_expired {
            "Workflow task lease expired"
        } else if status == "leased" {
            "Workflow task leased to worker"
        } else {
            "Workflow task ready"
        }
        .into();
        summary.available_at = DB::optional_instant(task, "available_at")?;
        summary.wait = (kind == "workflow").then_some(SummaryWait {
            kind: "workflow-task",
            id: format!("workflow-task:{id}"),
            reason: wait_reason,
            started_at: DB::optional_instant(task, "leased_at")?.or(summary.available_at),
            deadline_at: expires,
            source_kind: "workflow_task",
            source_id: Some(id.clone()),
        });
        summary.lease_expires_at = expires;
        summary.task_id = Some(id);
        summary.task_status = Some(status);
        summary.problem |= kind == "workflow" && transport.problem();
        summary.repair_blocked = (summary.state != "repair_needed").then_some("repair_not_needed");
        summary.task_type = Some(kind);
        Ok(())
    }
}

/// PHP's `TaskRepairPolicy` per-task transport predicates.
struct TaskTransport {
    lease_expired: bool,
    /// The trimmed dispatch error when the latest dispatch attempt failed.
    dispatch_failed: Option<String>,
    /// The trimmed claim error when a worker could not claim the task.
    claim_failed: Option<String>,
    last_dispatch_attempt_at: Option<DateTime<Utc>>,
    last_claim_failed_at: Option<DateTime<Utc>>,
}

impl TaskTransport {
    fn read<DB: Backend>(task: &DB::Row, status: &str, at: DateTime<Utc>) -> Result<Self> {
        let ready = status == "ready";
        let error = |field: &str| -> Result<Option<String>> {
            Ok(DB::optional_string(task, field)?
                .map(|error| error.trim().to_owned())
                .filter(|error| !error.is_empty()))
        };
        let attempted = DB::optional_instant(task, "last_dispatch_attempt_at")?;
        let dispatched = DB::optional_instant(task, "last_dispatched_at")?;
        let claim_failed_at = DB::optional_instant(task, "last_claim_failed_at")?;
        let dispatch_failed = match (ready, attempted) {
            (true, Some(attempted))
                if dispatched.is_none_or(|dispatched| attempted > dispatched) =>
            {
                error("last_dispatch_error")?
            }
            _ => None,
        };
        let claim_failed = if ready && claim_failed_at.is_some() {
            error("last_claim_error")?
        } else {
            None
        };
        Ok(Self {
            lease_expired: status == "leased"
                && DB::optional_instant(task, "lease_expires_at")?
                    .is_some_and(|expires| expires <= at),
            dispatch_failed,
            claim_failed,
            last_dispatch_attempt_at: attempted,
            last_claim_failed_at: claim_failed_at,
        })
    }

    /// `workflowTaskProblemEvidence` for this task's transport state.
    fn problem(&self) -> bool {
        self.lease_expired
            || self.dispatch_failed.is_some()
            || self.claim_failed.is_some()
    }
}
