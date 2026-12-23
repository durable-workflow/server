//! One durable execution state machine for typed database adapters.
use super::activity_registrations::Reporter;
use super::signal_payloads::{PreparedSignal, ResolvedSignalPayload};
use super::transaction::{ClaimTarget, RunTags, Transaction};
use super::wait_history::HeldWaits;
use super::{Result, backend::Backend, envelope, refuse, side_effect_result, text, wire};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Pool, Type};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Notify, Semaphore};
use ulid::Ulid;

// Each subquery keeps its original ordered lookup. The run and three
// physical authored counters share one statement; history-based scope,
// wait and redrive authority is still read by authored_sequence. Server
// #1683: the statement also says whether the history holds any event the
// wait and scope reads select, so a run without one skips those reads.
/// A run with a delivered cancellation also reads that delivery and the
/// runtime of the worker that holds its workflow task (Server #2050).
pub(super) const AUTHORED_RUN_SQL: &str = "SELECT r.cancellation_delivery_sequence,CASE WHEN r.cancellation_delivery_sequence IS NULL THEN NULL ELSE (SELECT payload FROM workflow_history_events WHERE workflow_run_id=r.id AND event_type='CooperativeCancellationDelivered' ORDER BY sequence LIMIT 1) END AS cancellation_delivery,CASE WHEN r.cancellation_delivery_sequence IS NULL THEN NULL ELSE (SELECT w.runtime FROM workflow_tasks t JOIN workflow_worker_registrations w ON w.namespace=t.namespace AND w.worker_id=t.lease_owner WHERE t.workflow_run_id=r.id AND t.task_type='workflow' AND t.status='leased' ORDER BY t.id DESC LIMIT 1) END AS cancellation_runtime,r.run_number,(SELECT sequence FROM activity_executions WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1) AS authored_activity_sequence,(SELECT sequence FROM workflow_run_timers WHERE workflow_run_id=$2 ORDER BY sequence DESC LIMIT 1) AS authored_timer_sequence,(SELECT sequence FROM workflow_child_calls WHERE parent_workflow_run_id=$3 ORDER BY sequence DESC LIMIT 1) AS authored_child_sequence,CASE WHEN EXISTS (SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$4 AND event_type IN ('SignalWaitOpened','ConditionWaitOpened','VersionMarkerRecorded','MemoUpserted','SideEffectRecorded','SearchAttributesUpserted','ExternalSignalRequested','ScopeCancellationRequested')) THEN 1 ELSE 0 END AS authored_waits,CASE WHEN EXISTS (SELECT 1 FROM workflow_history_events WHERE workflow_run_id=$5 AND event_type IN ('CancellationScopeOpened','CancellationScopeDelivered','ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled')) THEN 1 ELSE 0 END AS authored_scopes FROM workflow_runs r WHERE r.id=$6";
/// The latest logical history event that consumed an authored sequence.
pub(super) const AUTHORED_WAIT_SQL: &str = "SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('SignalWaitOpened','ConditionWaitOpened','VersionMarkerRecorded','MemoUpserted','SideEffectRecorded','SearchAttributesUpserted','ExternalSignalRequested','ScopeCancellationRequested') ORDER BY sequence DESC LIMIT 1";
/// Scope openings, delivered scope boundaries and service call events.
pub(super) const AUTHORED_SCOPES_SQL: &str = "SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CancellationScopeOpened','CancellationScopeDelivered','ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled')";

/// The SDKs whose replay skips every member of a parallel group that was
/// cancelled before it was scheduled. Go's replay takes such a group as one
/// step, and any other runtime keeps that count (Server #2050).
const SPAN_COUNTING_RUNTIMES: [&str; 3] = ["php", "python", "rust"];

/// The last sequence of a run whose cancellation was delivered at `delivered`
/// and whose other records end at `recorded`. Once anything is recorded from
/// the delivery on, the group's members or a cleanup step, that record alone
/// decides. Only the first step after a group that was never scheduled
/// depends on how the worker's SDK counts the group.
pub(super) fn after_delivery(recorded: i64, delivered: i64, delivery: Option<&Value>, runtime: Option<&str>) -> i64 {
    if recorded >= delivered || !runtime.is_some_and(|runtime| SPAN_COUNTING_RUNTIMES.contains(&runtime)) {
        return recorded.max(delivered);
    }
    delivery.and_then(|delivery| delivery["sequence_span"].as_i64()).filter(|span| *span > 1)
        .and_then(|span| delivered.checked_add(span - 1)).unwrap_or(delivered)
}

pub(super) struct PreparedControlArguments {
    pub(super) arguments: String,
    pub(super) values: Vec<crate::codec::Value>,
    pub(super) value: String,
    pub(super) command: String,
}
pub(super) struct TaskEligibility<Row> {
    pub(super) activity: Option<Row>,
    pub(super) activity_queue: String,
    cancellation: Option<Value>,
    definition: Option<(Option<String>, &'static str)>,
    pub(super) session: Option<super::worker_sessions::CommandSession>,
    pub(super) type_name: String,
}

/// The events PHP's Workflow package records with the task model in hand,
/// which therefore carry the task's snapshot.
/// The resume context `WorkflowTaskPoller::workflowTaskResumeContext` gives
/// every leased workflow task, each null when it does not apply. The worker
/// protocol documents these fields; Native adds others when they apply.
pub(super) const RESUME_CONTEXT_FIELDS: [&str; 21] = [
    "workflow_wait_kind",
    "open_wait_id",
    "resume_source_kind",
    "resume_source_id",
    "workflow_update_id",
    "workflow_signal_id",
    "signal_name",
    "signal_wait_id",
    "signal_arguments",
    "workflow_command_id",
    "activity_execution_id",
    "activity_attempt_id",
    "activity_type",
    "child_call_id",
    "child_workflow_run_id",
    "workflow_sequence",
    "workflow_event_type",
    "timer_id",
    "condition_wait_id",
    "condition_key",
    "condition_definition_fingerprint",
];

const TASK_SNAPSHOT_EVENTS: &[&str] = &[
    "ActivityCompleted",
    "ActivityFailed",
    "ActivityHeartbeatRecorded",
    "ActivityRetryScheduled",
    "ActivityScheduled",
    "ActivityStarted",
    "ActivityTimedOut",
    "ChildRunStarted",
    "ChildWorkflowScheduled",
    "ConditionWaitOpened",
    "ConditionWaitSatisfied",
    "ConditionWaitTimedOut",
    // Native's signal-external request (Server #1134).
    "ExternalSignalRequested",
    "FailureHandled",
    "MemoUpserted",
    "MessageCursorAdvanced",
    "SearchAttributesUpserted",
    // Native's scope cancellation request (Server #1800).
    "ScopeCancellationRequested",
    "SelectionOperationCancelled",
    "SideEffectRecorded",
    "SignalApplied",
    "SignalWaitOpened",
    "TimerFired",
    "TimerScheduled",
    "UpdateApplied",
    "UpdateCompleted",
    "VersionMarkerRecorded",
    "WorkflowCompleted",
    "WorkflowContinuedAsNew",
    "WorkflowFailed",
    "WorkflowTimedOut",
];
/// Describe's command journal. Each backend passes its exact, case-sensitive
/// test for native's stored-reference prefix
/// (`external_resolution::STORED_PREFIX`) over the column that holds a
/// command's input: a signal's in its signal record (`s.arguments`), a start's
/// in the command row (`c.payload`). Other commands keep no stored reference.
/// Only a stored reference is read; inline payloads are not.
macro_rules! run_commands_sql {
    ($signal:literal, $start:literal, $php:literal) => {
        concat!(
            "SELECT c.id,c.command_sequence,c.command_type,c.target_scope,c.requested_workflow_run_id,c.resolved_workflow_run_id,c.source,c.status,c.outcome,c.rejection_reason,c.workflow_type,c.workflow_class,c.accepted_at,c.applied_at,c.rejected_at,c.context,s.signal_name,CASE WHEN c.command_type='signal' AND ",
            $signal,
            " THEN s.arguments WHEN c.command_type='start' AND ",
            $start,
            " THEN c.payload END AS stored_payload,CASE WHEN ",
            $php,
            // An imported PHP history keeps PHP's own external references.
            " THEN c.payload END AS php_payload_reference,",
            // `commandReason()` reads only small inline payloads of commands
            // that were not rejected; references are never read for a reason.
            "CASE WHEN c.status<>'rejected' AND (c.payload_codec IS NULL OR c.payload_codec='avro') AND LENGTH(c.payload)<=8192 AND NOT (",
            $start,
            ") AND NOT (",
            $php,
            ") THEN c.payload END AS reason_payload FROM workflow_commands c LEFT JOIN workflow_signal_records s ON s.workflow_command_id=c.id AND s.workflow_instance_id=c.workflow_instance_id WHERE c.workflow_run_id=$1 AND c.workflow_instance_id=$2 ORDER BY c.command_sequence,c.created_at,c.id"
        )
    };
}
pub(super) use run_commands_sql;
/// One signal command's identity and sequences in its run, as both the
/// public signal route and the runtime's message-stream deliveries write it.
pub(super) struct SignalWrite<'a> {
    pub(super) workflow_id: &'a str,
    pub(super) run_id: &'a str,
    pub(super) workflow_type: &'a str,
    pub(super) name: &'a str,
    pub(super) command_id: &'a str,
    pub(super) signal_id: &'a str,
    pub(super) command_sequence: i64,
    pub(super) message_sequence: i64,
    pub(super) context: &'a Value,
    /// A bridge command's identity, as its `request_id`.
    pub(super) request_id: Option<&'a str>,
}
/// The runtime-owned message-stream delivery signal (`WorkflowStub::MESSAGE_STREAM_RUNTIME_SIGNAL`).
const MESSAGE_STREAM_SIGNAL: &str = super::message_streams::INTERNAL_SIGNAL;
// A cancelled run's activity task stays a candidate: an activity abandoned
// at the run's cooperative close keeps its own lifetime (Server #971). Its
// eligibility admits only that activity, and such a run normally has no
// other open task.
macro_rules! task_candidates_sql {
    ($tables:literal, $limit:literal) => {
        concat!("SELECT t.*,r.workflow_type ", $tables, " ON r.id=t.workflow_run_id WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type=$3 AND t.status IN ('ready','leased') AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) AND (t.status='ready' OR (t.status='leased' AND t.task_type='workflow' AND t.lease_expires_at<=$4)) AND (t.available_at IS NULL OR t.available_at<=$5) AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$6) AND (t.task_type<>'workflow' OR COALESCE(t.payload->>'resume_source_kind','')='workflow_update' OR NOT EXISTS (SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' AND o.id<>t.id AND o.lease_expires_at>$7 AND COALESCE(o.payload->>'resume_source_kind','')<>'workflow_update')) ORDER BY t.priority,t.available_at,t.id LIMIT ", $limit)
    };
}
#[cfg(test)]
pub(super) use task_candidates_sql;
pub(super) const TASK_CANDIDATES_SQL: &str = task_candidates_sql!("FROM workflow_tasks t JOIN workflow_runs r", "100");
pub(super) const FIRST_TASK_CANDIDATES_SQL: &str = task_candidates_sql!("FROM workflow_tasks t JOIN workflow_runs r", "10");
/// An accepted update's workflow task (`create_update_task`).
fn update_task(payload: &Value) -> bool {
    payload["resume_source_kind"] == "workflow_update"
}
/// A signal record's place in `PendingMessageTask::signalFollows`: its
/// command sequence (unsequenced last), receipt and creation times, id.
pub(super) struct SignalOrder {
    sequence: Option<i64>,
    received_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    id: String,
}

impl SignalOrder {
    pub(super) fn read<DB: Backend>(row: &DB::Row) -> Result<Self> {
        Ok(Self {
            sequence: DB::optional_number(row, "command_sequence")?,
            received_at: DB::optional_instant(row, "received_at")?,
            created_at: DB::optional_instant(row, "created_at")?,
            id: DB::string(row, "id")?,
        })
    }

    pub(super) fn follows(&self, attempted: &Self) -> bool {
        if self.sequence != attempted.sequence {
            return match (self.sequence, attempted.sequence) {
                (None, _) => true,
                (_, None) => false,
                (Some(candidate), Some(attempted)) => candidate > attempted,
            };
        }
        for (candidate, attempted) in [(self.received_at, attempted.received_at), (self.created_at, attempted.created_at)] {
            if candidate != attempted {
                return candidate.is_some_and(|candidate| attempted.is_none_or(|attempted| candidate > attempted));
            }
        }
        self.id > attempted.id
    }
}


pub(super) const POLL_RECEIPT_CLEANUP_SQL: &str = "DELETE FROM dw_poll_receipts WHERE (namespace,worker_id,kind,request_id) IN (SELECT namespace,worker_id,kind,request_id FROM (SELECT p.namespace,p.worker_id,p.kind,p.request_id FROM dw_poll_receipts p JOIN workflow_tasks t ON t.id=p.task_id WHERE p.expires_at<=$1 AND (t.status!='leased' OR t.lease_expires_at<=$2) ORDER BY p.expires_at LIMIT $3) AS expired)";
pub(super) const WORKER_REGISTRATION_SQL: &str = "INSERT INTO workflow_worker_registrations(namespace,worker_id,task_queue,runtime,sdk_version,build_id,supported_workflow_types,supported_activity_types,capabilities,capability_manifest,last_heartbeat_at,created_at,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) ON CONFLICT(worker_id,namespace) DO UPDATE SET task_queue=excluded.task_queue,runtime=excluded.runtime,sdk_version=excluded.sdk_version,build_id=excluded.build_id,supported_workflow_types=excluded.supported_workflow_types,supported_activity_types=excluded.supported_activity_types,capabilities=excluded.capabilities,capability_manifest=excluded.capability_manifest,last_heartbeat_at=excluded.last_heartbeat_at,updated_at=excluded.updated_at";
/// A registration's build id as the pollers compare it: trimmed, and none
/// when blank. A task pinned to a build goes only to that build's workers.
pub(super) fn worker_build<DB: Backend>(row: &DB::Row) -> Result<Option<String>> {
    Ok(DB::optional_string(row, "build_id")?
        .map(|build| build.trim().to_owned())
        .filter(|build| !build.is_empty()))
}
enum FirstProbe {
    Replayed(Value),
    Claimed(Result<Option<Value>>),
}

/// The ID a test pause seam stops a poll by: a workflow poll's request ID,
/// or an activity poll's `poll_request_id`.
#[cfg(debug_assertions)]
fn poll_pause_id<'a>(
    kind: &str,
    body: &'a Value,
    request: Option<&'a super::workflow_poll_requests::WorkflowPollRequest>,
) -> Option<&'a str> {
    request.map(|request| request.id.as_str())
        .or_else(|| body.get("poll_request_id").and_then(Value::as_str).filter(|_| kind == "activity"))
}

/// How long after its own deadline a held poll's claim still waits for its
/// turn on the transition queue, and never less than the pool's acquisition
/// deadline (Server #1355).
pub(super) const POLL_CLAIM_MARGIN: Duration = Duration::from_secs(2);
/// How often a held history poll reads for commits made on another node.
const HISTORY_PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// Runs per statement of the shared timed history read (Server #1683).
const HISTORY_PROBE_BATCH: usize = 32;
pub(super) const HISTORY_PROBE_BATCH_SQL: &str = "SELECT id,last_history_sequence FROM workflow_runs WHERE id IN ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,$32)";

/// How long a transition waits its turn on the transition queue before it is
/// refused with HTTP 503 `storage_unavailable` (`transition_queue_timeout`).
/// Longer than the pool's acquisition deadline, so a transition ahead that is
/// waiting out a database stall (an HA failover) is waited for, not reported
/// as a pool timeout (Server #1355).
pub(super) const TRANSITION_QUEUE_DEADLINE: Duration = Duration::from_secs(30);

/// A writer's turn: the transition mutex, or with MySQL group commit on its
/// place at the head of the writer FIFO (Server #1683).
pub(super) enum TransitionPermit {
    Exclusive { _held: HeldTurn, _guard: tokio::sync::OwnedMutexGuard<()> },
    /// Boxed: a permit lives in every transaction, and debug-build futures
    /// copy transactions often (test threads have 2 MiB stacks).
    Grouping { _ticket: Box<super::writer_queue::Ticket<super::group_commit::Queued>> },
}

/// Logs a turn that kept every other writer waiting for long (Server #2102).
/// Dropped right before the turn passes on, so on SQLite the commit counts as
/// well. The other databases pass the turn on before their commit.
pub(super) struct HeldTurn {
    since: std::time::Instant,
    /// The code that asked for the turn.
    at: &'static std::panic::Location<'static>,
    /// How long the transaction took to begin.
    begin: Option<Duration>,
    /// When its commit started.
    commit: Option<std::time::Instant>,
}

impl HeldTurn {
    const LONG: Duration = Duration::from_secs(1);

    fn new(at: &'static std::panic::Location<'static>) -> Self {
        Self { since: std::time::Instant::now(), at, begin: None, commit: None }
    }

    /// The log line for a turn that ends at `end`, if it was long.
    fn report(&self, end: std::time::Instant) -> Option<Value> {
        let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        let held = end.saturating_duration_since(self.since);
        (held >= Self::LONG).then(|| json!({"event":"runtime_transition_held","held_ms":millis(held),"begin_ms":self.begin.map(millis),
            "commit_ms":self.commit.map(|commit| millis(end.saturating_duration_since(commit))),
            "operation":format!("{}:{}", Self::source(self.at.file()), self.at.line())}))
    }

    /// The path inside this crate. A program that embeds the Server compiles
    /// it with the path of its own build machine in front.
    fn source(file: &str) -> &str {
        file.rfind("src/runtime/").map_or(file, |start| &file[start..])
    }
}

impl Drop for HeldTurn {
    fn drop(&mut self) {
        if let Some(report) = self.report(std::time::Instant::now()) {
            eprintln!("{report}");
        }
    }
}

impl TransitionPermit {
    fn begun(mut self) -> Self {
        if let Self::Exclusive { _held: held, .. } = &mut self {
            held.begin = Some(held.since.elapsed());
        }
        self
    }

    pub(super) fn committing(&mut self) {
        if let Self::Exclusive { _held: held, .. } = self {
            held.commit = Some(std::time::Instant::now());
        }
    }
}

#[cfg(test)]
mod held_turn_tests {
    use super::*;

    #[test]
    fn a_long_turn_names_its_operation_and_a_short_one_says_nothing() {
        let at = std::panic::Location::caller();
        let mut turn = HeldTurn::new(at);
        assert_eq!(turn.report(turn.since + Duration::from_millis(999)), None);
        turn.begin = Some(Duration::from_millis(7));
        turn.commit = Some(turn.since + Duration::from_millis(500));
        let report = turn.report(turn.since + Duration::from_millis(5300)).unwrap();
        assert_eq!(report, json!({"event":"runtime_transition_held","held_ms":5300,"begin_ms":7,"commit_ms":4800,
            "operation":format!("src/runtime/store.rs:{}", at.line())}));
        assert_eq!(HeldTurn::source("/build/git/checkouts/server-1/abc/src/runtime/repair_pass.rs"), "src/runtime/repair_pass.rs");
    }

    #[tokio::test]
    async fn a_transition_knows_who_began_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("held.sqlite");
        let store = Store::<sqlx::Sqlite>::new(super::super::sqlite::open(path.to_str().unwrap()).await.unwrap());
        let (turn, line) = (store.queue_transition(), line!());
        let turn = turn.await.unwrap();
        let TransitionPermit::Exclusive { _held: held, .. } = &turn else { panic!("SQLite turns are exclusive") };
        assert_eq!((held.at.file(), held.at.line()), (file!(), line));
        drop(turn);
        store.close().await;
    }
}

pub(super) struct Store<DB: Backend> {
    pub(super) pool: Pool<DB>,
    transitions: Arc<Mutex<()>>,
    /// `DW_MYSQL_GROUP_COMMIT` (Server #1683): the writer FIFO and its counts.
    pub(super) grouped_transitions: Option<Arc<super::group_commit::GroupCommit>>,
    /// A group-commit member's store: any transition of its own is refused.
    pub(super) group_member: bool,
    /// A turn already won on the writer FIFO, used by the next transition
    /// this store (or a clone) begins: a lone or retried group member.
    pub(super) reserved_permit: Option<Arc<std::sync::Mutex<Option<TransitionPermit>>>>,
    /// Debug builds: the pool a group member's store reads through, which
    /// panics on use because no member may read outside its transaction.
    #[cfg(debug_assertions)]
    pub(super) group_audit_pool: Arc<std::sync::OnceLock<Pool<DB>>>,
    pub(super) wake: Arc<Notify>,
    pub(super) history_wakes: Arc<super::history_waits::HistoryWakes>,
    /// `DW_ASYNC_RUN_SUMMARY` (Server #1683): the projector's queue and the
    /// repair sweep, shared by every namespace store of this node.
    pub(super) run_summaries: Arc<super::async_run_summary::RunSummaries<DB>>,
    /// Server #1683 (D): open runs' cached summary folds, shared by the
    /// store's namespaces because they share its database.
    pub(super) summary_folds: Arc<super::terminal_summary::SummaryFolds>,
    /// Server #2063: the maintenance loop's walk over runs that may have
    /// lost a wake-up, shared by the store's namespaces.
    pub(super) lost_wakes: Arc<std::sync::Mutex<super::lost_wakes::Sweep>>,
    /// Server #2109: due timers this process found waiting for an input.
    pub(super) waiting_timers: Arc<std::sync::Mutex<super::due_timeouts::Waiting>>,
    pub(super) namespace: Arc<str>,
    pub(super) memo_codec: Arc<Semaphore>,
    pub(super) memo_size_limit: Option<usize>,
    pub(super) history_budget: super::history_budget::Config,
    pub(super) default_history_retention_days: i64,
    pub(super) ordered_condition_wait_authoring: bool,
    /// Server #1477: admit `failure.causes` on remote activity failure
    /// reports. Reader restrictions on retained chains apply regardless.
    pub(super) activity_failure_causes: bool,
    /// Server #1746 (slice 4): the operator's invocable carriers
    /// (`DW_INVOCABLE_CARRIERS_PATH`), set when the store is configured at
    /// open, before the recovery loop starts. One cell shared by every
    /// namespace's store and by the recovery loop's runtime, so a later
    /// `Runtime::with_invocable_carriers` reaches the loop too.
    pub(super) invocable_carriers: Arc<std::sync::RwLock<super::invocable_http::Carriers>>,
    /// Server #1598 (W3): strict Avro JSON workflow workers, while
    /// `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` is on.
    pub(super) strict_workflow: Option<super::avro_json_strict_workflow::Config>,
    pub(super) workflow_turn_mode: super::workflow_turns::Mode,
    /// The scheduler holds its own Store clone before the fixture is enabled.
    #[cfg(debug_assertions)]
    pub(super) grouped_timeout_fixture: Arc<std::sync::atomic::AtomicBool>,
    /// How long a claimed workflow task stays leased (DW_WORKFLOW_TASK_TIMEOUT).
    pub(super) workflow_task_lease_seconds: i64,
    pub(super) workflow_task_lost_lease_attention_threshold: i64,
    /// How long a claimed activity task stays leased (DW_ACTIVITY_TASK_TIMEOUT).
    pub(super) activity_task_lease_seconds: i64,
    /// How many attempts an activity gets when its policy names no number
    /// (DW_ACTIVITY_DEFAULT_MAX_ATTEMPTS); none means no limit.
    pub(super) activity_default_attempts: Option<i64>,
    /// How long a completion wait for an update lasts by default.
    pub(super) update_wait_seconds: i64,
    pub(super) search_attribute_limit: i64,
    /// When a silent registration stops counting (`server.workers.stale_after_seconds`).
    pub(super) worker_stale_after_seconds: i64,
    /// How long a silent registration is kept before it is deleted
    /// (DW_WORKER_REGISTRATION_RETENTION_SECONDS, Server #553).
    pub(super) worker_registration_retention_seconds: i64,
    /// How many abandoned workflow task leases a probe recovers at most
    /// (`server.polling.expired_workflow_task_recovery_scan_limit`).
    pub(super) workflow_task_recovery_scan_limit: i64,
    /// Bounds the repair payload encoding of recovered workflow tasks.
    pub(super) repair_codec: Arc<Semaphore>,
    /// When this server last ran a task repair pass, shared by its namespaces
    /// as PHP shares its loop throttle key.
    pub(super) repair_pass_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    pub(super) repair_loop_throttle_seconds: u64,
    pub(super) poll_sweep_config: super::poll_sweeps::Config,
    pub(super) poll_sweeps: Arc<super::poll_sweeps::Sweeps>,
    /// The storage pressure observation (Server #951), shared by every
    /// namespace's store, the request guard and the maintenance loop.
    pub(super) storage_admission: Arc<super::storage_admission::StorageAdmission>,
    /// The node's long-poll wait slots and probe permits (Server #982),
    /// shared by every namespace's store.
    pub(super) poll_capacity: Arc<super::poll_capacity::PollCapacity>,
    /// Held-poll probe read slots: the pool size less two, at least one
    /// (Server #1204, #1355).
    pub(super) probe_slots: Arc<Semaphore>,
    /// The one budget slot of the budgeted transaction that holds the
    /// transition queue, so it never waits behind probe reads (Server #1355).
    pub(super) transition_slot: Arc<Semaphore>,
    /// How long a transition waits its turn on the transition queue
    /// ([`TRANSITION_QUEUE_DEADLINE`]; Server #1355).
    pub(super) transition_queue_deadline: Duration,
    /// The maintenance loop's own pool ([`Store::for_maintenance`]); `None`
    /// shares `pool` (tests and offline commands).
    pub(super) maintenance_pool: Option<Pool<DB>>,
    // A per-store source-test clock for deterministic claim arithmetic. All
    // production claims continue to sample the existing canonical clock.
    #[cfg(test)]
    pub(super) test_claim_at: Option<DateTime<Utc>>,
    #[cfg(test)]
    pub(super) test_transitions: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    pub(super) test_continuation_gate: Arc<std::sync::Mutex<Option<Arc<super::commit_handoff_tests::CommitGate>>>>,
    #[cfg(test)]
    pub(super) test_group_commit_gate: Arc<std::sync::Mutex<Option<super::continuation_v2_tests::GroupCommitGate>>>,
    #[cfg(test)]
    pub(super) test_group_fault: Arc<std::sync::Mutex<Option<super::group_commit_tests::GroupFault>>>,
    /// Holds a v2 continuation between poll admission and its transaction.
    #[cfg(test)]
    pub(super) test_admission_gate: Arc<std::sync::Mutex<Option<Arc<super::commit_handoff_tests::CommitGate>>>>,
}
/// The `closed_reason` a terminal history event gives its run, or `None` for
/// an event that does not close the run.
fn closed_reason(event_type: &str) -> Option<&'static str> {
    Some(match event_type {
        "WorkflowCompleted" => "completed",
        "WorkflowContinuedAsNew" => "continued",
        "WorkflowFailed" => "failed",
        "WorkflowCancelled" => "cancelled",
        "WorkflowTerminated" => "terminated",
        "WorkflowTimedOut" => "timed_out",
        _ => return None,
    })
}
/// A ULID that sorts after every earlier one from this process, as Laravel's
/// (Symfony's) generator does. Rows created in the same millisecond, such as
/// the activity tasks of one completion, keep their creation order in
/// `ORDER BY available_at,id`.
pub(super) fn id() -> String {
    static GENERATOR: std::sync::Mutex<ulid::Generator> =
        std::sync::Mutex::new(ulid::Generator::new());
    let mut generator = GENERATOR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Overflow needs 2^80 identifiers in one millisecond.
    generator
        .generate()
        .unwrap_or_else(|_| Ulid::new())
        .to_string()
}

/// The distinct, non-empty signal IDs a history page's `SignalReceived`
/// events name: the only signal records its hydration reads.
fn page_signal_ids(events: &[Value]) -> std::collections::BTreeSet<String> {
    events
        .iter()
        .filter(|event| event["event_type"] == "SignalReceived")
        .filter_map(|event| event["payload"]["signal_id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A consumed signal's record and what its application wrote: its command,
/// and the instance stream position its `MessageCursorAdvanced` reached.
/// Shared by every backend (Server #1922).
pub(super) const SIGNAL_APPLICATION_SQL: &str = "SELECT s.workflow_sequence,s.workflow_command_id,s.workflow_instance_id,c.message_sequence FROM workflow_signal_records s LEFT JOIN workflow_commands c ON c.id=s.workflow_command_id AND c.workflow_instance_id=s.workflow_instance_id WHERE s.id=$1 AND s.workflow_run_id=$2 AND s.workflow_sequence IS NOT NULL";

/// The signal applications a delivered history holds (Server #1922). Native
/// applies a signal in one transaction. That transaction always advances the
/// instance message cursor to the signal's position. It also records
/// `SignalApplied` when a signal wait or the run's contract took the signal,
/// and `ConditionWaitSatisfied` when an unmarked condition wait did. A marked
/// condition wait leaves only the cursor advance.
#[derive(Default)]
struct SignalApplications {
    commands: std::collections::HashSet<String>,
    signals: std::collections::HashSet<String>,
    cursors: std::collections::HashSet<(String, i64)>,
}

impl SignalApplications {
    fn read(events: &[Value]) -> Self {
        let mut applications = Self::default();
        let text = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
        for event in events {
            let payload = &event["payload"];
            match event["event_type"].as_str() {
                Some("SignalApplied") => {
                    applications.commands.extend([text(&event["workflow_command_id"]), text(&payload["workflow_command_id"])].into_iter().flatten());
                    applications.signals.extend(text(&payload["signal_id"]));
                }
                Some("ConditionWaitSatisfied") => applications.signals.extend(text(&payload["workflow_signal_id"])),
                Some("MessageCursorAdvanced") => {
                    if let (Some(stream), Some(position)) = (text(&payload["stream_key"]), payload["new_position"].as_i64()) {
                        applications.cursors.insert((stream, position));
                    }
                }
                _ => {}
            }
        }
        applications
    }

    fn holds(&self, signal_id: &str, command_id: &str, instance: Option<&str>, position: Option<i64>) -> bool {
        self.signals.contains(signal_id)
            || self.commands.contains(command_id)
            || instance.zip(position).is_some_and(|(instance, position)| self.cursors.contains(&(format!("instance:{instance}"), position)))
    }
}

/// Sets each `SignalReceived` event's late `workflow_sequence` from
/// `sequences`, keyed by signal ID, unless the event already carries one.
fn fill_signal_sequences(events: &mut [Value], sequences: &std::collections::HashMap<String, i64>) {
    for event in events.iter_mut().filter(|event| event["event_type"] == "SignalReceived") {
        let sequence = event["payload"]["signal_id"].as_str().and_then(|id| sequences.get(id)).copied();
        if let (Some(sequence), Some(payload)) = (sequence, event["payload"].as_object_mut()) {
            if payload.get("workflow_sequence").is_none_or(Value::is_null) {
                payload.insert("workflow_sequence".into(), json!(sequence));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn a_delivered_history_holds_a_signals_application_only_by_its_own_evidence() {
    let applications = SignalApplications::read(&[
        json!({"event_type":"SignalApplied","workflow_command_id":"command-a","payload":{"signal_id":"signal-a"}}),
        json!({"event_type":"SignalApplied","workflow_command_id":null,"payload":{"workflow_command_id":"command-b"}}),
        json!({"event_type":"ConditionWaitSatisfied","payload":{"workflow_signal_id":"signal-c"}}),
        json!({"event_type":"MessageCursorAdvanced","payload":{"stream_key":"instance:run-d","new_position":4}}),
        // Neither names a signal's application.
        json!({"event_type":"SignalReceived","workflow_command_id":"command-e","payload":{"signal_id":"signal-e"}}),
        json!({"event_type":"ConditionWaitOpened","payload":{"workflow_signal_id":"signal-f"}}),
    ]);
    assert!(applications.holds("signal-a", "other", None, None));
    assert!(applications.holds("other", "command-a", None, None));
    assert!(applications.holds("other", "command-b", None, None));
    assert!(applications.holds("signal-c", "other", None, None));
    assert!(applications.holds("other", "other", Some("run-d"), Some(4)));
    assert!(!applications.holds("other", "other", Some("run-d"), Some(5)));
    assert!(!applications.holds("other", "other", Some("run-x"), Some(4)));
    assert!(!applications.holds("other", "other", Some("run-d"), None));
    assert!(!applications.holds("signal-e", "command-e", None, None));
    assert!(!applications.holds("signal-f", "other", None, None));
}

#[cfg(test)]
#[test]
fn mysql_converts_the_signal_application_statement() {
    // Server #1922: each position once, in ascending order.
    let statement = <sqlx::MySql as super::backend::Backend>::statement(SIGNAL_APPLICATION_SQL);
    assert_eq!(statement.matches('?').count(), 2, "{statement}");
    assert!(!statement.contains('$'), "{statement}");
}

#[cfg(test)]
#[test]
fn a_history_page_reads_only_its_own_signal_records() {
    let signal = |id: &str| json!({"event_type":"SignalReceived","payload":{"signal_id":id}});
    let page = [signal("b"), signal("a"), signal("a"), signal(""), json!({"event_type":"TimerFired","payload":{"signal_id":"c"}}),
        json!({"event_type":"SignalReceived","payload":{}})];
    assert_eq!(page_signal_ids(&page).into_iter().collect::<Vec<_>>(), ["a", "b"]);
    // One event, one record, however many signals the run holds.
    assert_eq!(page_signal_ids(&[signal("only")]).len(), 1);
    assert!(page_signal_ids(&[]).is_empty());
}

// Server #1767: a signal's or update's stored value and command embed the
// caller's arguments. A map-valued argument must encode to the same bytes on
// every preparation, so a retried request names the same content-addressed
// external object instead of registering a second one.
#[cfg(test)]
#[tokio::test]
async fn control_arguments_with_maps_prepare_the_same_bytes_every_time() {
    use crate::codec::{Value as Datum, ValueCodec};
    let codec = ValueCodec::new().unwrap();
    let map = Datum::Map((0..16).map(|index| (format!("field-{index}"), Datum::Long(index))).collect());
    for arguments in [Datum::Array(vec![map.clone()]), Datum::Array(vec![map.clone(), Datum::Null])] {
        let blob = codec.encode(&arguments).unwrap();
        let first = prepare_control_arguments(Arc::new(Semaphore::new(1)), "notify".into(), blob.clone(), "invalid_signal_arguments", true)
            .await
            .unwrap();
        for _ in 0..32 {
            let again = prepare_control_arguments(Arc::new(Semaphore::new(1)), "notify".into(), blob.clone(), "invalid_signal_arguments", true)
                .await
                .unwrap();
            assert_eq!((&again.value, &again.command), (&first.value, &first.command));
        }
    }
}

// Server #1794: the blobs prepared from a caller's arguments keep the
// caller's map order. A sorted map prepares the bytes `encode` writes, and a
// map-rooted request still lists its values in key order.
#[cfg(test)]
#[tokio::test]
async fn control_arguments_keep_the_callers_map_order() {
    use crate::codec::{OrderedValue as Ordered, Value as Datum, ValueCodec};
    let codec = ValueCodec::new().unwrap();
    let prepare = |blob: String| prepare_control_arguments(Arc::new(Semaphore::new(1)), "notify".into(), blob, "invalid_signal_arguments", true);
    let entries = |pairs: &[(&str, i64)]| Ordered::Map(pairs.iter().map(|(key, value)| ((*key).to_owned(), Ordered::Long(*value))).collect());
    let unsorted = entries(&[("b", 1), ("a", 2)]);
    let command = |arguments: Ordered| Ordered::Map(vec![("arguments".into(), arguments), ("name".into(), Ordered::String("notify".into())),
        ("validation_errors".into(), Ordered::Array(vec![]))]);

    let blob = codec.encode_ordered_value(&Ordered::Array(vec![unsorted.clone()])).unwrap();
    let prepared = prepare(blob.clone()).await.unwrap();
    assert_eq!(prepared.arguments, blob);
    assert_eq!(prepared.value, codec.encode_ordered_value(&unsorted).unwrap());
    assert_eq!(prepared.command, codec.encode_ordered_value(&command(Ordered::Array(vec![unsorted.clone()]))).unwrap());

    let rooted = codec.encode_ordered_value(&Ordered::Map(vec![("z".into(), unsorted.clone()), ("a".into(), Ordered::Long(7))])).unwrap();
    let prepared = prepare(rooted).await.unwrap();
    let listed = Ordered::Array(vec![Ordered::Long(7), unsorted.clone()]);
    assert_eq!(prepared.arguments, codec.encode_ordered_value(&listed).unwrap());
    assert_eq!(prepared.value, prepared.arguments);
    assert_eq!(prepared.command, codec.encode_ordered_value(&command(listed)).unwrap());

    let sorted = Datum::Array(vec![Datum::Map([("a".to_owned(), Datum::Long(2)), ("b".to_owned(), Datum::Long(1))].into()), Datum::Null]);
    let prepared = prepare(codec.encode(&sorted).unwrap()).await.unwrap();
    assert_eq!(prepared.value, codec.encode(&sorted).unwrap());
    assert_eq!(prepared.command, codec.encode(&Datum::Map([("arguments".to_owned(), sorted.clone()), ("name".to_owned(), Datum::String("notify".into())),
        ("validation_errors".to_owned(), Datum::Array(vec![]))].into())).unwrap());
}

// Hydration never reads a record the page does not name. The run's other
// record holds a sequence that cannot be decoded (SQLite keeps the text in
// an integer column), so a run-wide read fails where a page-scoped one
// succeeds; a same-ID record of another run stays fenced out.
#[cfg(test)]
#[tokio::test]
async fn signal_hydration_reads_no_record_outside_the_page() {
    use sqlx::Connection;
    let mut connection = sqlx::SqliteConnection::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE workflow_signal_records (id TEXT, workflow_run_id TEXT, workflow_sequence INTEGER)")
        .execute(&mut connection)
        .await
        .unwrap();
    for (id, run, sequence) in [("page", "run", "7"), ("unrelated", "run", "not-a-sequence"), ("fenced", "other", "9")] {
        sqlx::query("INSERT INTO workflow_signal_records VALUES ($1, $2, $3)")
            .bind(id)
            .bind(run)
            .bind(sequence)
            .execute(&mut connection)
            .await
            .unwrap();
    }
    let mut events = vec![
        json!({"event_type":"SignalReceived","payload":{"signal_id":"page"}}),
        json!({"event_type":"SignalReceived","payload":{"signal_id":"fenced"}}),
    ];
    Store::<sqlx::Sqlite>::with_signal_sequences(&mut connection, "run", &mut events).await.unwrap();
    assert_eq!(events[0]["payload"]["workflow_sequence"], 7, "{events:?}");
    assert!(events[1]["payload"].get("workflow_sequence").is_none(), "{events:?}");
}

#[cfg(test)]
#[test]
fn identifiers_keep_creation_order_within_a_millisecond() {
    let ids: Vec<String> = (0..10_000).map(|_| id()).collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
}
pub(super) fn now() -> DateTime<Utc> {
    let millis = Utc::now().timestamp_millis();
    #[cfg(debug_assertions)]
    let millis = millis.saturating_add(super::simulation::clock_offset_ms());
    DateTime::from_timestamp_millis(millis).expect("current timestamp")
}
fn after(seconds: i64) -> DateTime<Utc> {
    now() + chrono::Duration::seconds(seconds)
}

/// As PHP's `ActivityTaskController::poll` (since 2.11.0): an activity poll
/// answer carries `server_time`, the clock its lease expiry is measured
/// against. Published SDKs refuse a claimed activity without it.
pub(super) fn activity_server_time(kind: &str, mut answer: Value) -> Value {
    if kind == "activity" {
        answer["server_time"] = json!(super::activity_lease_renewal::micros(now()));
    }
    answer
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
    pub(super) fn query(sql: &'static str) -> sqlx::query::Query<'static, DB, DB::Arguments> {
        #[cfg(test)]
        super::sql_counts::record(sql);
        super::run_snapshot::observe::<DB>(sql);
        // Dialect conversion starts from a compiled static template. Runtime
        // values are always encoded by bind(), never interpolated into SQL.
        sqlx::query(sqlx::AssertSqlSafe(DB::statement(sql)))
    }
    pub(super) fn scalar(
        sql: &'static str,
    ) -> sqlx::query::QueryScalar<'static, DB, i64, DB::Arguments> {
        #[cfg(test)]
        super::sql_counts::record(sql);
        super::run_snapshot::observe::<DB>(sql);
        sqlx::query_scalar(sqlx::AssertSqlSafe(DB::statement(sql)))
    }
    pub(super) fn new(pool: Pool<DB>) -> Self {
        let probe_slots = super::probe_connections::slots(pool.options().get_max_connections());
        Self {
            pool,
            transitions: Arc::default(),
            grouped_transitions: (DB::GROUP_COMMIT && super::group_commit::requested()).then(Arc::default),
            group_member: false,
            reserved_permit: None,
            #[cfg(debug_assertions)]
            group_audit_pool: Arc::default(),
            wake: Arc::new(Notify::new()),
            history_wakes: Arc::default(),
            summary_folds: Arc::default(),
            lost_wakes: Arc::default(),
            waiting_timers: Arc::default(),
            run_summaries: Arc::new(super::async_run_summary::RunSummaries::new(
                DB::ASYNC_SUMMARY_BEGIN.is_some() && super::async_run_summary::requested(),
            )),
            namespace: "default".into(),
            memo_codec: Arc::new(Semaphore::new(1)),
            memo_size_limit: Some(262_144),
            history_budget: super::history_budget::Config::default(),
            default_history_retention_days: crate::config_audit::DEFAULT_HISTORY_RETENTION_DAYS,
            ordered_condition_wait_authoring: matches!(
                std::env::var("DW_ORDERED_CONDITION_WAIT_AUTHORING").as_deref(),
                Ok("1" | "true")
            ),
            activity_failure_causes: false,
            invocable_carriers: Arc::default(),
            strict_workflow: None,
            workflow_turn_mode: super::workflow_turns::Mode::Disabled,
            #[cfg(debug_assertions)]
            grouped_timeout_fixture: Default::default(),
            workflow_task_lease_seconds: 60,
            workflow_task_lost_lease_attention_threshold: std::env::var("DW_V2_WORKFLOW_TASK_LOST_LEASE_ATTENTION_THRESHOLD")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|threshold| *threshold > 0)
                .unwrap_or(super::task_attention::DEFAULT_THRESHOLD),
            activity_task_lease_seconds: 300,
            activity_default_attempts: None,
            update_wait_seconds: 10,
            search_attribute_limit: 100,
            worker_stale_after_seconds: 30,
            worker_registration_retention_seconds: super::query_authority::DEFAULT_WORKER_REGISTRATION_RETENTION_SECONDS,
            workflow_task_recovery_scan_limit: 5,
            repair_codec: Arc::new(Semaphore::new(1)),
            repair_pass_at: Arc::default(),
            repair_loop_throttle_seconds: crate::config_audit::DEFAULT_REPAIR_LOOP_THROTTLE_SECONDS,
            poll_sweep_config: super::poll_sweeps::Config::default(),
            poll_sweeps: Arc::default(),
            storage_admission: Arc::default(),
            poll_capacity: Arc::default(),
            probe_slots,
            transition_slot: Arc::new(Semaphore::new(1)),
            transition_queue_deadline: TRANSITION_QUEUE_DEADLINE,
            maintenance_pool: None,
            #[cfg(test)]
            test_claim_at: None,
            #[cfg(test)]
            test_transitions: Arc::default(),
            #[cfg(test)]
            test_continuation_gate: Arc::default(),
            #[cfg(test)]
            test_group_commit_gate: Arc::default(),
            #[cfg(test)]
            test_group_fault: Arc::default(),
            #[cfg(test)]
            test_admission_gate: Arc::default(),
        }
    }
    pub(super) fn in_namespace(&self, namespace: &str) -> Self {
        Self {
            pool: self.pool.clone(),
            transitions: self.transitions.clone(),
            grouped_transitions: self.grouped_transitions.clone(),
            group_member: self.group_member,
            reserved_permit: self.reserved_permit.clone(),
            #[cfg(debug_assertions)]
            group_audit_pool: self.group_audit_pool.clone(),
            wake: self.wake.clone(),
            history_wakes: self.history_wakes.clone(),
            run_summaries: self.run_summaries.clone(),
            summary_folds: self.summary_folds.clone(),
            lost_wakes: self.lost_wakes.clone(),
            waiting_timers: self.waiting_timers.clone(),
            namespace: namespace.into(),
            memo_codec: self.memo_codec.clone(),
            memo_size_limit: self.memo_size_limit,
            history_budget: self.history_budget,
            default_history_retention_days: self.default_history_retention_days,
            ordered_condition_wait_authoring: self.ordered_condition_wait_authoring,
            activity_failure_causes: self.activity_failure_causes,
            invocable_carriers: self.invocable_carriers.clone(),
            strict_workflow: self.strict_workflow.clone(),
            workflow_turn_mode: self.workflow_turn_mode,
            #[cfg(debug_assertions)]
            grouped_timeout_fixture: self.grouped_timeout_fixture.clone(),
            workflow_task_lease_seconds: self.workflow_task_lease_seconds,
            workflow_task_lost_lease_attention_threshold: self.workflow_task_lost_lease_attention_threshold,
            activity_task_lease_seconds: self.activity_task_lease_seconds,
            activity_default_attempts: self.activity_default_attempts,
            update_wait_seconds: self.update_wait_seconds,
            search_attribute_limit: self.search_attribute_limit,
            worker_stale_after_seconds: self.worker_stale_after_seconds,
            worker_registration_retention_seconds: self.worker_registration_retention_seconds,
            workflow_task_recovery_scan_limit: self.workflow_task_recovery_scan_limit,
            repair_codec: self.repair_codec.clone(),
            repair_pass_at: self.repair_pass_at.clone(),
            repair_loop_throttle_seconds: self.repair_loop_throttle_seconds,
            poll_sweep_config: self.poll_sweep_config,
            poll_sweeps: self.poll_sweeps.clone(),
            storage_admission: self.storage_admission.clone(),
            poll_capacity: self.poll_capacity.clone(),
            probe_slots: self.probe_slots.clone(),
            transition_slot: self.transition_slot.clone(),
            transition_queue_deadline: self.transition_queue_deadline,
            maintenance_pool: self.maintenance_pool.clone(),
            #[cfg(test)]
            test_claim_at: self.test_claim_at,
            #[cfg(test)]
            test_transitions: self.test_transitions.clone(),
            #[cfg(test)]
            test_continuation_gate: self.test_continuation_gate.clone(),
            #[cfg(test)]
            test_group_commit_gate: self.test_group_commit_gate.clone(),
            #[cfg(test)]
            test_group_fault: self.test_group_fault.clone(),
            #[cfg(test)]
            test_admission_gate: self.test_admission_gate.clone(),
        }
    }

    pub(super) fn with_ordered_condition_wait_authoring(&self, enabled: bool) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.ordered_condition_wait_authoring = enabled;
        store
    }

    pub(super) fn with_strict_workflow(&self, config: Option<super::avro_json_strict_workflow::Config>) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.strict_workflow = config;
        store
    }

    pub(super) fn with_activity_default_attempts(&self, attempts: Option<i64>) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.activity_default_attempts = attempts;
        store
    }

    pub(super) fn with_activity_failure_causes(&self, enabled: bool) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.activity_failure_causes = enabled;
        store
    }

    pub(super) fn with_invocable_carriers(&self, carriers: super::invocable_http::Carriers) -> Self {
        *self.invocable_carriers.write().unwrap_or_else(|error| error.into_inner()) = carriers;
        self.in_namespace(&self.namespace)
    }

    /// The configured invocable carriers.
    pub(super) fn carriers(&self) -> super::invocable_http::Carriers {
        self.invocable_carriers.read().unwrap_or_else(|error| error.into_inner()).clone()
    }

    pub(super) async fn database_live(&self) -> bool {
        Self::query("SELECT 1").execute(&self.pool).await.is_ok()
    }
    pub(super) async fn schema_ready(&self) -> bool {
        if !DB::history_ready(&self.pool).await {
            return false;
        }
        for query in [
            "SELECT id,namespace,current_run_id FROM workflow_instances LIMIT 0",
            "SELECT id,status,closed_reason,closed_at,last_progress_at,arguments,output,last_history_sequence,last_command_sequence,run_deadline_at FROM workflow_runs LIMIT 0",
            "SELECT id,sequence,payload,recorded_at FROM workflow_history_events LIMIT 0",
            "SELECT id,status,payload,lease_owner,lease_expires_at,attempt_count FROM workflow_tasks LIMIT 0",
            "SELECT id,sequence,activity_type,status,arguments,result,retry_policy,exception,attempt_count,current_attempt_id,parallel_group_path FROM activity_executions LIMIT 0",
            "SELECT id,workflow_task_id,attempt_number,status FROM activity_attempts LIMIT 0",
            "SELECT id,workflow_run_id,source_kind,source_id,propagation_kind,failure_category,non_retryable,handled,exception_class,message FROM workflow_failures LIMIT 0",
            "SELECT id,workflow_run_id,sequence,status,delay_seconds,fire_at,fired_at FROM workflow_run_timers LIMIT 0",
            "SELECT id,workflow_command_id,workflow_run_id,signal_name,signal_wait_id,status,arguments FROM workflow_signal_records LIMIT 0",
            "SELECT id,workflow_run_id,command_sequence,message_sequence,status,target_scope,rejection_reason,accepted_at,applied_at,rejected_at,payload FROM workflow_commands LIMIT 0",
            "SELECT namespace,worker_id,supported_workflow_types,supported_activity_types FROM workflow_worker_registrations LIMIT 0",
            "SELECT task_id,receipt FROM dw_task_completions LIMIT 0",
            "SELECT request_id,task_id,attempt,response,expires_at FROM dw_poll_receipts LIMIT 0",
            "SELECT value,expiration FROM dw_query_cache LIMIT 0",
            "SELECT id,workflow_command_id,workflow_run_id,update_name,status,arguments,result FROM workflow_updates LIMIT 0",
            "SELECT id,parent_workflow_run_id,sequence,status,resolved_child_run_id,metadata FROM workflow_child_calls LIMIT 0",
            "SELECT id,parent_workflow_run_id,child_workflow_run_id,sequence FROM workflow_links LIMIT 0",
            "SELECT id,schedule_id,namespace,status,spec,action,next_fire_at,remaining_actions,fires_count FROM workflow_schedules LIMIT 0",
            "SELECT workflow_schedule_id,sequence,event_type,payload,occurrence_at_utc FROM workflow_schedule_history_events LIMIT 0",
        ] {
            if Self::query(query).execute(&self.pool).await.is_err() {
                return false;
            }
        }
        true
    }

    pub(super) async fn close(&self) {
        self.pool.close().await;
        if let Some(maintenance) = &self.maintenance_pool {
            maintenance.close().await;
        }
    }

    /// Give the maintenance loop its own connection (Server #1355): one
    /// connection with the request pool's options, hooks and connect
    /// options, opened when the loop first needs it. The node still opens
    /// at most `statement_cache::POOL_CONNECTIONS` connections.
    pub(super) fn with_maintenance_pool(mut self) -> Self {
        self.maintenance_pool = Some(
            self.pool.options().clone()
                .max_connections(crate::statement_cache::MAINTENANCE_CONNECTIONS)
                .min_connections(0)
                .connect_lazy_with((*self.pool.connect_options()).clone()),
        );
        self
    }

    /// This store on the maintenance pool: timers, schedules, repair,
    /// retention and offer-window refresh never borrow a request connection,
    /// so during a database stall they cannot take the connection held polls
    /// leave free for producers and registrations.
    pub(super) fn for_maintenance(&self) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        if let Some(maintenance) = &self.maintenance_pool {
            store.pool = maintenance.clone();
        }
        store
    }
    /// Wait for this transition's turn on the transition queue (FIFO).
    ///
    /// Waiting for the turn is waiting for the transition ahead to finish,
    /// which during a database stall means waiting out the stall with it
    /// (Server #1355). It is bounded by the transition queue deadline, not
    /// by the pool's five-second acquisition deadline, and running out of
    /// it is reported as `transition_queue_timeout`, not as a pool timeout.
    /// A timed-out waiter never abandons FIFO and continues to the database
    /// anyway.
    #[track_caller]
    pub(super) fn queue_transition(&self) -> impl Future<Output = Result<TransitionPermit>> {
        self.queue_transition_at(None, std::panic::Location::caller())
    }

    /// [`queue_transition`](Self::queue_transition), giving up at `until`
    /// when that comes first: a held poll's claim stops waiting when nobody
    /// reads its answer any more (Server #1355). It still waits at least the
    /// pool's acquisition deadline, so a poll that is out of time (or never
    /// had any, `timeout_seconds: 0`) queues no shorter than it used to.
    #[track_caller]
    pub(super) fn queue_transition_until(&self, until: Option<tokio::time::Instant>) -> impl Future<Output = Result<TransitionPermit>> {
        self.queue_transition_at(until, std::panic::Location::caller())
    }

    async fn queue_transition_at(
        &self,
        until: Option<tokio::time::Instant>,
        at: &'static std::panic::Location<'static>,
    ) -> Result<TransitionPermit> {
        if self.group_member {
            return Err(super::group_commit::boundary());
        }
        if let Some(permit) = self.reserved_permit.as_ref().and_then(|slot| slot.lock().expect("reserved permit").take()) {
            return Ok(permit);
        }
        let deadline = self.transition_deadline(until);
        let queued = if let Some(group) = &self.grouped_transitions {
            TransitionPermit::Grouping { _ticket: Box::new(group.exclusive(deadline).await?) }
        } else {
            let guard = tokio::time::timeout_at(deadline, self.transitions.clone().lock_owned())
                .await.map_err(|_| super::RuntimeError::TransitionQueueTimeout)?;
            TransitionPermit::Exclusive { _held: HeldTurn::new(at), _guard: guard }
        };
        #[cfg(debug_assertions)]
        {
            if super::simulation::take_transition_fault() {
                return Err(super::RuntimeError::TransitionQueueTimeout);
            }
            super::simulation::record_transition();
        }
        #[cfg(test)]
        self.test_transitions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(queued)
    }

    pub(super) fn transition_deadline(&self, until: Option<tokio::time::Instant>) -> tokio::time::Instant {
        let now = tokio::time::Instant::now();
        let deadline = now + self.transition_queue_deadline;
        let floor = now + self.pool.options().get_acquire_timeout();
        until.map_or(deadline, |until| until.max(floor).min(deadline))
    }

    #[track_caller]
    pub(super) fn begin(&self) -> impl Future<Output = Result<Transaction<'static, DB>>> {
        let at = std::panic::Location::caller();
        async move {
            // Queue before borrowing a connection so readers keep the other
            // pool slots. Once it is this transition's turn, borrowing the
            // connection keeps the pool's acquisition deadline: a pool that has
            // no free connection then is a real pool timeout.
            let queued = self.queue_transition_at(None, at).await?;
            self.begin_with_permit(queued).await
        }
    }

    pub(super) async fn begin_with_permit(&self, queued: TransitionPermit) -> Result<Transaction<'static, DB>> {
        DB::begin(&self.pool)
            .await
            .map(|inner| {
                Transaction::new(inner, self.history_budget, self.workflow_turn_mode.enrollment(self.worker_stale_after_seconds),
                    Some(queued.begun()), Some(self.history_wakes.clone()))
                    .deferring_summaries(self.deferred_summaries())
                    .folding_summaries(self.summary_folds.clone())
                    .leasing_workflow_tasks_for(self.workflow_task_lease_seconds)
            })
    }

    /// The node's run-summary projector when `DW_ASYNC_RUN_SUMMARY` applies
    /// (Server #1683). Its first use gives it the maintenance pool, so the
    /// projector never takes a request or probe connection.
    fn deferred_summaries(&self) -> Option<Arc<super::async_run_summary::RunSummaries<DB>>> {
        if !self.run_summaries.enabled() {
            return None;
        }
        self.run_summaries.configure(|| (self.maintenance_pool.clone().unwrap_or_else(|| self.pool.clone()), self.history_budget));
        Some(self.run_summaries.clone())
    }
    /// A background transition (Server #1355): its turn on the transition
    /// queue first, giving up at `until`, then the budget's transition slot
    /// and a connection, so it never holds the connection held polls leave
    /// free. The order matters: a transition that held a budget slot while
    /// waiting for its turn could leave the transition ahead without a slot.
    /// Only the queue holder takes the transition slot, so it never waits
    /// behind probe reads either. Callers begin the transaction with
    /// [`begin_on`](Self::begin_on) and return the connection with
    /// `ProbeConnection::finish` after it ends.
    #[track_caller]
    pub(super) fn queue_budgeted_transition(
        &self,
        until: Option<tokio::time::Instant>,
    ) -> impl Future<Output = Result<(TransitionPermit, super::probe_connections::ProbeConnection<DB>)>> {
        let at = std::panic::Location::caller();
        async move {
            let queued = self.queue_transition_at(until, at).await?;
            let connection = self.budgeted_connection(&self.transition_slot).await?;
            Ok((queued, connection))
        }
    }

    /// The transaction of a transition on a connection the caller holds.
    pub(super) async fn begin_on<'c>(
        &self,
        connection: &'c mut DB::Connection,
        queued: TransitionPermit,
    ) -> Result<Transaction<'c, DB>> {
        let inner = DB::begin_on(connection).await?;
        Ok(Transaction::new(inner, self.history_budget, self.workflow_turn_mode.enrollment(self.worker_stale_after_seconds),
            Some(queued.begun()), Some(self.history_wakes.clone()))
            .deferring_summaries(self.deferred_summaries())
                    .folding_summaries(self.summary_folds.clone())
                    .leasing_workflow_tasks_for(self.workflow_task_lease_seconds))
    }

    /// [`begin_read`](Self::begin_read) on a connection the caller holds.
    pub(super) async fn begin_read_on<'c>(&self, connection: &'c mut DB::Connection) -> Result<Transaction<'c, DB>> {
        Ok(Transaction::new(DB::begin_read_on(connection).await?, self.history_budget, Default::default(), None, None))
    }

    // Reads that change nothing use one consistent read-only snapshot instead
    // of the transition lock, so they neither wait for nor delay transitions.
    pub(super) async fn begin_read(&self) -> Result<Transaction<'static, DB>> {
        Ok(Transaction::new(
            self.pool.begin_with(DB::READ_SNAPSHOT_BEGIN).await?,
            self.history_budget,
            Default::default(),
            None,
            None,
        ))
    }
    /// A read-only snapshot that is fixed even on a MySQL server configured
    /// below REPEATABLE READ, for a lock-free answer that is only correct if
    /// every read shares one committed state (Server #1057).
    pub(super) async fn begin_repeatable_read(&self) -> Result<Transaction<'static, DB>> {
        Ok(Transaction::new(
            self.pool.begin_with(DB::REPEATABLE_READ_SNAPSHOT_BEGIN).await?,
            self.history_budget,
            Default::default(),
            None,
            None,
        ))
    }
    #[cfg(test)]
    pub(crate) async fn start(
        &self,
        body: Value,
        memo: super::memos::PreparedMemo,
        external: Option<super::external_resolution::PreparedExternal>,
        context: Option<Value>,
    ) -> Result<Value> {
        self.start_with_observability_context(body, memo, external, context, None).await
    }

    pub(super) async fn start_with_observability_context(
        &self,
        body: Value,
        memo: super::memos::PreparedMemo,
        external: Option<super::external_resolution::PreparedExternal>,
        context: Option<Value>,
        observability_context: Option<Value>,
    ) -> Result<Value> {
        self.start_command(body, memo, external, context, false, observability_context).await
    }

    /// A bridge adapter's start (Server #776). Under the transition lock and
    /// before anything is written, in the bridge's order: a draining queue,
    /// then an instance another namespace holds, then one reserved for
    /// another type. Each is refused as a `Protocol` whose `bridge` field
    /// names the decision, so no state change between a read and the write
    /// can turn into another answer.
    pub(crate) async fn bridge_start(
        &self,
        body: Value,
        memo: super::memos::PreparedMemo,
        external: Option<super::external_resolution::PreparedExternal>,
        context: Option<Value>,
    ) -> Result<Value> {
        self.start_command(body, memo, external, context, true, None).await
    }

    async fn start_command(
        &self,
        body: Value,
        memo: super::memos::PreparedMemo,
        external: Option<super::external_resolution::PreparedExternal>,
        context: Option<Value>,
        bridge: bool,
        observability_context: Option<Value>,
    ) -> Result<Value> {
        let mut tx = self.begin().await?;
        let arguments = external.as_ref().map(|prepared| prepared.stored());
        if let Some(prepared) = &external {
            self.claim_external_in(&mut tx, &prepared.reference, &prepared.uri)
                .await?;
        }
        let request = super::start_request::validate(&body)?;
        // The controller validates search attribute values against the
        // namespace's registry before the reservation and routing checks.
        let search_attributes =
            Self::validate_start_search_attributes(&mut tx, &self.namespace, &body["search_attributes"]).await?;
        if bridge {
            let refusal = |decision: Value| super::RuntimeError::Protocol { status: StatusCode::CONFLICT,
                response: json!({"reason":"bridge_start_refused","bridge":decision}) };
            if let Some(block) = Self::routing_block(&mut tx, &self.namespace, &request.task_queue, self.worker_stale_after_seconds).await? {
                return Err(refusal(json!({"refusal":"task_queue_draining","block":block})));
            }
            if let Some(workflow_id) = &request.workflow_id
                && let Some(instance) = Self::query("SELECT workflow_type,namespace FROM workflow_instances WHERE id=$1")
                    .bind(workflow_id.as_str()).fetch_optional(&mut *tx).await?
            {
                if DB::optional_string(&instance, "namespace")?.as_deref() != Some(self.namespace.as_ref()) {
                    return Err(refusal(json!({"refusal":"instance_unavailable"})));
                }
                let reserved_type = DB::string(&instance, "workflow_type")?;
                if reserved_type != request.workflow_type {
                    return Err(refusal(json!({"refusal":"instance_reserved_for_type","reserved_type":reserved_type})));
                }
            }
        }
        // `TaskQueueRoutingGate`: a queue whose live workers all drain takes
        // no new start. A workflow id reserved in another namespace is
        // refused for that first.
        let reserved = match &request.workflow_id {
            Some(workflow_id) if !bridge => Self::query("SELECT namespace FROM workflow_instances WHERE id=$1")
                .bind(workflow_id.as_str()).fetch_optional(&mut *tx).await?
                .map(|instance| DB::optional_string(&instance, "namespace")).transpose()?.flatten()
                .is_some_and(|reserved| reserved != self.namespace.as_ref()),
            _ => false,
        };
        if !bridge && !reserved && let Some(block) = Self::routing_block(&mut tx, &self.namespace, &request.task_queue, self.worker_stale_after_seconds).await? {
            let mut response = json!({"workflow_id":request.workflow_id,"command_status":"rejected","command_source":"control_plane",
                "outcome":"rejected_task_queue_draining","reason":"task_queue_draining","rejection_reason":"task_queue_draining",
                "message":format!("Task queue [{}] is draining and cannot accept new workflow starts until an active worker cohort is available.", request.task_queue),
                "workflow_type":request.workflow_type,"task_queue":request.task_queue});
            response.as_object_mut().expect("object").extend(block);
            response.as_object_mut().expect("object").retain(|_, value| !value.is_null());
            return Err(super::RuntimeError::Protocol { status: StatusCode::CONFLICT, response });
        }
        let started = Self::start_in(
            &mut tx,
            &body,
            &self.namespace,
            StartMetadata {
                memo: Some(&memo), search_attributes: search_attributes.as_ref(), instance_id: None, labels: None,
            },
            arguments.as_deref(),
            context.as_ref(),
            self.worker_stale_after_seconds,
        )
        .await?;
        // Only the new run may acquire a caller origin. Store it in the same
        // transaction, outside the command context and all history snapshots.
        if started["outcome"] == "started_new"
            && let Some(parent) = observability_context.as_ref().and_then(super::observability_context::parent)
        {
            Self::query("INSERT INTO dw_run_trace_origins(workflow_run_id,trace_parent) VALUES ($1,$2)")
                .bind(text(&started, "run_id")?).bind(parent).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(started)
    }

    // Schedule admission and its original run/history must share one commit.
    // Existing explicit starts use the same transition and wake after commit.
    pub(super) async fn start_in(
        tx: &mut Transaction<'_, DB>,
        body: &Value,
        namespace: &str,
        metadata: StartMetadata<'_>,
        external_arguments: Option<&str>,
        context: Option<&Value>,
        stale_after: i64,
    ) -> Result<Value> {
        let request = super::start_request::validate(body)?;
        let StartMetadata { memo, search_attributes, instance_id, labels } = metadata;
        // PHP names an instance the request leaves unnamed.
        let workflow_id = request.workflow_id.clone().or_else(|| instance_id.map(str::to_owned)).unwrap_or_else(id);
        let workflow_id = workflow_id.as_str();
        let arguments = match external_arguments {
            Some(arguments) => arguments.to_owned(),
            None => envelope(&body, "input")?,
        };
        if memo.is_none() && body.get("memo").is_some_and(|value| !value.is_null()) {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_memo_updates_unavailable",
            ));
        }
        if let Some(existing) = Self::query("SELECT r.* FROM workflow_instances i JOIN workflow_runs r ON r.id=i.current_run_id WHERE i.id=$1")
            .bind(workflow_id).fetch_optional(&mut **tx).await? {
            if DB::optional_string(&existing,"namespace")?.as_deref() != Some(namespace) {
                return Err(super::RuntimeError::Protocol {status:StatusCode::CONFLICT,
                    response:json!({"workflow_id":workflow_id,"command_status":"rejected","command_source":"control_plane","reason":"workflow_id_reserved_in_namespace",
                        "outcome":"rejected_workflow_id_reserved_in_namespace","rejection_reason":"workflow_id_reserved_in_namespace",
                        "message":format!("Workflow [{workflow_id}] is already reserved in another namespace.")})});
            }
            return Self::start_existing(tx, &existing, &request, workflow_id, namespace, &arguments, context).await;
        }
        Self::seed_run_in(tx, body, &request, workflow_id, namespace, memo, search_attributes, &arguments, context, None, stale_after, None, labels)
            .await
    }

    /// A new run of `request`: its first run on a new instance, or, with
    /// `successor`, a fresh run numbered `successor` on an existing instance
    /// whose current run is closed (signal-with-start's explicit
    /// `closed_run_policy: "start_new_run"`). The closed run keeps its own
    /// status, history, commands and deadlines; only the instance's current
    /// run, run count, start time, execution timeout, memo and business key
    /// move to the new run, as embedded `signalWithStart` moves them.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn seed_run_in(
        tx: &mut Transaction<'_, DB>,
        body: &Value,
        request: &super::start_request::StartRequest,
        workflow_id: &str,
        namespace: &str,
        memo: Option<&super::memos::PreparedMemo>,
        search_attributes: Option<&super::search_attribute_upserts::StartSearchAttributes>,
        arguments: &str,
        context: Option<&Value>,
        proposed_run_id: Option<&str>,
        stale_after: i64,
        successor: Option<i64>,
        labels: Option<&Value>,
    ) -> Result<Value> {
        let workflow_type = request.workflow_type.as_str();
        let queue = request.task_queue.as_str();
        use super::workflow_deadline_limits::{Limits, attach_receipt};
        let requested = Limits { execution: request.execution_timeout, run: request.run_timeout };
        let timeout_cleanup = request.timeout_cleanup;
        // Core normalizes the values while seeding the new run, after the
        // reservation, routing and duplicate checks; its refusals name
        // `workflow_type`, as the controller reports Core's LogicException.
        let prepared_attributes = search_attributes.map(|attributes| attributes.prepare()).transpose()?;
        // server#1473: a namespace maximum sets an omitted timeout and clamps
        // a larger one. The start command and WorkflowStarted record the
        // decision, so a retried start returns it after the settings change.
        let (effective, timeout_receipt) = Self::workflow_deadline_limits(tx, namespace).await?.apply(requested);
        let Limits { execution: execution_timeout, run: run_timeout } = effective;
        super::start_request::validate_timeout_cleanup(timeout_cleanup, execution_timeout, run_timeout)?;
        // Server #1201: the opt-in is admitted only where a worker can
        // deliver the timeout interruption, never as a silent hard timeout.
        if timeout_cleanup.is_some() {
            Self::assert_timeout_cleanup_worker(tx, namespace, queue, stale_after).await?;
        }
        let run_id = proposed_run_id.map(str::to_owned).unwrap_or_else(id);
        let command_id = id();
        let started_at = now();
        // `WorkflowStartVersionPin::resolveForStart`: the run is pinned to its
        // cohort's build, and records the definition that cohort agrees on.
        let workers = Self::start_workers(tx, namespace, queue, stale_after).await?;
        let cohort = match Self::promoted_cohort(tx, namespace, queue).await? {
            Some(cohort) => Some(cohort),
            None => super::start_definition::resolve(&workers, workflow_type),
        };
        let pin = cohort.as_ref().and_then(|cohort| cohort.pin().map(str::to_owned));
        // DefaultWorkflowControlPlane::start: each deadline follows its own
        // timeout, and a run without timeouts has no deadline.
        let execution_deadline = super::start_request::persisted_deadline::<DB>(started_at, execution_timeout, "execution_timeout_seconds")?;
        let run_deadline = super::start_request::persisted_deadline::<DB>(started_at, run_timeout, "run_timeout_seconds")?;
        let authored_memo = body
            .get("memo")
            .filter(|memo| memo.as_object().is_some_and(|entries| !entries.is_empty()))
            .cloned()
            .unwrap_or(Value::Null);
        let run_number = successor.unwrap_or(1);
        if successor.is_none() {
            Self::query("INSERT INTO workflow_instances(id,workflow_type,workflow_class,current_run_id,run_count,execution_timeout_seconds,created_at,updated_at,started_at,namespace,memo,business_key,visibility_labels) VALUES ($1,$2,$3,$4,1,NULLIF($5,0),$6,$7,$8,$9,$10,$11,$12)")
                // Timeouts are at least one second; zero binds "no timeout".
                .bind(workflow_id).bind(workflow_type).bind(workflow_type).bind(&run_id).bind(execution_timeout.unwrap_or(0))
                .bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(namespace)
                .bind(DB::optional_document(&authored_memo)).bind(request.business_key.as_deref())
                .bind(DB::optional_document(labels.unwrap_or(&Value::Null))).execute(&mut **tx).await?;
        } else {
            Self::query("UPDATE workflow_instances SET current_run_id=$1,run_count=$2,execution_timeout_seconds=NULLIF($3,0),updated_at=$4,started_at=$5,memo=$6,business_key=$7 WHERE id=$8")
                .bind(&run_id).bind(run_number).bind(execution_timeout.unwrap_or(0)).bind(DB::bind_time(started_at))
                .bind(DB::bind_time(started_at)).bind(DB::optional_document(&authored_memo)).bind(request.business_key.as_deref())
                .bind(workflow_id).execute(&mut **tx).await?;
        }
        // PHP records the start as the run's first progress.
        Self::query("INSERT INTO workflow_runs(id,workflow_instance_id,workflow_type,workflow_class,run_number,status,payload_codec,arguments,queue,run_timeout_seconds,execution_deadline_at,run_deadline_at,started_at,created_at,updated_at,namespace,last_progress_at,business_key,priority,fairness_key,fairness_weight,compatibility,visibility_labels) VALUES ($1,$2,$3,$4,$5,'pending','avro',$6,$7,NULLIF($8,0),$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21)")
            .bind(&run_id).bind(workflow_id).bind(workflow_type).bind(workflow_type).bind(run_number).bind(arguments)
            .bind(queue).bind(run_timeout.unwrap_or(0)).bind(DB::optional_time(execution_deadline)).bind(DB::optional_time(run_deadline))
            .bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at)).bind(namespace)
            .bind(DB::bind_time(started_at)).bind(request.business_key.as_deref()).bind(request.priority)
            .bind(request.fairness_key.as_deref()).bind(request.fairness_weight).bind(pin.as_deref())
            .bind(DB::optional_document(labels.unwrap_or(&Value::Null))).execute(&mut **tx).await?;
        if let Some(memo) = memo {
            for (key, value) in memo {
                Self::query(DB::MEMO_INITIAL_INSERT)
                    .bind(&run_id)
                    .bind(workflow_id)
                    .bind(key)
                    .bind(DB::document(&value.projection))
                    .bind(DB::bind_time(started_at))
                    .bind(DB::bind_time(started_at))
                    .bind(DB::document(&value.envelope))
                    .execute(&mut **tx)
                    .await?;
            }
        }
        // `seedTypedVisibilityMetadata`: the start's values are the run's
        // first typed rows, at sequence 0.
        if let Some(prepared) = &prepared_attributes {
            Self::write_typed_rows(tx, &run_id, workflow_id, prepared, 0).await?;
        }
        let mut start_context = context.cloned().unwrap_or_default();
        attach_receipt(&mut start_context, timeout_receipt.as_ref());
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,outcome,workflow_type,payload_codec,payload,command_sequence,accepted_at,applied_at,context) VALUES ($1,$2,$3,$4,'start','control_plane','accepted','started_new',$5,'avro',$6,1,$7,$8,$9)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(workflow_type).bind(&arguments).bind(DB::bind_time(started_at)).bind(DB::bind_time(started_at))
            .bind(DB::optional_document(&start_context)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=1 WHERE id=$1")
            .bind(&run_id)
            .execute(&mut **tx)
            .await?;
        let identity = json!({"workflow_instance_id": workflow_id, "workflow_run_id": run_id,
            "workflow_type": workflow_type, "workflow_class": workflow_type, "workflow_command_id": command_id,
            "memo":authored_memo});
        let mut accepted = identity.clone();
        accepted["business_key"] = json!(request.business_key);
        accepted["visibility_labels"] = labels.cloned().unwrap_or(Value::Null);
        // The values as the request named them, nulls included.
        let authored_attributes = search_attributes.map(|attributes| Value::Object(attributes.authored.clone())).unwrap_or(Value::Null);
        accepted["search_attributes"] = authored_attributes.clone();
        accepted["outcome"] = json!("started_new");
        Self::append(
            tx,
            &run_id,
            "StartAccepted",
            accepted,
            None,
            Some(&command_id),
        )
        .await?;
        let mut started = identity;
        started["business_key"] = json!(request.business_key);
        started["execution_timeout_seconds"] = json!(execution_timeout);
        started["run_timeout_seconds"] = json!(run_timeout);
        started["execution_deadline_at"] = json!(execution_deadline);
        started["run_deadline_at"] = json!(run_deadline);
        attach_receipt(&mut started, timeout_receipt.as_ref());
        // The admitted allowance and derived work deadlines, immutable here;
        // native reads them back from this event (#1201).
        if let Some(allowance) = timeout_cleanup {
            started[super::timeout_cleanup::STARTED_KEY] = super::timeout_cleanup::started_payload(allowance, execution_deadline, run_deadline);
        }
        if let Some(fingerprint) = cohort.as_ref().and_then(|cohort| super::start_definition::fingerprint_for(&workers, workflow_type, cohort)) {
            started["workflow_definition_fingerprint"] = json!(fingerprint);
            started["workflow_definition_fingerprint_source"] = json!("worker");
        }
        started["compatibility"] = json!(pin);
        started["search_attributes"] = authored_attributes;
        started["visibility_labels"] = labels.cloned().unwrap_or(Value::Null);
        // PHP filters null fields out of the started payload, then adds the
        // declared contract.
        if let Some(fields) = started.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        // PHP enriches the start with a contract only from its cohort.
        if let Some(cohort) = &cohort {
            Self::attach_workflow_contract(tx, queue, workflow_type, Some(cohort), &mut started).await?;
        }
        Self::append(
            tx,
            &run_id,
            "WorkflowStarted",
            started,
            None,
            Some(&command_id),
        )
        .await?;
        Self::create_initial_workflow_task(tx, &run_id, queue).await?;
        let mut response = json!({"workflow_id": workflow_id, "run_id": run_id, "workflow_type": workflow_type,
            "namespace": namespace, "status": "pending", "business_key": request.business_key, "payload_codec": "avro",
            "outcome": "started_new", "command_status": "accepted", "command_source": "control_plane", "reason": null,
            "rejection_reason": null, "message": null});
        attach_receipt(&mut response, timeout_receipt.as_ref());
        Ok(response)
    }

    /// `WorkflowStartVersionPin::definitionFingerprintForCohort` over the
    /// queue's active registrations: unexpired or never heartbeated, and
    /// not draining or deregistered.
    pub(super) async fn start_workers(
        tx: &mut Transaction<'_, DB>,
        namespace: &str,
        queue: &str,
        stale_after: i64,
    ) -> Result<Vec<super::start_definition::CohortWorker>> {
        let cutoff = now() - chrono::Duration::seconds(stale_after.max(1));
        let rows = Self::query("SELECT namespace,task_queue,build_id,runtime,supported_workflow_types,workflow_definition_fingerprints,last_heartbeat_at FROM workflow_worker_registrations WHERE namespace=$1 AND task_queue=$2 AND (last_heartbeat_at IS NULL OR last_heartbeat_at>=$3) AND (status IS NULL OR status='active')")
            .bind(namespace).bind(queue).bind(DB::bind_time(cutoff)).fetch_all(&mut **tx).await?;
        let mut workers = Vec::with_capacity(rows.len());
        for row in &rows {
            if DB::string(row, "namespace")? != namespace || DB::string(row, "task_queue")? != queue {
                continue;
            }
            workers.push(super::start_definition::CohortWorker {
                build_id: DB::optional_string(row, "build_id")?,
                workflow_types: DB::optional_document_row(row, "supported_workflow_types")?.unwrap_or(Value::Null),
                fingerprints: DB::optional_document_row(row, "workflow_definition_fingerprints")?.unwrap_or(Value::Null),
                heartbeated: DB::optional_instant(row, "last_heartbeat_at")?.is_some(),
                runtime: DB::optional_string(row, "runtime")?,
            });
        }
        Ok(workers)
    }

    /// `DefaultWorkflowControlPlane::start` for an instance that already has
    /// a run: an active run is returned under `use-existing`, otherwise the
    /// start is refused. Either way the command and its history event are
    /// committed on that run; the HTTP layer answers a refusal with 409.
    pub(super) async fn start_existing(
        tx: &mut Transaction<'_, DB>,
        existing: &DB::Row,
        request: &super::start_request::StartRequest,
        workflow_id: &str,
        namespace: &str,
        arguments: &str,
        context: Option<&Value>,
    ) -> Result<Value> {
        let run_id = DB::string(existing, "id")?;
        let status = DB::string(existing, "status")?;
        let returned = request.use_existing && matches!(status.as_str(), "pending" | "running" | "waiting");
        let (command_status, outcome, rejection, event) = if returned {
            ("accepted", "returned_existing_active", None, "StartAccepted")
        } else {
            ("rejected", "rejected_duplicate", Some("instance_already_started"), "StartRejected")
        };
        let command_id = id();
        let at = now();
        let sequence = DB::number(existing, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let workflow_type = DB::string(existing, "workflow_type")?;
        let decided = |when: bool| DB::optional_time(when.then_some(at));
        // A returned run reports the limit decision recorded when it started,
        // not the namespace's current settings (server#1473).
        use super::workflow_deadline_limits::{RECEIPT_FIELD, attach_receipt};
        let timeout_receipt = if returned
            && (DB::optional_instant(existing, "execution_deadline_at")?.is_some()
                || DB::optional_instant(existing, "run_deadline_at")?.is_some())
        {
            Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
                .bind(&run_id).fetch_optional(&mut **tx).await?.as_ref()
                .map(|row| DB::document_row(row, "payload")).transpose()?.and_then(|event| event.get(RECEIPT_FIELD).cloned())
        } else {
            None
        };
        let mut start_context = context.cloned().unwrap_or_default();
        attach_receipt(&mut start_context, timeout_receipt.as_ref());
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,outcome,workflow_type,payload_codec,payload,rejection_reason,command_sequence,accepted_at,applied_at,rejected_at,context) VALUES ($1,$2,$3,$4,'start','control_plane',$5,$6,$7,'avro',$8,$9,$10,$11,$12,$13,$14)")
            .bind(&command_id).bind(workflow_id).bind(&run_id).bind(&run_id).bind(command_status).bind(outcome)
            .bind(&workflow_type).bind(arguments).bind(rejection).bind(sequence)
            .bind(decided(returned)).bind(decided(returned)).bind(decided(!returned))
            .bind(DB::optional_document(&start_context)).execute(&mut **tx).await?;
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(sequence)
            .bind(&run_id)
            .execute(&mut **tx)
            .await?;
        let mut memo = serde_json::Map::new();
        for row in Self::query(DB::MEMO_READ).bind(&run_id).fetch_all(&mut **tx).await? {
            memo.insert(DB::string(&row, "key")?, DB::document_row(&row, "value")?);
        }
        let business_key = DB::optional_string(existing, "business_key")?;
        let payload = json!({"workflow_command_id":command_id,"workflow_instance_id":workflow_id,"workflow_run_id":run_id,
            "workflow_class":DB::string(existing, "workflow_class")?,"workflow_type":workflow_type,"business_key":business_key,
            "visibility_labels":DB::optional_document_row(existing, "visibility_labels")?,
            // An empty PHP array projects as a list.
            "memo":if memo.is_empty() { json!([]) } else { Value::Object(memo) },
            "search_attributes":[],"outcome":outcome,"rejection_reason":rejection});
        Self::append(tx, &run_id, event, payload, None, Some(&command_id)).await?;
        tx.summary_changed(&run_id);
        let mut body = json!({"workflow_id":workflow_id,"run_id":run_id,"workflow_type":workflow_type,"namespace":namespace,
            "status":status,"business_key":business_key,"payload_codec":"avro","outcome":outcome,"command_status":command_status,
            "command_source":"control_plane","reason":rejection,"rejection_reason":rejection,"message":null});
        attach_receipt(&mut body, timeout_receipt.as_ref());
        Ok(body)
    }

    /// A run's decoded memo map as describe and the run list render it.
    pub(super) async fn run_memo(&self, run_id: &str) -> Result<Value> {
        let mut connection = self.pool.acquire().await?;
        self.run_memo_in(&mut connection, run_id).await
    }

    /// `run_memo` on a given connection.
    pub(super) async fn run_memo_in(&self, connection: &mut DB::Connection, run_id: &str) -> Result<Value> {
        let memo_rows = Self::query(DB::MEMO_READ)
            .bind(run_id)
            .fetch_all(&mut *connection)
            .await?;
        let mut stored = Vec::with_capacity(memo_rows.len());
        for memo in memo_rows {
            let portable = if DB::optional_number(&memo, "portable_value_sequence")?
                == Some(DB::number(&memo, "upserted_at_sequence")?)
            {
                DB::optional_document_row(&memo, "portable_value")?
                    .filter(|value| value.is_object() || value.is_array())
            } else {
                None
            };
            stored.push((
                DB::string(&memo, "key")?,
                DB::document_row(&memo, "value")?,
                portable,
            ));
        }
        let memo = super::memos::read_stored(self.memo_codec.clone(), stored).await?;
        // PHP projects an empty memo map as an empty JSON array.
        Ok(if memo.as_object().is_some_and(Map::is_empty) { json!([]) } else { memo })
    }

    #[cfg(test)]
    pub(crate) async fn describe(&self, workflow_id: &str, run_id: Option<&str>) -> Result<Value> {
        self.describe_with(workflow_id, run_id, None).await
    }

    /// The run description; with a worker stale window it also carries the
    /// fields PHP's `formatRun` adds (actions, fleet, wait and updates).
    ///
    /// The whole description reads one bounded read-only snapshot on one
    /// connection (Server #1075), even below session REPEATABLE READ. Errors
    /// and cancellation drop the transaction and return its connection.
    pub(crate) async fn describe_with(&self, workflow_id: &str, run_id: Option<&str>, stale_after: Option<i64>) -> Result<Value> {
        // The wait fields come from the run summary: on this node, wait for
        // a projection still queued (`DW_ASYNC_RUN_SUMMARY`, Server #1683).
        if stale_after.is_some() {
            match run_id {
                Some(run_id) => self.run_summary_settled(run_id).await,
                None => self.run_summaries_settled().await,
            }
        }
        let mut tx = self.begin_repeatable_read().await?;
        let described = self.describe_in(&mut tx, workflow_id, run_id, stale_after).await?;
        tx.commit().await?;
        Ok(described)
    }

    pub(super) async fn describe_in(
        &self, tx: &mut Transaction<'_, DB>, workflow_id: &str, run_id: Option<&str>, stale_after: Option<i64>,
    ) -> Result<Value> {
        let row = Self::query("SELECT r.*,i.execution_timeout_seconds,i.current_run_id,(SELECT parent_workflow_run_id FROM workflow_links l WHERE l.child_workflow_run_id=r.id AND l.link_type='continue_as_new' LIMIT 1) AS continued_from_run_id,(SELECT COUNT(*) FROM workflow_runs counted WHERE counted.workflow_instance_id=i.id) AS run_count FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE i.id=$1 AND r.id=COALESCE($2,i.current_run_id) AND r.namespace=$3")
            .bind(workflow_id).bind(run_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, if run_id.is_some() {"run_not_found"} else {"instance_not_found"}))?;
        #[cfg(test)]
        super::describe_snapshot_tests::after_run_row().await;
        let output = DB::optional_string(&row, "output")?;
        let memo = self.run_memo_in(&mut **tx, &DB::string(&row, "id")?).await?;
        let status = DB::string(&row, "status")?;
        let terminal = matches!(
            status.as_str(),
            "completed" | "failed" | "cancelled" | "terminated"
        );
        // Describe's public journal comes from committed rows, including
        // refused signals which intentionally have no workflow history event.
        // Select metadata only: large customer payloads are never decoded or
        // copied merely to display the command's target and admission result.
        // Only a stored external reference is read, to tell whether its preview
        // is omitted; inline payloads stay unread.
        let command_rows = Self::query(DB::RUN_COMMANDS_SQL)
            .bind(DB::string(&row, "id")?).bind(workflow_id).fetch_all(&mut **tx).await?;
        let mut commands = Vec::with_capacity(command_rows.len());
        let mut reason_codec = None;
        for command in command_rows {
            // `oversizedPayloadPreview` over the stored reference's envelope;
            // an omitted preview also omits the target name, as PHP does.
            let omitted = DB::optional_string(&command, "stored_payload")?
                .as_deref()
                .and_then(super::external_resolution::stored_envelope)
                .is_some_and(|envelope| super::run_describe::oversized(&envelope))
                || DB::optional_string(&command, "php_payload_reference")?
                    .as_deref()
                    .is_some_and(super::external_resolution::oversized_reference);
            let target_name = DB::optional_string(&command, "signal_name")?.filter(|_| !omitted);
            let mut public = json!({"id":DB::string(&command,"id")?,"sequence":DB::optional_number(&command,"command_sequence")?,
                "type":DB::string(&command,"command_type")?,"target_scope":DB::string(&command,"target_scope")?,
                "requested_run_id":DB::optional_string(&command,"requested_workflow_run_id")?,
                "resolved_run_id":DB::optional_string(&command,"resolved_workflow_run_id")?,
                "target_name":target_name,"source":DB::string(&command,"source")?,
                "status":DB::string(&command,"status")?,"outcome":DB::optional_string(&command,"outcome")?,
                "reason":DB::optional_string(&command,"rejection_reason")?,"rejection_reason":DB::optional_string(&command,"rejection_reason")?,
                // `WorkflowCommand::record` keeps the run's class on each command.
                "workflow_type":DB::optional_string(&command,"workflow_type")?,
                "workflow_class":DB::optional_string(&command,"workflow_class")?.or(DB::optional_string(&row,"workflow_class")?),
                "payload_preview_omitted":omitted,
                "accepted_at":DB::optional_instant(&command,"accepted_at")?,"applied_at":DB::optional_instant(&command,"applied_at")?,
                "rejected_at":DB::optional_instant(&command,"rejected_at")?});
            let fields = public.as_object_mut().expect("command object");
            if let Some(context) = DB::optional_document_row(&command, "context")? {
                fields.extend(super::command_context::described(&context));
            }
            // `commandReason()`: a command that was not rejected shows the
            // reason its payload records. Only small inline payloads are read;
            // every writer caps the reason at 1000 characters.
            if let Some(payload) = DB::optional_string(&command, "reason_payload")? {
                let codec = reason_codec.get_or_insert_with(|| crate::codec::ValueCodec::new().ok());
                if let Some(Ok(crate::codec::Value::Map(map))) = codec.as_ref().map(|codec| codec.decode(&payload))
                    && let Some(crate::codec::Value::String(reason)) = map.get("reason")
                    && !reason.is_empty()
                {
                    fields.insert("reason".into(), json!(reason));
                }
            }
            fields.retain(|_, value| !value.is_null());
            commands.push(public);
        }
        let current = DB::optional_string(&row,"current_run_id")?.as_deref() == Some(DB::string(&row,"id")?.as_str());
        // A standalone activity's host run may have no input.
        let input_envelope = DB::optional_string(&row,"arguments")?.map(|arguments| wire(&arguments)).unwrap_or(Value::Null);
        let output_envelope = output.as_deref().map(wire);
        let mut described =
            json!({"workflow_id": workflow_id, "run_id": DB::string(&row,"id")?, "workflow_type": DB::string(&row,"workflow_type")?,
            "namespace": self.namespace.as_ref(), "task_queue": DB::optional_string(&row,"queue")?, "status": status,
            "commands_scope":"selected_run","commands":commands,
            "status_bucket": super::visibility::status_bucket(&status)?,
            "is_current_run": current,
            "run_count": DB::number(&row,"run_count")?,
            "is_terminal": terminal, "closed_reason": DB::optional_string(&row,"closed_reason")?, "run_number": DB::number(&row,"run_number")?,
            "continued_from_run_id": DB::optional_string(&row,"continued_from_run_id")?,
            "payload_codec": "avro", "input": null, "output": null, "memo": memo,
            "input_envelope": input_envelope, "output_envelope": output_envelope,
            // `toJSON()` for start and close; the run description's
            // `toIso8601String()` for deadlines.
            "started_at": super::task_queues::json_time(DB::optional_instant(&row,"started_at")?),
            "closed_at": super::task_queues::json_time(DB::optional_instant(&row,"closed_at")?),
            "execution_timeout_seconds": DB::optional_number(&row,"execution_timeout_seconds")?,
            "run_timeout_seconds": DB::optional_number(&row,"run_timeout_seconds")?,
            "execution_deadline_at": super::run_describe::iso8601(DB::optional_instant(&row,"execution_deadline_at")?),
            "run_deadline_at": super::run_describe::iso8601(DB::optional_instant(&row,"run_deadline_at")?)});
        // Server #1201: only an opted-in run reports its cleanup state.
        if let Some(view) = Self::timeout_cleanup_view(&mut **tx, &row).await? {
            described[super::timeout_cleanup::STARTED_KEY] = view;
        }
        if let Some(stale_after) = stale_after {
            let fields = self
                .describe_fields(tx, &row, current, terminal, &described["input_envelope"], &described["output_envelope"], stale_after)
                .await?;
            described.as_object_mut().expect("description object").extend(fields);
        }
        // `formatRun` for a Waterline v1 projection: no control-plane
        // description, every action off, the stored codec and progress time,
        // and the projection's metadata.
        if DB::optional_string(&row, "import_source")?.as_deref() == Some(super::waterline_import::IMPORT_SOURCE) {
            let metadata = Self::projection_metadata_in(&mut **tx, &DB::string(&row, "id")?, DB::optional_instant(&row, "imported_at")?,
                DB::optional_string(&row, "import_dedupe_key")?).await?;
            let failure = if stale_after.is_some() && described["status"] == "failed" {
                Self::projected_failure_in(&mut **tx, &DB::string(&row, "id")?).await?
            } else {
                Value::Null
            };
            let fields = described.as_object_mut().expect("description object");
            fields.insert("payload_codec".into(), json!(DB::optional_string(&row, "payload_codec")?));
            if stale_after.is_some() {
                fields.insert("definition_routing".into(), Value::Null);
                fields.insert("last_progress_at".into(), super::task_queues::json_time(DB::optional_instant(&row, "last_progress_at")?));
                if let Some(Value::Object(actions)) = fields.get_mut("actions") {
                    actions.values_mut().for_each(|value| *value = json!(false));
                    // A read-only projection cannot be redriven either.
                    if actions.contains_key("redrive_blocked_reason") {
                        actions.insert("redrive_blocked_reason".into(), json!("v1_projection_read_only"));
                    }
                }
                fields.insert("migration_projection".into(), metadata);
                fields.insert("action_blocked_reason".into(), json!("v1_projection_read_only"));
                // `terminalFailurePayload`: a projection keeps no failure
                // snapshots, so a failed one reports its projected activity
                // failures only.
                if !failure.is_null() {
                    fields.insert("error".into(), failure["message"].clone());
                    fields.insert("exception".into(), failure["exception"].clone());
                    fields.insert("failures".into(), json!([]));
                    fields.insert("failure".into(), failure);
                }
            }
        }
        Ok(described)
    }

    pub(crate) async fn history(
        &self,
        workflow_id: &str,
        run_id: &str,
        after_sequence: i64,
        page_size: i64,
        wait_seconds: u64,
    ) -> Result<Value> {
        if wait_seconds > 0 {
            self.wait_for_history(workflow_id, run_id, after_sequence, wait_seconds).await?;
        }
        // Read the scope, page and sequence watermark from the same committed
        // snapshot. A concurrent append must not turn an empty page into
        // a spurious page-budget refusal.
        let (run, events, next) = {
            let mut snapshot = self.begin_repeatable_read().await?;
            let run = Self::query("SELECT compatibility,queue,import_source,imported_at,import_dedupe_key,last_history_sequence,details_pruned_at FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
                .bind(run_id)
                .bind(workflow_id)
                .bind(self.namespace.as_ref())
                .fetch_optional(&mut *snapshot)
                .await?
                .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "run_not_found"))?;
            let last = DB::number(&run, "last_history_sequence")?;
            let (events, next) = Self::history_page_connection_with_total(
                &mut *snapshot, run_id, after_sequence, page_size, Some(last),
            ).await?;
            snapshot.commit().await?;
            (run, events, next)
        };
        let compatibility = self.compatibility_fields(&run).await?;
        let public_events: Vec<Value> = events
            .into_iter()
            .map(|e| {
                let mut event = json!({"sequence": e["sequence"],
                    "event_type": e["event_type"], "timestamp": e["recorded_at"],
                    "principal": super::history_presentation::principal(&e["payload"]), "payload": e["payload"]});
                if let Some(view) = super::failure_describe::activity_failure_view(
                    e["event_type"].as_str().unwrap_or_default(), &e["payload"],
                ) {
                    view.write(&mut event);
                }
                event
            })
            .collect();
        // `HistoryController::show` reports the run's compatibility as
        // describe does.
        let mut body = json!({"workflow_id": workflow_id, "run_id": run_id, "events": public_events, "next_page_token": next});
        body.as_object_mut().expect("history object").extend(compatibility);
        // Server #1365: retention pruned this run's events but kept its
        // history sequence. The page is empty and final, and says why, as the
        // export reports the same run.
        if DB::optional_instant(&run, "details_pruned_at")?.is_some() {
            body["history_complete"] = json!(false);
            body["details_state"] = json!("pruned");
        }
        // `LegacyV1Projection::metadataForRun` on a projected run.
        if DB::optional_string(&run, "import_source")?.as_deref() == Some(super::waterline_import::IMPORT_SOURCE) {
            body["migration_projection"] = self.projection_metadata(run_id, DB::optional_instant(&run, "imported_at")?,
                DB::optional_string(&run, "import_dedupe_key")?).await?;
        }
        Ok(body)
    }

    async fn wait_for_history(
        &self, workflow_id: &str, run_id: &str, after_sequence: i64, wait_seconds: u64,
    ) -> Result<()> {
        use tokio::time::{Instant, sleep_until};
        let deadline = Instant::now() + Duration::from_secs(wait_seconds);
        let wait = self.history_wakes.subscribe(run_id);
        // The first read checks the run's scope. Later ones run only when
        // what this process knows cannot answer (Server #1683).
        let mut checked = Instant::now();
        let mut commits = wait.state().commits;
        if self.history_probe(workflow_id, run_id).await? > after_sequence {
            return Ok(());
        }
        loop {
            // Capture the notification before reading the state to cover a
            // commit that lands between the read and entering the wait.
            let changed = wait.notify.notified();
            let state = wait.state();
            // A sequence a commit allocated, or the shared timed read saw,
            // is committed, so the page read that follows returns it.
            if state.answers(after_sequence) {
                return Ok(());
            }
            // A commit on this node whose sequence is not known here, or a
            // row the shared read did not find, is read directly. That read
            // also refuses a run that is gone.
            if state.commits != commits || state.missing {
                checked = Instant::now();
                commits = state.commits;
                if self.history_probe(workflow_id, run_id).await? > after_sequence {
                    return Ok(());
                }
            }
            // The page read that follows the deadline reads the run anyway.
            if Instant::now() >= deadline {
                return Ok(());
            }
            // Timed reads observe commits made on another node. The read
            // shared by every held poll on this process stands in for this
            // poll's own once it started after this poll's last read.
            tokio::select! {
                _ = changed => {},
                _ = sleep_until((checked + HISTORY_PROBE_INTERVAL).min(deadline)) => {
                    if Instant::now() < deadline {
                        checked = self.shared_history_probe(checked).await?;
                    }
                },
            }
        }
    }

    /// The run's committed history sequence, read on its own. The indexed
    /// read releases its connection before the poll sleeps.
    async fn history_probe(&self, workflow_id: &str, run_id: &str) -> Result<i64> {
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
            .bind(run_id)
            .bind(workflow_id)
            .bind(self.namespace.as_ref())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "run_not_found"))?;
        DB::number(&row, "last_history_sequence")
    }

    /// Server #1683: one timed read of every run a held history poll waits
    /// on in this process. It returns when the read that answers for the
    /// caller started: one that started after `since`, or a new one.
    /// Each run's readers are woken if its sequence rose or its row is gone.
    async fn shared_history_probe(&self, since: tokio::time::Instant) -> Result<tokio::time::Instant> {
        let mut last = self.history_wakes.timed().await;
        // Strictly after: a read that started with the caller's own last one
        // is the read the caller already has.
        if let Some(started) = *last
            && started > since
        {
            return Ok(started);
        }
        let started = tokio::time::Instant::now();
        let runs = self.history_wakes.waited_runs();
        let mut found = std::collections::HashMap::with_capacity(runs.len());
        if !runs.is_empty() {
            let mut connection = self.pool.acquire().await?;
            for chunk in runs.chunks(HISTORY_PROBE_BATCH) {
                // Unused places repeat the chunk's first run.
                let mut query = Self::query(HISTORY_PROBE_BATCH_SQL);
                for index in 0..HISTORY_PROBE_BATCH {
                    query = query.bind(chunk.get(index).unwrap_or(&chunk[0]).as_str());
                }
                for row in query.fetch_all(&mut *connection).await? {
                    found.insert(DB::string(&row, "id")?, DB::number(&row, "last_history_sequence")?);
                }
            }
        }
        self.history_wakes.observed(&runs, &found);
        *last = Some(started);
        Ok(started)
    }

    pub(crate) async fn signal(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        prepared: PreparedSignal,
        transition_codec: Arc<Semaphore>,
        context: Option<Value>,
        limits: super::memo_limits::StructuralLimits,
        external: Option<&super::external_resolution::PreparedExternal>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        trace_parent: Option<&str>,
    ) -> Result<Value> {
        // The authenticated request's context; a direct call records only
        // the request id and signal name.
        let context = context.unwrap_or_else(|| json!({"request":{"request_id":body["request_id"]},"signal_name":name}));
        // PHP's signal_name column holds 255 bytes, one fewer than its
        // validation allows; native refuses what it cannot store.
        if name.trim().is_empty() || name.len() > 255 {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_signal_name",
            ));
        }
        if body.get("request_id").is_some_and(|value| {
            !value.is_null() && value.as_str().is_none_or(|text| text.chars().count() > 255)
        }) {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request_id",
            ));
        }
        let attempt = self.signal_attempt(workflow_id, run_id, name, &body, &prepared, transition_codec.clone(),
            &context, limits, external, bridge, None, trace_parent).await;
        let Err(super::RuntimeError::ProtectedSignalValidation(target)) = attempt else {
            return attempt;
        };
        self.validate_protected_signal(workflow_id, name, prepared.arguments(), &target).await?;
        self.signal_attempt(workflow_id, run_id, name, &body, &prepared, transition_codec,
            &context, limits, external, bridge, Some(&target), trace_parent).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn signal_attempt(
        &self, workflow_id: &str, run_id: Option<&str>, name: &str, body: &Value, prepared: &PreparedSignal,
        transition_codec: Arc<Semaphore>, context: &Value, limits: super::memo_limits::StructuralLimits,
        external: Option<&super::external_resolution::PreparedExternal>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        verified: Option<&super::signal_payloads::ProtectedSignalValidation>,
        trace_parent: Option<&str>,
    ) -> Result<Value> {
        let mut tx = self.begin().await?;
        // The referenced object now belongs to the signal; a refusal rolls
        // the claim back with everything else.
        if let Some(prepared) = external {
            self.claim_external_in(&mut tx, &prepared.reference, &prepared.uri).await?;
        }
        let instance = Self::query("SELECT current_run_id,last_message_sequence FROM workflow_instances WHERE id=$1 AND namespace=$2")
            .bind(workflow_id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "instance_not_found"))?;
        let current_run = DB::string(&instance, "current_run_id")?;
        // A bridge signal already accepted is answered, under the transition
        // lock, before anything else is admitted.
        if let Some(key) = bridge
            && let Some(run) = Self::bridge_receipt(&mut tx, workflow_id, "signal", key).await?
        {
            return Ok(json!({"workflow_id":workflow_id,"run_id":run,"outcome":"deduped_existing_command"}));
        }
        // Server #934: an accepted signal reserves its caller key on this
        // instance. A retry, before or after the run closes or continues as
        // new, is answered from that receipt before any run gate.
        let key = if bridge.is_none() { super::command_intent::caller_key(body) } else { None };
        let digest = key.map(|_| prepared.digest("signal", name, run_id));
        if let (Some(key), Some(digest)) = (key, digest.as_deref())
            && let Some((command, retained)) = Self::retained_command(&mut tx, workflow_id, "signal", key).await?
        {
            let mut response = Self::retained_signal(&mut tx, workflow_id, name, run_id, digest, &command, retained.as_deref()).await?;
            response["request_id"] = json!(key);
            return Ok(response);
        }
        if run_id.is_some_and(|selected| selected != current_run) {
            return Err(refuse(
                StatusCode::CONFLICT,
                "historical_run_command_rejected",
            ));
        }
        // PHP's control plane refuses the runtime's own message-stream signal
        // before admission, whatever the run's state, and records nothing.
        if name == MESSAGE_STREAM_SIGNAL {
            let message = "This signal name is reserved for the durable runtime transport.";
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                response: json!({"workflow_id":workflow_id,"signal_name":name,"outcome":"rejected",
                    "reason":"runtime_reserved_signal","message":message,"accepted":false}),
            });
        }
        let last_message_sequence = DB::number(&instance, "last_message_sequence")?;
        let token = key.map(|key| super::command_intent::key_token("signal", key));
        let request_id = bridge.map(|key| key.identity.as_str()).or(token.as_deref());
        let admitted = self
            .admit_signal_in(&mut tx, workflow_id, &current_run, last_message_sequence, name, prepared,
                transition_codec, context, limits, request_id, digest.as_deref(), true, verified).await;
        if let Err(error @ super::RuntimeError::ProtectedSignalValidation(_)) = admitted {
            tx.rollback().await?;
            return Err(error);
        }
        let admitted = admitted?;
        if let (Ok(receipt), Some(parent)) = (&admitted, trace_parent)
            && let Some(command) = receipt["command_id"].as_str()
        {
            Self::retain_command_trace(&mut tx, command, parent).await?;
        }
        // A refusal commits its durable rejection record.
        tx.commit().await?;
        let mut response = admitted?;
        self.wake.notify_waiters();
        if let Some(key) = key {
            response["request_id"] = json!(key);
            response["retained"] = json!(false);
            response["intent_verified"] = json!(true);
        }
        Ok(response)
    }

    /// One signal's admission on the instance's current run, inside the
    /// caller's transaction: the run's contract, argument and structural
    /// gates, then the accepted command, signal record and history. A refusal
    /// is returned as `Ok(Err(..))`; it records PHP's durable rejection only
    /// when `record_rejection` is set, and otherwise writes nothing, so a
    /// signal-with-start can roll its whole intake back. The caller commits.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn admit_signal_in(
        &self,
        tx: &mut Transaction<'static, DB>,
        workflow_id: &str,
        current_run: &str,
        last_message_sequence: i64,
        name: &str,
        prepared: &PreparedSignal,
        transition_codec: Arc<Semaphore>,
        context: &Value,
        limits: super::memo_limits::StructuralLimits,
        request_id: Option<&str>,
        digest: Option<&str>,
        record_rejection: bool,
        verified: Option<&super::signal_payloads::ProtectedSignalValidation>,
    ) -> Result<std::result::Result<Value, super::RuntimeError>> {
        self.admit_signal_from(tx, workflow_id, current_run, last_message_sequence, name, prepared, transition_codec,
            context, "control_plane", limits, request_id, digest, record_rejection, verified).await
    }

    /// `admit_signal_in` under a stated command source: `control_plane` for
    /// HTTP signals, `workflow` for a workflow's `signal_external_workflow`
    /// command (Server #1134).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn admit_signal_from(
        &self,
        tx: &mut Transaction<'_, DB>,
        workflow_id: &str,
        current_run: &str,
        last_message_sequence: i64,
        name: &str,
        prepared: &PreparedSignal,
        transition_codec: Arc<Semaphore>,
        context: &Value,
        source: &str,
        limits: super::memo_limits::StructuralLimits,
        request_id: Option<&str>,
        digest: Option<&str>,
        record_rejection: bool,
        verified: Option<&super::signal_payloads::ProtectedSignalValidation>,
    ) -> Result<std::result::Result<Value, super::RuntimeError>> {
        let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1")
            .bind(current_run)
            .fetch_one(&mut **tx)
            .await?;
        let active = matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        );
        // Retain the existing deadline fences for live runs. Terminal signals
        // instead commit PHP's durable rejection without reopening execution.
        if active {
            Self::active_run(tx, current_run).await?;
        }
        let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
            .bind(current_run).fetch_one(&mut **tx).await?;
        let contract = DB::document_row(&started, "payload")?;
        let declared = contract["declared_signals"]
            .as_array()
            .is_some_and(|names| names.iter().any(|value| value == name));
        // PHP's signalAdmissionForRun: only a complete durable contract can
        // make a signal unknown. A run started before any worker declared its
        // contract admits every signal (external_contract_unavailable), and a
        // declared signal without a parameter contract takes its arguments
        // as given.
        let durable = super::run_observation::command_contract(Some(&contract))["source"] == "durable_history";
        let parameters = contract["declared_signal_contracts"]
            .as_array()
            .and_then(|contracts| contracts.iter().find(|contract| contract["name"] == name));
        if verified.is_some_and(|target| target.run_id != current_run || parameters != Some(&target.contract)) {
            return Err(super::signal_payloads::stale_validation());
        }
        let mut validation_errors = json!([]);
        let mut rejection = if !active {
            Some((
                StatusCode::CONFLICT,
                "run_not_active",
                Some("rejected_not_active"),
            ))
        } else if !declared && durable {
            Some((
                StatusCode::NOT_FOUND,
                "unknown_signal",
                Some("rejected_unknown_signal"),
            ))
        } else if parameters.is_none() {
            None
        } else if let PreparedSignal::Plain(prepared) = prepared {
            match validate_signal_arguments(&contract, name, &prepared.values) {
                Ok(()) => None,
                Err(super::RuntimeError::Refused {
                    reason: "invalid_signal_arguments",
                    ..
                }) => {
                    validation_errors = signal_argument_errors(&contract, name, &prepared.values);
                    Some((
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_signal_arguments",
                        Some("rejected_invalid_arguments"),
                    ))
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // `guardPendingSignals`, then `rejectOversizedSignal`: an admissible
        // signal over a structural ceiling is refused durably, without an
        // outcome or history.
        let mut exceeded = None;
        if rejection.is_none() {
            if limits.pending_signals.is_some() {
                let pending = Self::scalar("SELECT COUNT(*) FROM workflow_signal_records WHERE workflow_run_id=$1 AND status='received'")
                    .bind(current_run).fetch_one(&mut **tx).await?;
                exceeded = super::memo_limits::Exceeded::pending_signals(limits.pending_signals, pending);
            }
            if exceeded.is_none() {
                exceeded = super::memo_limits::Exceeded::payload(limits.payload_bytes, prepared.arguments());
            }
            if exceeded.is_some() {
                rejection = Some((StatusCode::CONFLICT, "structural_limit_exceeded", None));
            }
        }
        if rejection.is_none() && matches!(prepared, PreparedSignal::Protected { .. })
            && let Some(parameters) = parameters
        {
            if source != "control_plane" {
                return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "protected_signal_contract_validation_unavailable"));
            }
            let target = super::signal_payloads::ProtectedSignalValidation {
                run_id: current_run.to_owned(),
                workflow_type: DB::string(&run, "workflow_type")?,
                task_queue: DB::string(&run, "queue")?,
                compatibility: DB::optional_string(&run, "compatibility")?.filter(|id| !id.is_empty()),
                fingerprint: super::definition_routing::worker_fingerprint(&contract).map(str::to_owned),
                contract: parameters.clone(),
            };
            match verified {
                Some(approved) if approved == &target => {},
                Some(_) => return Err(super::signal_payloads::stale_validation()),
                None => return Err(super::RuntimeError::ProtectedSignalValidation(Box::new(target))),
            }
        }
        let command_id = id();
        let signal_id = id();
        let command_sequence = DB::number(&run, "last_command_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "command_sequence_exhausted"))?;
        let message_sequence = last_message_sequence
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "message_sequence_exhausted"))?;
        if let Some((status, reason, outcome)) = rejection {
            let workflow_type = DB::string(&run, "workflow_type")?;
            let mut diagnostics = json!({});
            if reason == "unknown_signal" {
                let names = contract["declared_signals"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                let labels = names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                diagnostics = json!({"command_contract_source":"durable_history",
                    "command_contract_backfill_needed":false,"command_contract_backfill_available":false,
                    "declared_signals":names,"signal_admission":"handler_not_declared","reason":reason,
                    "message":format!("Workflow signal [{name}] is unknown for workflow type [{workflow_type}]: the durable command contract does not declare that handler. Command contract source [durable_history], declared signals [{labels}].")});
            }
            if record_rejection {
                // An oversized signal keeps no arguments: its command carries the
                // limit instead, and its signal row the limit's message.
                let (command, row_arguments, row_errors) =
                    if let Some(exceeded) = exceeded.as_ref().filter(|exceeded| exceeded.kind == "payload_size") {
                        let errors = json!({"arguments":[exceeded.message]});
                        let arguments = super::queries::empty_arguments(transition_codec.clone()).await?;
                        let command = prepare_rejected_command(
                            transition_codec, name.to_owned(), vec![], errors.clone(), exceeded.fields(),
                            "signal_codec_unavailable",
                        ).await?;
                        (command, arguments, errors)
                    } else if let PreparedSignal::Plain(plain) = prepared {
                        let command = prepare_rejected_command(
                            transition_codec, name.to_owned(), plain.values.clone(), validation_errors.clone(),
                            diagnostics.clone(), "signal_codec_unavailable",
                        ).await?;
                        (command, plain.arguments.clone(), validation_errors.clone())
                    } else {
                        (prepared.command().to_owned(), prepared.arguments().to_owned(), validation_errors.clone())
                    };
                let write = SignalWrite { workflow_id, run_id: current_run, workflow_type: &workflow_type, name,
                    command_id: &command_id, signal_id: &signal_id, command_sequence, message_sequence, context,
                    request_id: None };
                Self::record_rejected_signal(tx, &write, source, outcome, reason, &command, &row_arguments, &row_errors).await?;
            }
            let mut response = json!({"workflow_id":workflow_id,"run_id":current_run,"resolved_run_id":current_run,
                "requested_run_id":null,"signal_name":name,"command_id":command_id,"command_sequence":command_sequence,
                "workflow_type":workflow_type,"command_status":"rejected","command_source":source,
                "target_scope":"instance","outcome":outcome,"reason":reason,"rejection_reason":reason,
                "validation_errors":validation_errors,"accepted":false});
            response
                .as_object_mut()
                .expect("response object")
                .extend(diagnostics.as_object().expect("diagnostics object").clone());
            // A refusal records admission, not execution: no history, task,
            // signal wait reservation or notification is added here.
            return Ok(Err(super::RuntimeError::Protocol { status, response }));
        }
        let workflow_type = DB::string(&run, "workflow_type")?;
        let write = SignalWrite { workflow_id, run_id: current_run, workflow_type: &workflow_type, name,
            command_id: &command_id, signal_id: &signal_id, command_sequence, message_sequence, context,
            request_id };
        Self::record_accepted_signal(tx, &write, source, prepared.command(), prepared.arguments(), &DB::string(&run, "queue")?).await?;
        if let Some(digest) = digest {
            Self::record_command_intent(tx, &command_id, self.namespace.as_ref(), digest).await?;
        }
        Ok(Ok(json!({"workflow_id":workflow_id,"run_id":current_run,"resolved_run_id":current_run,"requested_run_id":null,"signal_name":name,"command_id":command_id,"command_sequence":command_sequence,"workflow_type":workflow_type,"command_status":"accepted","command_source":source,"target_scope":"instance","outcome":"signal_received","reason":null,"rejection_reason":null,"validation_errors":[]})))
    }

    /// A refused signal's durable admission record: its rejected command,
    /// its rejected signal row and the advanced sequences. No history, task
    /// or wait reservation is added.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_rejected_signal(
        tx: &mut Transaction<'_, DB>,
        write: &SignalWrite<'_>,
        source: &str,
        outcome: Option<&str>,
        reason: &str,
        command: &str,
        arguments: &str,
        errors: &Value,
    ) -> Result<()> {
        let rejected_at = now();
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,outcome,workflow_type,payload_codec,payload,rejection_reason,command_sequence,message_sequence,rejected_at,context) VALUES ($1,$2,$3,$4,'signal',$5,'rejected',$6,$7,'avro',$8,$9,$10,$11,$12,$13)")
            .bind(write.command_id).bind(write.workflow_id).bind(write.run_id).bind(write.run_id).bind(source).bind(outcome).bind(write.workflow_type)
            .bind(command).bind(reason).bind(write.command_sequence).bind(write.message_sequence).bind(DB::bind_time(rejected_at))
            .bind(DB::document(write.context)).execute(&mut **tx).await?;
        Self::query("INSERT INTO workflow_signal_records(id,workflow_command_id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,signal_name,status,outcome,command_sequence,payload_codec,arguments,validation_errors,rejection_reason,rejected_at,closed_at) VALUES ($1,$2,$3,$4,$5,$6,'rejected',$7,$8,'avro',$9,$10,$11,$12,$13)")
            .bind(write.signal_id).bind(write.command_id).bind(write.workflow_id).bind(write.run_id).bind(write.run_id).bind(write.name)
            .bind(outcome).bind(write.command_sequence).bind(arguments).bind(DB::document(errors)).bind(reason)
            .bind(DB::bind_time(rejected_at)).bind(DB::bind_time(rejected_at)).execute(&mut **tx).await?;
        Self::advance_signal_sequences(tx, write).await
    }

    /// `recordAcceptedSignalCommand`, `recordAcceptedSignal` and
    /// `recordSignalReceivedHistory`: the accepted command, the received
    /// signal reserving an open wait for its name, the advanced sequences,
    /// `SignalReceived`, then the run's next message task if none is open.
    pub(super) async fn record_accepted_signal(
        tx: &mut Transaction<'_, DB>,
        write: &SignalWrite<'_>,
        source: &str,
        command: &str,
        arguments: &str,
        queue: &str,
    ) -> Result<()> {
        let accepted_at = now();
        // Rarely used and large: not a part of the caller's stack frame.
        Box::pin(Self::settle_timers_before(tx, write.run_id, accepted_at)).await?;
        // `signalWaitIdForAcceptedCommand`: behind an earlier pending signal
        // of the same name the signal is buffered; otherwise it reserves the
        // latest wait of its name still open, one no received signal holds
        // (`openWaitIdForName`). Pending is the same predicate the delivery
        // and wait-opening reads use.
        let mut wait_id = format!("signal-command:{}", write.command_id);
        let pending = Self::scalar("SELECT COUNT(*) FROM workflow_signal_records WHERE workflow_run_id=$1 AND signal_name=$2 AND status='received' AND closed_at IS NULL")
            .bind(write.run_id).bind(write.name).fetch_one(&mut **tx).await?;
        if pending == 0
            && let Some(wait) = Self::waits(tx, write.run_id).await?.latest_open_signal(write.name)
        {
            wait_id = wait.id.clone();
        }
        Self::query("INSERT INTO workflow_commands(id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,command_type,source,status,outcome,workflow_type,payload_codec,payload,command_sequence,message_sequence,accepted_at,context,request_id) VALUES ($1,$2,$3,$4,'signal',$5,'accepted','signal_received',$6,'avro',$7,$8,$9,$10,$11,$12)")
            .bind(write.command_id).bind(write.workflow_id).bind(write.run_id).bind(write.run_id).bind(source).bind(write.workflow_type)
            .bind(command).bind(write.command_sequence).bind(write.message_sequence).bind(DB::bind_time(accepted_at))
            .bind(DB::document(write.context)).bind(write.request_id).execute(&mut **tx).await?;
        Self::query("INSERT INTO workflow_signal_records(id,workflow_command_id,workflow_instance_id,workflow_run_id,resolved_workflow_run_id,signal_name,signal_wait_id,status,outcome,command_sequence,payload_codec,arguments,received_at) VALUES ($1,$2,$3,$4,$5,$6,$7,'received','signal_received',$8,'avro',$9,$10)")
            .bind(write.signal_id).bind(write.command_id).bind(write.workflow_id).bind(write.run_id).bind(write.run_id).bind(write.name).bind(&wait_id)
            .bind(write.command_sequence).bind(arguments).bind(DB::bind_time(accepted_at)).execute(&mut **tx).await?;
        Self::advance_signal_sequences(tx, write).await?;
        Self::append(tx, write.run_id, "SignalReceived", json!({"workflow_command_id":write.command_id,"signal_id":write.signal_id,
            "workflow_instance_id":write.workflow_id,"workflow_run_id":write.run_id,"signal_name":write.name,"signal_wait_id":wait_id,
            "arguments":wire(arguments),"payload_codec":"avro"}), None, Some(write.command_id)).await?;
        Self::enqueue_next_message(tx, write.run_id, queue, HeldWaits::Included).await
    }

    /// The command a caller key already admitted on this instance (Server
    /// #934), under the transition lock: the hashed key token, or the raw key
    /// an update stored before tokens. Its recorded intent digest, if any.
    pub(super) async fn retained_command(
        tx: &mut Transaction<'_, DB>,
        workflow_id: &str,
        command_type: &str,
        key: &str,
    ) -> Result<Option<(DB::Row, Option<String>)>> {
        let token = super::command_intent::key_token(command_type, key);
        // The unique request lookup index bounds this to at most two rows.
        // A raw legacy key can itself look like another key's token. Never
        // choose one representation, or another key under a DB collation.
        let mut rows = Self::query("SELECT * FROM workflow_commands WHERE workflow_instance_id=$1 AND command_type=$2 AND (request_id=$3 OR request_id=$4)")
            .bind(workflow_id).bind(command_type).bind(&token).bind(key)
            .fetch_all(&mut **tx).await?;
        if rows.len() > 1 {
            return Err(super::command_intent::ambiguous_key(workflow_id));
        }
        let Some(row) = rows.pop() else { return Ok(None) };
        let stored = DB::optional_string(&row, "request_id")?;
        let digest = Self::query("SELECT intent_digest FROM dw_command_intents WHERE command_id=$1")
            .bind(DB::string(&row, "id")?).fetch_optional(&mut **tx).await?
            .map(|intent| DB::string(&intent, "intent_digest")).transpose()?;
        // A digest identifies a token-era row. Without one only the exact
        // raw key can identify a legacy receipt; a token-shaped raw key is
        // otherwise indistinguishable from an incomplete modern receipt.
        let expected = if digest.is_some() { token.as_str() } else { key };
        if stored.as_deref() != Some(expected) {
            return Err(super::command_intent::ambiguous_key(workflow_id));
        }
        Ok(Some((row, digest)))
    }

    /// Records the intent digest of a command admitted under a caller key.
    pub(super) async fn record_command_intent(
        tx: &mut Transaction<'_, DB>,
        command_id: &str,
        namespace: &str,
        digest: &str,
    ) -> Result<()> {
        Self::query("INSERT INTO dw_command_intents(command_id,namespace,intent_digest) VALUES ($1,$2,$3)")
            .bind(command_id).bind(namespace).bind(digest).execute(&mut **tx).await?;
        Ok(())
    }

    /// A signal retried under its key: the original receipt when the intent
    /// matches, a conflict when it does not. Nothing is written either way.
    pub(super) async fn retained_signal(
        tx: &mut Transaction<'_, DB>,
        workflow_id: &str,
        name: &str,
        run_id: Option<&str>,
        digest: &str,
        command: &DB::Row,
        retained: Option<&str>,
    ) -> Result<Value> {
        let command_id = DB::string(command, "id")?;
        let signal = Self::query("SELECT signal_name FROM workflow_signal_records WHERE workflow_command_id=$1")
            .bind(&command_id).fetch_optional(&mut **tx).await?;
        let retained_name = signal.as_ref().map(|row| DB::string(row, "signal_name")).transpose()?;
        let run = DB::string(command, "workflow_run_id")?;
        let intent = super::command_intent::compare(retained, digest);
        if intent == super::command_intent::Intent::Unverified
            && run_id.is_some_and(|requested| requested != run)
        {
            return Err(super::command_intent::conflict(workflow_id, "signal", &command_id,
                DB::optional_string(command, "outcome")?.as_deref(), vec!["target"]));
        }
        if intent == super::command_intent::Intent::Different
            || intent == super::command_intent::Intent::Unverified && retained_name.as_deref() != Some(name)
        {
            let mut parts = Vec::new();
            if retained_name.as_deref() != Some(name) {
                parts.push("name");
            }
            if parts.is_empty() {
                parts.push(if run_id.is_some() { "target_or_arguments" } else { "arguments" });
            }
            return Err(super::command_intent::conflict(workflow_id, "signal", &command_id,
                DB::optional_string(command, "outcome")?.as_deref(), parts));
        }
        Ok(json!({"workflow_id":workflow_id,"run_id":run,"resolved_run_id":run,"requested_run_id":null,"signal_name":retained_name.unwrap_or_else(|| name.to_owned()),
            "command_id":command_id,"command_sequence":DB::optional_number(command, "command_sequence")?,"workflow_type":DB::optional_string(command, "workflow_type")?,
            "command_status":DB::string(command, "status")?,"command_source":"control_plane","target_scope":"instance",
            "outcome":DB::optional_string(command, "outcome")?,"reason":null,"rejection_reason":null,"validation_errors":[],
            "retained":true,"intent_verified":intent == super::command_intent::Intent::Same}))
    }

    /// `StructuralLimits::guardPendingActivities`, `guardPendingChildren` and
    /// `guardPendingTimers` before the bridge writes one more (Workflow #933):
    /// a run already holding the limit refuses the whole completion.
    pub(super) async fn guard_pending(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        kind: super::memo_limits::Pending,
        limits: &super::memo_limits::StructuralLimits,
        task_id: &str,
        attempt: &Value,
    ) -> Result<()> {
        use super::memo_limits::Pending;
        let (limit, sql) = match kind {
            Pending::Activities => (limits.pending_activities,
                "SELECT COUNT(*) FROM activity_executions WHERE workflow_run_id=$1 AND status IN ('pending','running')"),
            Pending::Timers => (limits.pending_timers,
                "SELECT COUNT(*) FROM workflow_run_timers WHERE workflow_run_id=$1 AND status='pending'"),
            Pending::Children => (limits.pending_children,
                "SELECT COUNT(*) FROM workflow_links l JOIN workflow_runs r ON r.id=l.child_workflow_run_id WHERE l.parent_workflow_run_id=$1 AND l.link_type='child_workflow' AND r.status NOT IN ('completed','failed','cancelled','terminated')"),
        };
        if limit.is_none() {
            return Ok(());
        }
        let count = Self::scalar(sql).bind(run_id).fetch_one(&mut **tx).await?;
        match super::memo_limits::Exceeded::pending(kind, limit, count) {
            Some(exceeded) => Err(exceeded.worker_refusal(task_id, attempt)),
            None => Ok(()),
        }
    }

    async fn advance_signal_sequences(tx: &mut Transaction<'_, DB>, write: &SignalWrite<'_>) -> Result<()> {
        Self::query("UPDATE workflow_runs SET last_command_sequence=$1 WHERE id=$2")
            .bind(write.command_sequence)
            .bind(write.run_id)
            .execute(&mut **tx)
            .await?;
        Self::query("UPDATE workflow_instances SET last_message_sequence=$1 WHERE id=$2")
            .bind(write.message_sequence)
            .bind(write.workflow_id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub(super) async fn authored_sequence(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<i64> {
        // Public control command order and deterministic authored call order
        // are different counters in PHP. Signals must never shift a replayed
        // activity/timer/wait's authored position.
        let run = Self::query(AUTHORED_RUN_SQL)
            .bind(run_id).bind(run_id).bind(run_id).bind(run_id).bind(run_id).bind(run_id)
            .fetch_one(&mut **tx).await?;
        // Each counter is its column's own nullable integer, not a COALESCE
        // that MariaDB would type as DECIMAL; no row counts as zero.
        let activities = DB::optional_number(&run, "authored_activity_sequence")?.unwrap_or(0);
        let timers = DB::optional_number(&run, "authored_timer_sequence")?.unwrap_or(0);
        let children = DB::optional_number(&run, "authored_child_sequence")?.unwrap_or(0);
        let wait = if DB::number(&run, "authored_waits")? != 0 {
            Self::query(AUTHORED_WAIT_SQL).bind(run_id).fetch_optional(&mut **tx).await?
        } else {
            None
        };
        let wait_sequence = wait
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()?
            .and_then(|value| value["sequence"].as_i64())
            .unwrap_or(0);
        // `nextDurableCommandSequence`: a scope opening consumes its sequence,
        // and a delivered scope boundary its whole span, as a delivered run
        // request does.
        let mut scoped = 0;
        // A service call's events name its authored sequence (Server #1746).
        let scopes = if DB::number(&run, "authored_scopes")? != 0 {
            Self::query(AUTHORED_SCOPES_SQL).bind(run_id).fetch_all(&mut **tx).await?
        } else {
            Vec::new()
        };
        for row in scopes {
            let payload = DB::document_row(&row, "payload")?;
            if let Some(sequence) = payload["sequence"].as_i64() {
                let span = payload["sequence_span"].as_i64().filter(|span| *span > 1 && DB::string(&row, "event_type").is_ok_and(|kind| kind == "CancellationScopeDelivered"));
                scoped = scoped.max(span.and_then(|span| sequence.checked_add(span - 1)).unwrap_or(sequence));
            }
        }
        // A redriven run replays the activities before its resume step from
        // reused completions, which have no execution rows.
        let mut reused = 0;
        if DB::number(&run, "run_number")? > 1 {
            let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
                .bind(run_id).fetch_optional(&mut **tx).await?;
            if let Some(started) = started {
                let payload = DB::document_row(&started, "payload")?;
                if payload["recovery_kind"] == "redrive" {
                    reused = payload["resume_step_sequence"].as_i64().unwrap_or(1) - 1;
                }
            }
        }
        let recorded = activities
            .max(timers)
            .max(wait_sequence)
            .max(children)
            .max(scoped)
            .max(reused);
        let Some(delivered) = DB::optional_number(&run, "cancellation_delivery_sequence")? else {
            return Ok(recorded);
        };
        Ok(after_delivery(recorded, delivered, DB::optional_document_row(&run, "cancellation_delivery")?.as_ref(),
            DB::optional_string(&run, "cancellation_runtime")?.as_deref()))
    }

    #[cfg(test)]
    pub(super) async fn authored_sequence_reference(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<i64> {
        // Public control command order and deterministic authored call order
        // are different counters in PHP. Signals must never shift a replayed
        // activity/timer/wait's authored position.
        let activities = Self::query(
            "SELECT sequence FROM activity_executions WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1",
        )
        .bind(run_id)
        .fetch_optional(&mut **tx)
        .await?
        .map(|row| DB::number(&row, "sequence"))
        .transpose()?
        .unwrap_or(0);
        let timers = Self::query(
            "SELECT sequence FROM workflow_run_timers WHERE workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1",
        )
        .bind(run_id)
        .fetch_optional(&mut **tx)
        .await?
        .map(|row| DB::number(&row, "sequence"))
        .transpose()?
        .unwrap_or(0);
        let wait = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('SignalWaitOpened','ConditionWaitOpened','VersionMarkerRecorded','MemoUpserted','SideEffectRecorded','SearchAttributesUpserted','ExternalSignalRequested','ScopeCancellationRequested') ORDER BY sequence DESC LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?;
        let wait_sequence = wait
            .map(|row| DB::document_row(&row, "payload"))
            .transpose()?
            .and_then(|value| value["sequence"].as_i64())
            .unwrap_or(0);
        let children = Self::query("SELECT sequence FROM workflow_child_calls WHERE parent_workflow_run_id=$1 ORDER BY sequence DESC LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?.map(|row| DB::number(&row,"sequence")).transpose()?.unwrap_or(0);
        // `nextDurableCommandSequence`: a scope opening consumes its sequence,
        // and a delivered scope boundary its whole span, as a delivered run
        // request does.
        let mut scoped = 0;
        // A service call's events name its authored sequence (Server #1746).
        for row in Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CancellationScopeOpened','CancellationScopeDelivered','ServiceOperationScheduled','ServiceCallStarted','ServiceCallCompleted','ServiceCallFailed','ServiceCallCancelled')")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let payload = DB::document_row(&row, "payload")?;
            if let Some(sequence) = payload["sequence"].as_i64() {
                let span = payload["sequence_span"].as_i64().filter(|span| *span > 1 && DB::string(&row, "event_type").is_ok_and(|kind| kind == "CancellationScopeDelivered"));
                scoped = scoped.max(span.and_then(|span| sequence.checked_add(span - 1)).unwrap_or(sequence));
            }
        }
        let run =
            Self::query("SELECT cancellation_delivery_sequence,run_number FROM workflow_runs WHERE id=$1")
                .bind(run_id)
                .fetch_one(&mut **tx)
                .await?;
        // A redriven run replays the activities before its resume step from
        // reused completions, which have no execution rows.
        let mut reused = 0;
        if DB::number(&run, "run_number")? > 1 {
            let started = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
                .bind(run_id).fetch_optional(&mut **tx).await?;
            if let Some(started) = started {
                let payload = DB::document_row(&started, "payload")?;
                if payload["recovery_kind"] == "redrive" {
                    reused = payload["resume_step_sequence"].as_i64().unwrap_or(1) - 1;
                }
            }
        }
        let recorded = activities
            .max(timers)
            .max(wait_sequence)
            .max(children)
            .max(scoped)
            .max(reused);
        let Some(delivered) = DB::optional_number(&run, "cancellation_delivery_sequence")? else {
            return Ok(recorded);
        };
        let delivery = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='CooperativeCancellationDelivered' ORDER BY sequence LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?.map(|row| DB::document_row(&row, "payload")).transpose()?;
        let task = Self::query("SELECT namespace,lease_owner FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='leased' ORDER BY id DESC LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?;
        let mut runtime = None;
        if let Some(task) = task {
            runtime = Self::query("SELECT runtime FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
                .bind(DB::string(&task, "namespace")?).bind(DB::string(&task, "lease_owner")?).fetch_optional(&mut **tx).await?
                .map(|row| DB::string(&row, "runtime")).transpose()?;
        }
        Ok(after_delivery(recorded, delivered, delivery.as_ref(), runtime.as_deref()))
    }

    /// `pendingSignalWaitIdForOpenSignalWait`: a new signal wait takes the
    /// identity of the earliest pending signal of its name whose identity no
    /// wait of that name was opened under yet, so the wait resolves with it;
    /// otherwise it gets a fresh identity. "Opened" reads the same history
    /// view as every other wait decision.
    async fn pending_signal_wait_id(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        name: &str,
    ) -> Result<Option<String>> {
        let pending = Self::query("SELECT signal_wait_id FROM workflow_signal_records WHERE workflow_run_id=$1 AND signal_name=$2 AND status='received' AND closed_at IS NULL ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,received_at,id")
            .bind(run_id).bind(name).fetch_all(&mut **tx).await?;
        if pending.is_empty() {
            return Ok(None);
        }
        let waits = Self::waits(tx, run_id).await?;
        for row in pending {
            if let Some(id) = DB::optional_string(&row, "signal_wait_id")?.filter(|id| !id.is_empty() && !waits.taken(name, id)) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// `UnprojectedSignalDelivery::allows`: the server cannot load an
    /// external worker's workflow class, so a run delivers a received signal
    /// its worker declared even without an open wait. A run without a worker
    /// declaration delivers none that way.
    ///
    /// Server #1969: the declaration need not be a durable contract. PHP
    /// also required every declared query and update to carry a handler
    /// contract, so a worker that named a query or update without one left
    /// its declared signals undelivered and the run waiting until something
    /// unrelated woke it. Handler contracts describe query and update
    /// arguments; they say nothing about whether a signal has a handler.
    async fn declared_signals(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<Vec<String>>> {
        let Some(started) = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='WorkflowStarted' ORDER BY sequence LIMIT 1")
            .bind(run_id).fetch_optional(&mut **tx).await?
        else {
            return Ok(None);
        };
        let started = DB::document_row(&started, "payload")?;
        if let Some(names) = super::run_observation::declared_signal_names(&started) {
            return Ok(Some(names));
        }
        // A run started before its worker registered, and a continuation,
        // start without a captured contract. The run's first accepted task
        // completion binds the completing worker's declaration (Server #962),
        // a successor's including when it changes type or queue. Signal
        // delivery uses that bound declaration as the start's (Server #1947).
        // A run that has not bound yet has none, as before.
        let bound = Self::bound_contract(&mut **tx, run_id).await?;
        Ok(super::run_observation::declared_signal_names(&super::update_contracts::effective(&started, bound.as_ref())))
    }

    /// `PendingMessageTask::signalCanAdvanceRun`: an open condition wait
    /// whose timeout has not fired takes any signal; a signal wait open or
    /// held under the signal's identity takes its own; a run whose durable
    /// contract declares the name takes it without a wait.
    ///
    /// A wait a received signal already holds counts as `held` says
    /// (`includeReceivedProjectedSignalWait`): every such wait when a signal
    /// or update is accepted. After a workflow task completes or
    /// acknowledges waiting, only a scoped one (Server #1882): a scope's
    /// fence keeps that signal as the wait's outcome, so it must still get
    /// its own task, while an unscoped held signal Core cannot apply is not
    /// delivered again and again. A close checks none.
    ///
    /// A signal a scoped condition wait could take when it arrived keeps
    /// that turn after the scope's fence cancels the wait (Server #1895), in
    /// every mode, so a close waits for it too.
    fn signal_can_advance(
        waits: &super::wait_history::Waits,
        declared: Option<&[String]>,
        signal_id: &str,
        name: &str,
        signal_wait_id: Option<&str>,
        held: HeldWaits,
    ) -> bool {
        waits.advanceable_condition()
            || waits.ordered_condition_can_consume(signal_id)
            || waits.fenced_condition_input(signal_id)
            || signal_wait_id.is_some_and(|signal_wait_id| waits.signal_advanceable(name, signal_wait_id, held))
            || declared.is_some_and(|names| names.iter().any(|declared| declared == name))
    }

    /// The run's waits and its declared signals.
    async fn signal_delivery(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<(super::wait_history::Waits, Option<Vec<String>>)> {
        Ok((Self::waits(tx, run_id).await?, Self::declared_signals(tx, run_id).await?))
    }

    /// `PendingMessageTask::hasDeliverableSignal`: a received signal that can
    /// advance the run, after the one this task applied. Server 2.10.0 holds
    /// a worker's close for it, since the worker read history before that
    /// signal committed.
    pub(super) async fn deliverable_signal(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        applied: Option<&str>,
    ) -> Result<bool> {
        Ok(Self::next_eligible_signal(tx, run_id, applied, HeldWaits::Excluded).await?.is_some())
    }

    pub(super) async fn signal_order(tx: &mut Transaction<'_, DB>, run_id: &str, signal: &str) -> Result<Option<SignalOrder>> {
        Self::query("SELECT id,command_sequence,received_at,created_at FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2")
            .bind(signal).bind(run_id).fetch_optional(&mut **tx).await?
            .map(|row| SignalOrder::read::<DB>(&row)).transpose()
    }

    /// `PendingMessageTask::nextEligibleSignal`: the first received signal,
    /// in Core's order, that can advance the run. With the signal a task
    /// just attempted, only one that follows it (`signalFollows`); none
    /// otherwise, so a signal the task left received is not offered again.
    pub(super) async fn next_eligible_signal(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        attempted: Option<&str>,
        held: HeldWaits,
    ) -> Result<Option<DB::Row>> {
        let signals = Self::query(super::follow_up_census::RECEIVED_SIGNALS_SQL).bind(run_id).fetch_all(&mut **tx).await?;
        if signals.is_empty() {
            return Ok(None);
        }
        let attempted = match attempted {
            Some(signal) => Self::signal_order(tx, run_id, signal).await?,
            None => None,
        };
        let (waits, declared) = Self::signal_delivery(tx, run_id).await?;
        for signal in signals {
            if !Self::signal_can_advance(
                &waits,
                declared.as_deref(),
                &DB::string(&signal, "id")?,
                &DB::string(&signal, "signal_name")?,
                DB::optional_string(&signal, "signal_wait_id")?.as_deref(),
                held,
            ) {
                continue;
            }
            if attempted.as_ref().is_none_or(|attempted| SignalOrder::read::<DB>(&signal).is_ok_and(|order| order.follows(attempted))) {
                return Ok(Some(signal));
            }
        }
        Ok(None)
    }

    /// `PendingMessageTask::createForRun`: while the run has no open
    /// workflow task, deliver its next message. An accepted update goes
    /// unless an earlier signal is unapplied; a signal when its wait is open.
    pub(super) async fn enqueue_next_message(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        held: HeldWaits,
    ) -> Result<()> {
        if Self::open_run_status(&Self::read_run_status(tx, run_id).await?) {
            Self::next_message_task(tx, run_id, queue, None, held, None).await?;
        }
        Ok(())
    }

    async fn read_run_status(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<String> {
        Self::transition_run_status(tx, run_id, false).await
    }

    fn open_run_status(status: &str) -> bool {
        matches!(status, "pending" | "running" | "waiting")
    }

    /// The next update or signal task for a run already checked to be open.
    /// The caller holds the transition through the check and task creation.
    async fn next_message_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        attempted: Option<&str>,
        held: HeldWaits,
        census: Option<super::follow_up_census::MessageCensus>,
    ) -> Result<Option<String>> {
        // Server #1683: a completion's follow-up census already counted the
        // open tasks and found whether an update or a signal is waiting.
        let open = match census {
            Some(census) => census.open_workflow_tasks,
            None => Self::scalar(super::follow_up_census::OPEN_WORKFLOW_TASKS_SQL).bind(run_id).fetch_one(&mut **tx).await?,
        };
        // Server #1688: the one open task may be the turn a completed update
        // queued for its open condition (#1446), not yet claimed. A signal
        // takes that turn as its own task below.
        let evaluation = if open == 1 {
            Self::unclaimed_update_evaluation(tx, run_id).await?
        } else {
            None
        };
        if open != 0 && evaluation.is_none() {
            return Ok(None);
        }
        // Server #2109: a due timer whose wait nothing decides any more
        // fires before a later message gets its task.
        let mut held = held;
        let at = now();
        if match census {
            Some(census) => census.overdue_timers,
            None => Self::has_overdue_timer(tx, run_id, at).await?,
        } {
            use super::due_timeouts::Settled;
            // The queued evaluation decides the wait, on its own.
            if evaluation.is_some() {
                return Ok(None);
            }
            match Box::pin(Self::settle_due_timers(tx, run_id, at, attempted)).await? {
                Settled::Clear => {}
                Settled::Fired => return Self::ready_turn(tx, run_id).await,
                Settled::Evaluation => return Ok(None),
                // The wait this signal holds has no other way to it.
                Settled::Input => held = HeldWaits::Included,
            }
        }
        // With neither an accepted update nor a received signal there is no
        // message, as the reads below would find.
        if census.is_some_and(|census| !census.accepted_updates && !census.received_signals) {
            return Ok(None);
        }
        // `nextReadyUpdate`: the earliest accepted update, unless an earlier
        // signal is still unapplied. That signal then goes first.
        let update = if census.is_none_or(|census| census.accepted_updates) {
            Self::query(super::follow_up_census::NEXT_UPDATE_SQL).bind(run_id).fetch_optional(&mut **tx).await?
        } else {
            None
        };
        // Server #2063: a cancelled run's updates are held once its workflow
        // had a turn. They close with the run, and signals go on.
        let update = if update.is_some() && Self::updates_held(&mut *tx, run_id).await? { None } else { update };
        if let Some(update) = update
            && Self::blocking_signal(
                tx,
                run_id,
                DB::optional_number(&update, "command_sequence")?,
                None,
            )
            .await?
            .is_none()
        {
            // An accepted update goes before any later signal. It keeps the
            // evaluation's turn ahead of it, as before.
            if evaluation.is_some() {
                return Ok(None);
            }
            let task_id = Self::create_update_task(
                tx,
                run_id,
                queue,
                &DB::string(&update, "id")?,
                &DB::string(&update, "workflow_command_id")?,
            )
            .await?;
            return Ok(Some(task_id));
        }
        let Some(signal) = Self::next_eligible_signal(tx, run_id, attempted, held).await? else {
            return Ok(None);
        };
        {
            let name = DB::string(&signal, "signal_name")?;
            // A signal recorded without a wait id (an imported one) keeps
            // none, as `WorkflowTaskPayload::forSignal` omits a null field.
            let signal_wait_id = DB::optional_string(&signal, "signal_wait_id")?;
            // `WorkflowTaskPayload::forSignal`.
            let signal_id = DB::string(&signal, "id")?;
            let mut payload = json!({"workflow_wait_kind":"signal",
                "open_wait_id":format!("signal-application:{signal_id}"),"resume_source_kind":"workflow_signal",
                "resume_source_id":signal_id,"workflow_signal_id":signal_id,"signal_name":name,
                "workflow_command_id":DB::string(&signal, "workflow_command_id")?});
            if let Some(signal_wait_id) = signal_wait_id {
                payload["signal_wait_id"] = json!(signal_wait_id);
            }
            Self::signal_resume_task(tx, run_id, queue, evaluation.as_deref(), payload).await.map(Some)
        }
    }

    /// Record the outcomes this turn applies with its checkpoint or completion.
    /// `recordAppliedSignalForSignalResume`: a signal-resumed task applies
    /// its signal once. A signal already applied (by an earlier prefix
    /// checkpoint on the same claim) is left as it is, as Core leaves it.
    /// For a `checkpoint`, a signal Core would not apply (its command
    /// unavailable, its wait not open or another wait open) is skipped as
    /// Core skips it; a completion keeps native's refusals for those.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_task_inputs(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
        task: &DB::Row,
        transition_codec: Arc<Semaphore>,
        checkpoint: bool,
        commands: &[Value],
        resolved: Option<&super::signal_payloads::ResolvedSignal>,
        body: Option<&Value>,
    ) -> Result<Option<Value>> {
        use super::condition_resolution_clock as clock;

        let confirmation = clock::confirmation(body)?;
        let payload = DB::document_row(task, "payload")?;
        let turn = payload[super::workflow_turns::CLAIM_ORDINAL].as_i64();
        if let (Some(ordinal), Some(activity_id)) = (turn, payload["activity_execution_id"].as_str()) {
            Self::record_workflow_turn_activity(tx, run_id, ordinal, task_id, activity_id).await?;
        }
        if let Some(ordinal) = turn.filter(|_| super::workflow_turns::has_group_wake_inputs(&payload)) {
            Self::record_group_wake_inputs(tx, run_id, ordinal, task_id, &payload).await?;
        }
        if let Some(ordinal) = turn
            && payload.get(super::workflow_turns::CHILD_RESUME_EVENT).is_some()
        {
            Self::record_workflow_turn_child(tx, run_id, ordinal, task_id, &payload).await?;
        }
        if let Some(ordinal) = turn
            && payload[super::workflow_turns::CLAIM_OUTCOME_AUTHORING] == true
        {
            Self::record_workflow_turn_command_outcome(tx, run_id, ordinal, task_id, &payload).await?;
        }
        if confirmation.is_some() && !clock::authorized(&payload) {
            return Err(clock::authoring_required());
        }
        if payload["resume_source_kind"] != "workflow_signal" {
            if let Some(ordinal) = turn.filter(|_| payload["resume_source_kind"] == "timer") {
                let timer_id = text(&payload, "resume_source_id")?;
                Self::record_workflow_turn_timer(tx, run_id, ordinal, task_id, timer_id).await?;
            }
            if let Some(wait_id) = confirmation {
                let waits = Self::waits(tx, run_id).await?;
                let wait = waits.conditions.iter()
                    .find(|wait| wait.id == wait_id && wait.advanceable())
                    .ok_or_else(clock::mismatch)?;
                let opening = waits.condition_opening(wait_id)
                    .filter(|opening| clock::confirmable(opening, &payload))
                    .ok_or_else(clock::mismatch)?;
                if commands.iter().any(|command| command["type"] == "open_condition_wait"
                    && command["condition_wait_occurrence_id"].as_str() == wait.occurrence())
                {
                    return Err(clock::mismatch());
                }
                let mut satisfied = wait.satisfied(Some(opening), &payload);
                if let Some(candidate) = clock::claimed_candidate(&payload, wait_id) {
                    satisfied[clock::CLOCK] = candidate.clone();
                }
                Self::append(tx, run_id, "ConditionWaitSatisfied", satisfied, Some(task_id), None).await?;
                if let Some(sequence) = wait.sequence {
                    Self::cancel_wait_timeout(tx, run_id,
                        &json!({"sequence":sequence,"condition_wait_id":wait_id}), task_id, now()).await?;
                }
            }
            return Ok(None);
        }
        // Server #1875: every path that applies a signal refuses one behind
        // a selection resolved after its task's history. Completion and the
        // waiting acknowledgement release such a task first.
        if Self::signal_behind_selection(tx, run_id, task).await?.is_some() {
            return Err(refuse(StatusCode::CONFLICT, super::updates::SIGNAL_BEHIND_SELECTION));
        }
        let signal_id = text(&payload, "workflow_signal_id")?;
        // The signal's own command, never one of another workflow (Server #765).
        let Some(signal) = Self::query("SELECT s.*,c.message_sequence FROM workflow_signal_records s JOIN workflow_commands c ON c.id=s.workflow_command_id AND c.workflow_instance_id=s.workflow_instance_id WHERE s.id=$1 AND s.workflow_run_id=$2")
            .bind(signal_id).bind(run_id).fetch_optional(&mut **tx).await?
        else {
            return if checkpoint && confirmation.is_none() {
                Ok(None)
            } else {
                Err(refuse(StatusCode::CONFLICT, "signal_command_unavailable"))
            };
        };
        match DB::string(&signal, "status")?.as_str() {
            "received" => {}
            "applied" if confirmation.is_none() => return Ok(None),
            "applied" => return Err(clock::mismatch()),
            _ => return Err(refuse(StatusCode::CONFLICT, "signal_already_applied")),
        }
        let name = DB::string(&signal, "signal_name")?;
        let mut wait_id = DB::optional_string(&signal, "signal_wait_id")?;
        let waits = Self::waits(tx, run_id).await?;
        // `recordAppliedSignalForSignalResume`: the wait opened under the
        // signal's identity, whatever has happened to it since. A signal
        // buffered (`signal-command:`) before any wait took its identity is
        // delivered to the latest wait of its name still open, and keeps that
        // identity (`openWaitIdForName`).
        let recorded_wait_id = wait_id.clone();
        let mut opening = wait_id.as_deref().and_then(|id| waits.signal_opening(&name, id));
        if opening.is_none()
            && wait_id.as_deref().is_some_and(|id| id.starts_with("signal-command:"))
            && let Some(active) = waits.latest_open_signal(&name)
        {
            opening = waits.signal_opening(&name, &active.id);
            wait_id = Some(active.id.clone());
        }
        let sequence = opening.and_then(|opening| opening.sequence);
        // A declared signal applies without a sequence
        // (`UnprojectedSignalDelivery`); a wait a cancellation scope cancelled
        // keeps its received signal (`ScopedWaitCancellation::cancelled`).
        let declared = Self::declared_signals(tx, run_id)
            .await?
            .is_some_and(|names| names.contains(&name));
        let scope_cancelled = wait_id.as_deref().is_some_and(|id| waits.scope_cancelled(id));
        let applies = (sequence.is_some() || declared) && !scope_cancelled;
        // An ordinary run may have started before its worker registered. A
        // signal task leased to a worker declaring this handler still records
        // its application on a successful turn, including a false condition
        // wake. Older workers could send fail_workflow when a handler threw.
        let records_application = applies || (!scope_cancelled
            && payload[super::cooperative::CLAIM_KEY]["declared_signal_handler"].as_str() == Some(name.as_str())
            && !commands.iter().any(|command| command["type"] == "fail_workflow"));
        // `recordSatisfiedConditionWaitForSignalResume` then satisfies the
        // latest open condition wait whose timeout has not fired.
        let condition = if let Some(wait_id) = confirmation {
            waits.conditions.iter().find(|wait| wait.id == wait_id && wait.advanceable())
        } else {
            waits.latest_open_condition()
        };
        if let Some(confirmed) = confirmation {
            let selected = condition.and_then(|_| waits.condition_opening(confirmed));
            if selected.is_none_or(|opening| !clock::confirmable(opening, &payload)) {
                return Err(clock::mismatch());
            }
        }
        let ordered_input = waits.ordered_condition_can_consume(signal_id);
        if !records_application && condition.is_none() && !ordered_input {
            // Core leaves the signal received and completes the task. Native
            // refuses such a completion, unless Core's own history explains
            // it: the signal names a wait the run has had, or a condition wait
            // that could take it timed out after it arrived, or a scope's
            // fence cancelled it after it arrived (Server #1895), or the run's
            // cancellation was delivered at it (Server #2053).
            let known = wait_id.as_deref().is_some_and(|id| waits.knows(id));
            let raced = waits.received_at(signal_id).is_some_and(|received| {
                waits.conditions.iter().any(|wait| wait.is_open() && wait.fired_at.is_some_and(|fired| fired > received))
            }) || waits.fenced_condition_input(signal_id) || waits.delivered_condition_input(signal_id);
            if checkpoint || known || raced {
                return Ok(None);
            }
            let reason = if waits.any_current() { "signal_wait_mismatch" } else { "signal_wait_not_open" };
            return Err(refuse(StatusCode::CONFLICT, reason));
        }
        // A wait keeps its existing storage sequence. A worker's declaration
        // on the claim provides application evidence without turning a
        // condition input into a named signal wait.
        let record_sequence = if applies { sequence } else { condition.and_then(|wait| wait.sequence) };
        let mut winner = None;
        if records_application || record_sequence.is_some() || ordered_input {
            // Arguments stored by reference were resolved before this
            // transaction, for exactly this reference (Server #979).
            let stored = DB::string(&signal, "arguments")?;
            let resolved = resolved.filter(|resolved| resolved.signal_id == signal_id && resolved.stored == stored)
                .map(|resolved| &resolved.payload);
            let (inline_value, external_value) = match resolved {
                Some(ResolvedSignalPayload::Protected) => (stored, None),
                None if crate::codec::protected_prefix(stored.as_bytes()) => (stored, None),
                _ => {
                    let (arguments, value) = match resolved {
                        Some(ResolvedSignalPayload::Plain { arguments, value }) => (arguments.clone(), value.as_ref()),
                        _ => (stored, None),
                    };
                    let plain = prepare_control_arguments(
                        transition_codec, name.clone(), arguments, "invalid_signal_arguments", false,
                    ).await?;
                    (plain.value, value)
                }
            };
            let command_id = DB::string(&signal, "workflow_command_id")?;
            let applied_at = now();
            Self::query("UPDATE workflow_commands SET applied_at=$1 WHERE id=$2 AND workflow_instance_id=$3")
                .bind(DB::bind_time(applied_at))
                .bind(&command_id)
                .bind(DB::string(&signal, "workflow_instance_id")?)
                .execute(&mut **tx)
                .await?;
            // Application keeps the identity it applied under; a condition
            // wait consuming the signal leaves its identity as it was.
            let stored_wait_id = if applies { wait_id.as_deref() } else { recorded_wait_id.as_deref() };
            Self::query("UPDATE workflow_signal_records SET status='applied',signal_wait_id=$1,workflow_sequence=$2,applied_at=$3,closed_at=$4 WHERE id=$5")
                .bind(stored_wait_id).bind(DB::optional_integer(record_sequence)).bind(DB::bind_time(applied_at))
                .bind(DB::bind_time(applied_at)).bind(signal_id).execute(&mut **tx).await?;
            let run = Self::query(
                "SELECT workflow_instance_id,message_cursor_position,import_source FROM workflow_runs WHERE id=$1",
            )
            .bind(run_id)
            .fetch_one(&mut **tx)
            .await?;
            let previous = DB::number(&run, "message_cursor_position")?;
            let position = DB::number(&signal, "message_sequence")?;
            // An imported run's cursor starts after every message in its
            // export, so a signal that was still waiting there lies behind
            // it. The cursor only moves forward, as Workflow's does
            // (Server #2037).
            let behind = position <= previous;
            if behind && !super::workflow_import::imported::<DB>(&run)? {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    "signal_message_order_mismatch",
                ));
            }
            if !behind {
                Self::query("UPDATE workflow_runs SET message_cursor_position=$1 WHERE id=$2")
                    .bind(position)
                    .bind(run_id)
                    .execute(&mut **tx)
                    .await?;
                Self::append(tx, run_id, "MessageCursorAdvanced", json!({"stream_key":format!("instance:{}",DB::string(&run,"workflow_instance_id")?),"previous_position":previous,"new_position":position,"task":Self::task_snapshot(task)?}), Some(task_id), None).await?;
            }
            if records_application {
                if let (Some(sequence), Some(id)) = (sequence, wait_id.as_deref()) {
                    Self::cancel_wait_timeout(tx, run_id, &json!({"sequence":sequence,"signal_wait_id":id}), task_id, applied_at).await?;
                }
                // A value above the threshold is recorded by reference, as
                // `externalizeForNamespace` stores it.
                let value = match external_value {
                    Some(value) => {
                        Self::claim_external_for(tx, &value.namespace, &value.reference, &value.uri).await?;
                        wire(&value.stored)
                    }
                    None => wire(&inline_value),
                };
                let mut applied = json!({"workflow_command_id":command_id,"signal_id":signal_id,"signal_name":name,"value":value});
                if let Some(wait_id) = &wait_id {
                    applied["signal_wait_id"] = json!(wait_id);
                }
                if let Some(sequence) = sequence {
                    applied["sequence"] = json!(sequence);
                }
                // The opening's parallel group (`payloadForPath`), then the
                // selection winner the application decides.
                let group = opening.map(|opening| super::activity_metadata::payload_for_path(&opening.payload)).unwrap_or_default();
                applied.as_object_mut().unwrap().extend(group.clone());
                Self::append_turn_application(tx, run_id, task_id, turn, "SignalApplied", applied, Some(&command_id)).await?;
                if let Some(id) = wait_id.as_deref() {
                    winner = Self::claim_wait_selection(tx, run_id, &group, "signal", id, "SignalApplied").await?;
                }
            }
        }
        if let Some(condition) = condition {
            // On a full turn the worker reevaluates every condition in the
            // reached all barrier. Still-false members supply replacement
            // commands. A prefix checkpoint can observe just one member.
            let group = if checkpoint { None } else {
                waits.condition_opening(&condition.id).and_then(super::wait_history::Opening::all_group_root)
            };
            let awakened = if let Some(group) = group {
                waits.conditions.iter().filter(|wait| {
                    wait.advanceable()
                        && waits.condition_opening(&wait.id).and_then(super::wait_history::Opening::all_group_root) == Some(group)
                }).collect::<Vec<_>>()
            } else {
                vec![condition]
            };
            for condition in awakened {
                let condition_opening = waits.condition_opening(&condition.id);
                if condition_opening.is_some_and(|opening| {
                    super::wait_timeouts::uses_condition_input_order(&opening.payload)
                }) {
                    // The signal's application is input evidence. For a
                    // marked condition it does not settle the predicate.
                    continue;
                }
                let mut satisfied = condition.satisfied(condition_opening, &payload);
                // A task that reopens the same occurrence claims no winner.
                let selected = super::selections::is_selection(&satisfied);
                let mut reopens = 0;
                if let Some(occurrence) = condition.occurrence() {
                    for command in commands.iter().filter(|command| {
                        command["type"] == "open_condition_wait" && command["condition_wait_occurrence_id"] == occurrence
                    }) {
                        if selected && command["parallel_group_path"] != satisfied["parallel_group_path"] {
                            return Err(super::all_groups::invalid());
                        }
                        reopens += 1;
                    }
                }
                let reopened = reopens != 0;
                if condition_opening.is_some_and(|opening| clock::marked(&opening.payload)) {
                    if confirmation != Some(condition.id.as_str()) {
                        // Without confirmation the task records no
                        // satisfaction. It may reopen the same occurrence,
                        // or close the run with `fail_workflow` (a
                        // cancellation delivered at the wait, or a throwing
                        // signal handler); the open wait closes with the run.
                        // Successful closure, continue-as-new and any other
                        // durable work require confirmation.
                        let only_reopens = commands.iter().filter(|command| !is_terminal(command)).all(|command| {
                            (command["type"] == "open_condition_wait"
                                && command["condition_wait_occurrence_id"].as_str() == condition.occurrence())
                                || (reopened && command["type"] == "record_version_marker")
                        });
                        let fails_only = commands.iter().filter(|command| is_terminal(command))
                            .all(|command| command["type"] == "fail_workflow");
                        if !only_reopens || reopens > 1 || !fails_only {
                            return Err(refuse(StatusCode::CONFLICT, "condition_wait_resolution_clock_confirmation_required"));
                        }
                        continue;
                    }
                    if reopened {
                        return Err(clock::mismatch());
                    }
                    if let Some(candidate) = clock::claimed_candidate(&payload, &condition.id) {
                        satisfied[clock::CLOCK] = candidate.clone();
                    }
                }
                if reopened && selected {
                    satisfied["condition_wait_reopened"] = json!(true);
                }
                Self::append_turn_application(tx, run_id, task_id, turn.filter(|_| !records_application), "ConditionWaitSatisfied", satisfied, None).await?;
                if !reopened {
                    let group = condition_opening.map(|opening| super::activity_metadata::payload_for_path(&opening.payload)).unwrap_or_default();
                    if let Some(selected) =
                        Self::claim_wait_selection(tx, run_id, &group, "condition", &condition.id, "ConditionWaitSatisfied").await?
                    {
                        winner = Some(selected);
                    }
                }
                if let Some(sequence) = condition.sequence {
                    Self::cancel_wait_timeout(tx, run_id, &json!({"sequence":sequence,"condition_wait_id":condition.id}), task_id, now()).await?;
                }
            }
        }
        Ok(winner)
    }

    /// `ParallelChildGroup::claimSelectionWinner` for a wait member: the
    /// first member of a selection to resolve wins it (`SelectionResolved`).
    /// Native serves a selection directly over its waits; one nested in
    /// another group, or with a member wider than one sequence, stays an
    /// explicit unqualified shape rather than a silent divergence.
    pub(super) async fn claim_wait_selection(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        group: &serde_json::Map<String, Value>,
        kind: &str,
        identity: &str,
        event_type: &str,
    ) -> Result<Option<Value>> {
        let path = group.get("parallel_group_path").and_then(Value::as_array).cloned().unwrap_or_default();
        if !path.iter().any(super::selections::is_selection) {
            return Ok(None);
        }
        let unqualified = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "development_selection_shape_unqualified");
        let [member] = path.as_slice() else { return Err(unqualified()) };
        let index = member["parallel_group_index"].as_i64().ok_or_else(unqualified)?;
        let base = member["parallel_group_base_sequence"].as_i64().ok_or_else(unqualified)?;
        let mut metadata = member.clone();
        if metadata["selection_member_size"].as_i64().unwrap_or(1) != 1 || metadata["selection_member_kind"] != kind {
            return Err(unqualified());
        }
        if metadata.get("selection_member_base_sequence").is_none() {
            metadata["selection_member_base_sequence"] = json!(base + index);
        }
        if metadata.get("selection_member_index").is_none() {
            metadata["selection_member_index"] = json!(index);
        }
        let recorded = Self::resolve_selection(tx, run_id, &metadata, kind, identity, event_type).await?;
        Ok(recorded.then_some(metadata))
    }

    pub(crate) async fn register(
        &self,
        body: Value,
        config: &super::QueryTaskConfig,
        protocol: Option<&str>,
    ) -> Result<Value> {
        let worker_id = text(&body, "worker_id")?;
        let queue = text(&body, "task_queue")?;
        for field in ["supported_workflow_types", "supported_activity_types"] {
            if body[field].as_array().is_none_or(|types| {
                types.len() > 1000
                    || types
                        .iter()
                        .any(|v| v.as_str().is_none_or(|s| s.is_empty() || s.len() > 255))
            }) {
                return Err(refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_worker_definition",
                ));
            }
        }
        let runtime = text(&body, "runtime")?;
        let mut registration = super::worker_management::Registration::parse(&body)?;
        registration.record_protocol(protocol);
        let supplied_contracts = body
            .get("workflow_command_contracts")
            .map(|contracts| {
                super::worker_contracts::normalize_supplied(contracts, &body["supported_workflow_types"])
            })
            .transpose()?;
        let token = super::worker_incarnations::token().await?;
        let mut tx = self.begin().await?;
        let previous = Self::query("SELECT worker_id,status,workflow_command_contracts,workflow_definition_fingerprints,process_metrics FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(worker_id).fetch_optional(&mut *tx).await?;
        // Only an active registration guards its workflow definitions.
        let current = match &previous {
            Some(worker) if DB::optional_string(worker, "status")?.as_deref() == Some("active") => {
                Some(
                    DB::optional_document_row(worker, "workflow_definition_fingerprints")?
                        .unwrap_or(Value::Null),
                )
            }
            _ => None,
        };
        let supported_types: Vec<String> = body["supported_workflow_types"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect();
        let fingerprints = registration.reconcile(current.as_ref(), &supported_types)?;
        let contracts = match supplied_contracts {
            Some(contracts) => contracts,
            None => {
                let existing = match &previous {
                    Some(worker) => {
                        DB::optional_document_row(worker, "workflow_command_contracts")?
                            .unwrap_or(Value::Null)
                    }
                    None => Value::Null,
                };
                super::worker_contracts::normalize(&existing, &body["supported_workflow_types"])?
            }
        };
        if previous.is_some() {
            // `releaseLeasedWorkflowTasksForReplacedWorker`: a replaced worker
            // process holds no sticky cache, so its runs lose their affinity.
            Self::query("UPDATE workflow_runs SET sticky_worker_id=NULL,sticky_until=NULL WHERE namespace=$1 AND sticky_worker_id=$2")
                .bind(self.namespace.as_ref()).bind(worker_id).execute(&mut *tx).await?;
            // Match PHP's registration boundary: return original workflow leases
            // to ready without a repair command/history event. Token rotation
            // and lease release commit together; failure restores the old attempt.
            Self::query("UPDATE workflow_tasks SET status='ready',leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,ready_origin_at=$1 WHERE namespace=$2 AND lease_owner=$3 AND task_type='workflow' AND status='leased'")
                .bind(DB::bind_time(now())).bind(self.namespace.as_ref()).bind(worker_id).execute(&mut *tx).await?;
            // A started activity keeps its lease (Server #2033).
            Self::return_unadmitted_activity_deliveries(&mut tx, self.namespace.as_ref(), worker_id).await?;
            // The new registration's token must not settle a validation the
            // replaced process holds: its leased update validations return to
            // pending and a later poll opens a new attempt.
            Self::query("UPDATE workflow_update_validation_tasks SET status='pending',lease_owner=NULL,lease_expires_at=NULL,updated_at=$1 WHERE namespace=$2 AND lease_owner=$3 AND status='leased'")
                .bind(DB::bind_time(now())).bind(self.namespace.as_ref()).bind(worker_id).execute(&mut *tx).await?;
        }
        Self::query(DB::WORKER_REGISTRATION_SQL)
            .bind(self.namespace.as_ref())
            .bind(worker_id)
            .bind(queue)
            .bind(runtime)
            .bind(body["sdk_version"].as_str())
            .bind(body["build_id"].as_str())
            .bind(DB::document(&body["supported_workflow_types"]))
            .bind(DB::document(&body["supported_activity_types"]))
            .bind(DB::optional_document(&body["capabilities"]))
            .bind(DB::optional_document(&body["capability_manifest"]))
            .bind(DB::bind_time(now()))
            .bind(DB::bind_time(now()))
            .bind(DB::bind_time(now()))
            .execute(&mut *tx)
            .await?;
        let status = Self::registration_status(&mut tx, self.namespace.as_ref(), queue, body["build_id"].as_str()).await?;
        Self::query("UPDATE workflow_worker_registrations SET status=$1,workflow_command_contracts=$2 WHERE worker_id=$3 AND namespace=$4")
            .bind(status).bind(DB::document(&contracts)).bind(worker_id).bind(self.namespace.as_ref()).execute(&mut *tx).await?;
        Self::record_registration(
            &mut tx,
            self.namespace.as_ref(),
            worker_id,
            &registration,
            &fingerprints,
        )
        .await?;
        self.rotate_incarnation(&mut tx, worker_id, &token).await?;
        // A process that says it's the one from before brings no other code.
        let process = super::worker_poll_fence::process_identity(body.get("process_metrics").cloned());
        let replaced = previous.as_ref().map(|worker| DB::optional_document_row(worker, "process_metrics")).transpose()?.flatten();
        if !supported_types.is_empty() && (process.is_empty() || process != super::worker_poll_fence::process_identity(replaced)) {
            Self::try_blocked_runs_sooner(&mut tx, self.namespace.as_ref(), queue).await?;
        }
        tx.commit().await?;
        self.wake.notify_waiters();
        // Each registration also removes a few registrations past their
        // retention (Server #553), so restarts that never deregister do not
        // grow the namespace's worker list. Failure never fails registration.
        if let Err(error) = self
            .expire_worker_registrations(super::worker_management::INLINE_EXPIRY_LIMIT)
            .await
        {
            error.log_background_failure("worker_registration_expiry_failed");
        }
        let mut receipt = json!({"worker_id": worker_id, "registration_token":token, "registered": true, "namespace": self.namespace.as_ref(), "task_queue": queue,
            "runtime": body["runtime"], "build_id": body["build_id"], "heartbeat_interval_seconds": config.worker_heartbeat_interval_seconds,
            "status": status, "capabilities": body["capabilities"], "capability_manifest": body["capability_manifest"]});
        if let Some(detail) = body["runtime_detail"].as_str() {
            receipt["runtime_detail"] = json!(detail);
        }
        Ok(receipt)
    }

    /// The worker-plane unfenced deregistration.
    pub(crate) async fn deregister(&self, worker_id: &str) -> Result<Value> {
        self.remove_registration(worker_id, false).await
    }

    /// An administrator's removal (`DELETE /api/workers/{worker_id}`). The
    /// admin role is the authority, so it needs no worker's registration token.
    pub(crate) async fn remove_worker(&self, worker_id: &str) -> Result<Value> {
        self.remove_registration(worker_id, true).await
    }

    async fn remove_registration(&self, worker_id: &str, administrator: bool) -> Result<Value> {
        let mut tx = self.begin().await?;
        // A worker whose requests carry its registration token is released
        // only through the fenced route that checks it.
        if !administrator && Self::lease_credential_required(
            &mut tx,
            self.namespace.as_ref(),
            worker_id,
            super::lease_policy::LeaseCredentialPolicy::configured(),
        )
        .await?
        {
            return Err(refuse(StatusCode::CONFLICT, "worker_deregistration_requires_registration_token"));
        }
        let deleted = Self::query(
            "DELETE FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2",
        )
        .bind(worker_id)
        .bind(self.namespace.as_ref())
        .execute(&mut *tx)
        .await?;
        if DB::affected(deleted) == 0 {
            return Err(refuse(StatusCode::NOT_FOUND, "worker_not_found"));
        }
        self.retire_incarnation(&mut tx, worker_id).await?;
        Self::revoke_worker_activity_leases(&mut tx, self.namespace.as_ref(), worker_id, None).await?;
        // Revocation expires the existing fence; later polling creates a new
        // attempt before work can be accepted from another worker.
        let recovered = DB::affected(Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE lease_owner=$2 AND namespace=$3 AND status='leased' AND task_type='workflow'")
            .bind(DB::bind_time(now())).bind(worker_id).bind(self.namespace.as_ref()).execute(&mut *tx).await?);
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(
            json!({"worker_id": worker_id, "outcome": "deregistered", "recovered_workflow_task_count": recovered}),
        )
    }

    /// A poll with the default page sizes and PHP's default 30-second wait.
    #[cfg(test)]
    pub(crate) async fn poll(
        &self,
        body: Value,
        kind: &'static str,
        protocol_version: &str,
    ) -> Result<Value> {
        self.poll_with_pages(body, kind, protocol_version, Default::default(), 30)
            .await
    }

    /// A workflow or activity poll, with the configured history page sizes.
    /// A poll that names no `timeout_seconds` waits `default_wait` seconds,
    /// as PHP's `LongPoller` waits DW_WORKER_POLL_TIMEOUT.
    #[cfg(test)]
    pub(crate) async fn poll_with_pages(
        &self,
        body: Value,
        kind: &'static str,
        protocol_version: &str,
        pages: super::history_pages::HistoryPages,
        default_wait: u64,
    ) -> Result<Value> {
        self.poll_with_trace_registration(body, kind, protocol_version, pages, default_wait, Default::default()).await
    }

    pub(super) async fn poll_with_trace_registration(
        &self,
        body: Value,
        kind: &'static str,
        protocol_version: &str,
        pages: super::history_pages::HistoryPages,
        default_wait: u64,
        grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<Value> {
        // The poll's admission and replay reads share one budgeted probe
        // connection, so a poll admitted during a stall never takes the
        // connection held polls leave free (Server #1355).
        let mut admission = self.probe_connection().await?;
        // One read of the worker's registration answers every admission
        // check of this request: the draining refusal, the fence, and a
        // workflow poll request's queue and build (Server #1683). Each probe
        // and claim reads it again.
        let registration = self.poll_registration_on(admission.get(), text(&body, "worker_id")?).await?;
        Self::refuse_draining_registration(registration.as_ref(), text(&body, "worker_id")?, text(&body, "task_queue")?)?;
        // Laravel's `nullable|integer|min:0|max:60` bounds a requested wait;
        // the configured default is not capped.
        let timeout = match body.get("timeout_seconds") {
            None | Some(Value::Null) => default_wait,
            Some(value) => super::laravel_validation::integer(value)
                .filter(|t| (0..=60).contains(t))
                .and_then(|t| u64::try_from(t).ok())
                .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_poll_timeout"))?,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
        // A claim stops waiting for its turn shortly after the poll would
        // have answered, so no lease is committed for an answer nobody reads.
        let claim_until = deadline + POLL_CLAIM_MARGIN;
        let requested = super::history_pages::requested_size(&body)?;
        let encoding = if kind == "workflow" {
            super::history_pages::requested(&body)?
        } else {
            None
        };
        let page = pages.poll(requested, encoding);
        // `WorkerPollFence`: the poll belongs to the registration it is
        // admitted under. One that is not fresh is answered at once,
        // uncached, before any replay.
        let fence = match super::worker_poll_fence::admit_registration::<DB>(registration.as_ref(), text(&body, "task_queue")?, self.worker_stale_after_seconds)? {
            super::worker_poll_fence::PollAdmission::Stale => return Ok(super::worker_poll_fence::stale_answer()),
            super::worker_poll_fence::PollAdmission::Fenced(fence) => Some(fence),
            super::worker_poll_fence::PollAdmission::Unregistered => None,
        };
        // Server #1598: a strict registration is refused here, before any
        // replay, unless this poll may serve it without binary Avro.
        if kind == "activity" && let Some(fence) = fence.as_ref() {
            super::avro_json_strict::admit_poll(fence, &body, grants.strict)?;
        }
        if kind == "activity" && body["poll_request_id"].is_string()
            && let Some(fence) = fence.as_ref()
            && let Some(task) = self.replay_activity_poll_read_only_on(admission.get(), &body, fence, true).await?
        {
            return Ok(activity_server_time(kind, json!({"task":task,"poll_status":"leased","server_capabilities":capabilities_slot()})));
        }
        // A workflow poll's request ID replays its last deliverable answer,
        // after the registration checks that come first in PHP.
        let poll_request = match (kind, super::workflow_poll_requests::request_id(&body)) {
            ("workflow", Some(id)) => {
                let worker_id = text(&body, "worker_id")?;
                let queue = text(&body, "task_queue")?;
                let row = registration.as_ref().ok_or_else(|| refuse(StatusCode::CONFLICT, "worker_not_registered"))?;
                if DB::string(row, "task_queue")? != queue {
                    return Err(refuse(StatusCode::CONFLICT, "task_queue_mismatch"));
                }
                Some(self.workflow_poll_request_for(Some(row), worker_id, queue, id,
                    body.get("poll_request_id").and_then(Value::as_str), default_wait, &["workflow"])?)
            }
            _ => None,
        };
        if let (Some(request), Some(fence)) = (poll_request.as_ref(), fence.as_ref())
            && let Some(answer) = self.replay_workflow_poll_read_only_on(admission.get(), request, text(&body, "worker_id")?, text(&body, "task_queue")?, fence).await?
        {
            return replayed_poll(answer, encoding);
        }
        let mut cross_kind = if timeout > 0 {
            self.poll_wake_snapshot(admission.get(), &body, kind).await?
        } else {
            None
        };
        admission.finish().await;
        // Both waiting and immediate activity polls can prove their first
        // probe empty when there is no receipt maintenance to perform.
        let can_probe_activity_first = kind == "activity"
            && (body.get("poll_request_id").is_none() || text(&body, "poll_request_id").is_ok());
        let mut first = true;
        let mut pace = super::poll_readiness::ReadPace::new();
        let worker_id = text(&body, "worker_id")?;
        let mut wait_slot = None;
        let check_storage_admission = || -> Result<()> {
            let pressure = self.storage_admission.snapshot();
            if pressure.accepts_new_work() {
                return Ok(());
            }
            let mut response = super::storage_admission::refusal(&pressure, super::storage_admission::Admission::Poll,
                body.get("poll_request_id").and_then(Value::as_str));
            response.as_object_mut().expect("refusal object").remove("request_admitted");
            Err(super::RuntimeError::Protocol { status: StatusCode::SERVICE_UNAVAILABLE, response })
        };
        loop {
            // Each probe's database work takes a probe permit, so polls
            // leave the reserved connections free (Server #982).
            let probe = self.poll_capacity.probe().await;
            // Refuse new work before probing under storage pressure (Server #951).
            check_storage_admission()?;
            // Register the notification before probing.
            let wake = self.wake.notified();
            let first_probe = std::mem::take(&mut first);
            let first_activity_fence = fence.as_ref().filter(|_| first_probe && can_probe_activity_first
                && !self.poll_sweeps.is_due(super::poll_sweeps::Kind::Receipts, self.poll_sweep_config.interval));
            let (current, mut claimed) = match (&poll_request, first_activity_fence) {
                (Some(request), _) if first_probe => {
                    match self.replay_or_claim(&body, kind, protocol_version, page, request, fence.as_ref(), claim_until, grants).await? {
                        FirstProbe::Replayed(answer) => return replayed_poll(answer, encoding),
                        FirstProbe::Claimed(claimed) => (true, claimed),
                    }
                }
                (None, Some(fence)) => {
                    let (current, ready) = self.first_activity_readiness(&body, fence, worker_id).await?;
                    check_storage_admission()?;
                    let claimed = if !current {
                        Err(super::worker_poll_fence::stale_claim())
                    } else if ready || self.poll_sweeps.is_due(super::poll_sweeps::Kind::Receipts, self.poll_sweep_config.interval) {
                        self.claim(&body, kind, protocol_version, page, None, Some(fence), claim_until, grants).await
                    } else {
                        Ok(None)
                    };
                    (current, claimed)
                }
                _ => {
                    // The probe's lock-free reads share one connection, back
                    // in the pool before the probe claims (Server #1204).
                    // A later probe that cannot get a read slot by the
                    // poll's deadline answers as at its deadline (#1355).
                    let mut reads = None;
                    let mut checked = None;
                    let current = match &fence {
                        Some(fence) => {
                            #[cfg(all(test, debug_assertions))]
                            if !first_probe && let Some(request) = &poll_request {
                                super::poll_pauses::stop_at(&request.id, super::poll_pauses::PollPoint::WorkflowReadSlot).await;
                            }
                            let Some(connection) = self.probe_reads(first_probe, deadline).await? else {
                                return self.no_task_answer(&body, poll_request.as_ref(), "empty", encoding).await
                                    .map(|answer| activity_server_time(kind, answer));
                            };
                            let reads = reads.insert(connection);
                            let (holds, row) = self.worker_poll_fence_check(reads.get(), fence, worker_id).await?;
                            checked = row;
                            holds
                        }
                        None => true,
                    };
                    let ready = if current && !first_probe {
                        if reads.is_none() {
                            let Some(connection) = self.probe_connection_by(deadline).await? else {
                                return self.no_task_answer(&body, poll_request.as_ref(), "empty", encoding).await
                                    .map(|answer| activity_server_time(kind, answer));
                            };
                            reads = Some(connection);
                        }
                        let reads = reads.as_mut().expect("the probe connection");
                        self.task_poll_ready(reads.get(), &body, kind, poll_request.as_ref(), checked.as_ref()).await?
                    } else {
                        false
                    };
                    if let Some(reads) = reads {
                        reads.finish().await;
                        if current && !first_probe {
                            // This wait can span the rest of the poll. Read fresh
                            // admission before claiming or recovering a lease.
                            check_storage_admission()?;
                        }
                    }
                    let claimed = if !current {
                        Err(super::worker_poll_fence::stale_claim())
                    } else if first_probe || ready {
                        self.claim(&body, kind, protocol_version, page, poll_request.as_ref(), fence.as_ref(), claim_until, grants).await
                    } else {
                        Ok(None)
                    };
                    (current, claimed)
                }
            };
            // As `WorkflowTaskPoller::nextTask`: a workflow probe that claimed
            // nothing recovers the queue's abandoned leases, and claims again
            // when it recovered one.
            if current
                && kind == "workflow"
                && matches!(claimed, Ok(None))
                && self.recover_abandoned_workflow_leases(text(&body, "task_queue")?).await?
            {
                claimed = self.claim(&body, kind, protocol_version, page, poll_request.as_ref(), fence.as_ref(), claim_until, grants).await;
            }
            let claimed = match claimed {
                // A fenced poll records stale_worker_registration like any
                // other no-task answer: a live lease a duplicate committed
                // under the same request ID replays instead.
                Err(error) if super::worker_poll_fence::is_stale_claim(&error) => {
                    return self.no_task_answer(&body, poll_request.as_ref(), super::worker_refusals::STALE, encoding).await;
                }
                other => other?,
            };
            if let Some(mut task) = claimed {
                // Compressed after the claim commits; a replayed receipt keeps
                // the plain events and takes this request's encoding.
                super::history_pages::compress(&mut task, encoding)?;
                let mut answer = leased_answer(task);
                answer["server_capabilities"] = capabilities_slot();
                return Ok(activity_server_time(kind, answer));
            }
            if tokio::time::Instant::now() >= deadline {
                return self.no_task_answer(&body, poll_request.as_ref(), "empty", encoding).await
                    .map(|answer| activity_server_time(kind, answer));
            }
            let changed = if cross_kind.is_some() {
                let Some(mut reads) = self.probe_connection_by(deadline).await? else {
                    return self.no_task_answer(&body, poll_request.as_ref(), "empty", encoding).await
                        .map(|answer| activity_server_time(kind, answer));
                };
                let changed = self.poll_queue_changed(reads.get(), &body, kind, &mut cross_kind).await;
                reads.finish().await;
                changed?
            } else {
                false
            };
            if changed && tokio::time::Instant::now() < deadline {
                return self.no_task_answer(&body, poll_request.as_ref(), "task_queue_changed", encoding).await
                    .map(|answer| activity_server_time(kind, answer));
            }
            // `LongPoller::until`: only a poll that would wait takes a wait
            // slot, and answers 429 when none is free (Server #982).
            let task_kind = if kind == "workflow" { "workflow_task" } else { "activity_task" };
            self.poll_capacity.hold(&mut wait_slot, super::poll_capacity::Pool::Worker,
                &self.namespace, text(&body, "task_queue")?, task_kind)?;
            drop(probe);
            #[cfg(debug_assertions)]
            if let Some(id) = poll_pause_id(kind, &body, poll_request.as_ref()) {
                super::poll_pauses::stop_at(id, super::poll_pauses::PollPoint::Waiting).await;
            }
            pace.wait(wake, deadline).await;
        }
    }

    /// A poll's answer when it leased nothing. Under a request ID, a
    /// duplicate's lease committed after this poll's last probe replays
    /// instead, as a retry with that ID would see it.
    async fn no_task_answer(
        &self,
        body: &Value,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
        poll_status: &str,
        encoding: Option<&'static str>,
    ) -> Result<Value> {
        if let Some(request) = poll_request
            && let Some(lease) = self.remember_empty_workflow_poll(request, body, poll_status).await?
        {
            return replayed_poll(lease, encoding);
        }
        Ok(json!({"task": null, "poll_status": poll_status, "server_capabilities": capabilities_slot()}))
    }

    /// A duplicate may lease between separate receipt and task reads. Check
    /// both in one snapshot before returning an immediate empty answer.
    async fn first_activity_readiness(
        &self,
        body: &Value,
        fence: &super::worker_poll_fence::WorkerPollFence,
        worker_id: &str,
    ) -> Result<(bool, bool)> {
        let mut connection = self.probe_connection().await?;
        let mut read = DB::begin_repeatable_read_on(connection.get()).await?;
        let (current, checked) = self.worker_poll_fence_check(&mut read, fence, worker_id).await?;
        let ready = current && self.task_poll_ready(&mut read, body, "activity", None, checked.as_ref()).await?;
        read.commit().await?;
        connection.finish().await;
        Ok((current, ready))
    }

    /// Whether a workflow or activity poll should claim.
    async fn task_poll_ready(
        &self,
        connection: &mut DB::Connection,
        body: &Value,
        kind: &str,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
        checked: Option<&DB::Row>,
    ) -> Result<bool> {
        let worker_id = text(body, "worker_id")?;
        let queue = text(body, "task_queue")?;
        // The claim refuses a removed or moved registration. The probe's
        // fence check just read this row on the same connection; reuse it
        // rather than reading it again (Server #1683).
        let read;
        let registration = match checked {
            Some(row) => Some(row),
            None => {
                read = Self::query(
                    "SELECT task_queue,build_id FROM workflow_worker_registrations WHERE worker_id=$1 AND namespace=$2",
                )
                .bind(worker_id)
                .bind(self.namespace.as_ref())
                .fetch_optional(&mut *connection)
                .await?;
                read.as_ref()
            }
        };
        let build = match registration {
            Some(row) if DB::string(row, "task_queue")? == queue => worker_build::<DB>(row)?,
            _ => return Ok(true),
        };
        // A concurrent poll with the same request ID may have answered
        // already; the claim replays that answer.
        if let Some(request) = poll_request
            && self.workflow_poll_answered(&mut *connection, &request.keys).await?
        {
            return Ok(true);
        }
        if kind != "workflow"
            && let Some(request_id) = body.get("poll_request_id").and_then(Value::as_str)
            && Self::query("SELECT task_id FROM dw_poll_receipts WHERE worker_id=$1 AND kind=$2 AND request_id=$3 AND namespace=$4")
                .bind(worker_id).bind(kind).bind(request_id).bind(self.namespace.as_ref())
                .fetch_optional(&mut *connection).await?.is_some()
        {
            return Ok(true);
        }
        #[cfg(all(test, debug_assertions))]
        if kind == "activity" && let Some(request_id) = body["poll_request_id"].as_str() {
            super::poll_pauses::stop_at(request_id, super::poll_pauses::PollPoint::ActivityReceiptRead).await;
        }
        // A paused queue has nothing to claim until it resumes (Server #577).
        if kind == "activity" && Self::activity_dispatch_paused(&mut *connection, self.namespace.as_ref(), queue).await? {
            return Ok(false);
        }
        let at = now();
        Ok(self.task_candidate_query(queue, kind, build.as_deref(), at, at, true)
            .fetch_optional(&mut *connection)
            .await?
            .is_some())
    }

    /// Server #1282: whether another workflow task of the run holds a live
    /// lease. Both tasks would replay the same history and author the same
    /// next commands, so the run's other workflow tasks stay ready until that
    /// lease completes or expires. Update tasks keep their own authority and
    /// neither wait for nor hold back the run's other tasks. A lease without
    /// an expiry never fences, so it cannot strand the run's later work.
    /// Every candidate query applies the same fence in SQL (`NOT EXISTS`), so
    /// a fenced task is never claimed, offered or reported ready, and never
    /// fills a candidate page ahead of other runs' work. This check covers the
    /// scoped claim, which selects one task by id.
    pub(super) async fn same_run_lease_held<'e, E>(executor: E, run_id: &str, task_id: &str, at: DateTime<Utc>) -> Result<bool>
    where
        E: Executor<'e, Database = DB>,
    {
        let leases = Self::query("SELECT lease_expires_at,payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='leased' AND id<>$2")
            .bind(run_id).bind(task_id).fetch_all(executor).await?;
        for lease in &leases {
            if DB::optional_instant(lease, "lease_expires_at")?.is_some_and(|expires| expires > at)
                && !update_task(&DB::document_row(lease, "payload")?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn task_candidate_query(
        &self, queue: &str, kind: &str, build: Option<&str>, lease_at: DateTime<Utc>, ready_at: DateTime<Utc>, first: bool,
    ) -> sqlx::query::Query<'static, DB, DB::Arguments> {
        let mut query = Self::query(if first { DB::FIRST_TASK_CANDIDATES_SQL } else { DB::TASK_CANDIDATES_SQL });
        // MySQL's positional protocol needs the same values for both ranges.
        for _ in 0..DB::TASK_CANDIDATE_BIND_SETS {
            query = query.bind(self.namespace.as_ref()).bind(queue).bind(kind)
                .bind(DB::bind_time(lease_at)).bind(DB::bind_time(ready_at)).bind(build).bind(DB::bind_time(lease_at));
        }
        query
    }

    /// Published PHP's poll order (`claimReadyTask`): its bridge returns the
    /// candidates of supported workflow types a batch at a time, and the
    /// poll tries each batch in `TaskFairnessScheduler` order. Native keeps
    /// the same batches and order. An activity's type is read with its
    /// execution, so its batches keep every candidate.
    fn fairness_batches(candidates: Vec<DB::Row>, kind: &str, types: &Value) -> Result<Vec<DB::Row>> {
        let mut eligible = Vec::with_capacity(candidates.len());
        for task in candidates {
            if kind == "workflow" {
                let workflow_type = DB::string(&task, "workflow_type")?;
                if !types.as_array().is_some_and(|list| list.iter().any(|v| v.as_str() == Some(workflow_type.as_str()))) {
                    continue;
                }
            }
            eligible.push(task);
        }
        let mut ordered = Vec::with_capacity(eligible.len());
        let mut remaining = eligible.into_iter();
        loop {
            let batch: Vec<DB::Row> = remaining.by_ref().take(super::priority_fairness::FAIRNESS_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            let keys = batch.iter()
                .map(|task| Ok((DB::optional_number(task, "priority")?, DB::optional_string(task, "fairness_key")?, DB::optional_number(task, "fairness_weight")?)))
                .collect::<Result<Vec<_>>>()?;
            let mut slots: Vec<Option<DB::Row>> = batch.into_iter().map(Some).collect();
            for index in super::priority_fairness::fairness_order(&keys) {
                ordered.extend(slots[index].take());
            }
        }
        Ok(ordered)
    }

    #[allow(clippy::too_many_arguments)]
    async fn claim(
        &self,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        until: tokio::time::Instant,
        grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<Option<Value>> {
        // A held poll's claim is a budgeted background transition (Server
        // #1355): it never holds the connection held polls leave free.
        let (queued, mut connection) = self.queue_budgeted_transition(Some(until)).await?;
        let claimed = self.claim_on(connection.get(), queued, body, kind, protocol_version, page, poll_request, fence, grants).await;
        connection.finish().await;
        claimed
    }

    #[allow(clippy::too_many_arguments)]
    async fn claim_on(
        &self,
        connection: &mut DB::Connection,
        queued: TransitionPermit,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<Option<Value>> {
        let mut tx = self.begin_on(connection, queued).await?;
        #[cfg(debug_assertions)]
        if let Some(id) = poll_pause_id(kind, body, poll_request) {
            super::poll_pauses::stop_at(id, super::poll_pauses::PollPoint::Claiming).await;
        }
        let registration = match fence {
            Some(fence) => Some(self.fenced_claim_registration(&mut tx,fence,text(body,"worker_id")?).await?
                .ok_or_else(super::worker_poll_fence::stale_claim)?),
            None => None,
        };
        tx.activity_delivery_admission = kind == "activity" && registration.is_some();
        tx.trace_grant = super::observability_context::granting_incarnation_digest(fence, grants.trace_registration);
        tx.strict = grants.strict;
        let claimed = self.claim_with_registration(&mut tx, body, kind, protocol_version, page, poll_request, registration).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    /// One first workflow probe: replay and claim while holding the same
    /// transition lock. A refused claim rolls back to the already-validated
    /// binding, retaining the old refusal and committed binding behavior.
    #[allow(clippy::too_many_arguments)]
    async fn replay_or_claim(
        &self,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        request: &super::workflow_poll_requests::WorkflowPollRequest,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        until: tokio::time::Instant,
        grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<FirstProbe> {
        // A budgeted background transition, as `claim` is (Server #1355).
        let (queued, mut connection) = self.queue_budgeted_transition(Some(until)).await?;
        let probed = self.replay_or_claim_on(connection.get(), queued, body, kind, protocol_version, page, request, fence, grants).await;
        connection.finish().await;
        probed
    }

    #[allow(clippy::too_many_arguments)]
    async fn replay_or_claim_on(
        &self,
        connection: &mut DB::Connection,
        queued: TransitionPermit,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        request: &super::workflow_poll_requests::WorkflowPollRequest,
        fence: Option<&super::worker_poll_fence::WorkerPollFence>,
        grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<FirstProbe> {
        let worker_id = text(body, "worker_id")?;
        let queue = text(body, "task_queue")?;
        let mut tx = self.begin_on(connection, queued).await?;
        if let Some(answer) = self.replay_workflow_poll_in(&mut tx, request, worker_id, queue).await? {
            tx.commit().await?;
            return Ok(FirstProbe::Replayed(answer));
        }
        let registration = if let Some(fence) = fence {
            let Some(row) = self.fenced_claim_registration(&mut tx,fence,worker_id).await? else {
                tx.commit().await?;
                return Ok(FirstProbe::Claimed(Err(super::worker_poll_fence::stale_claim())));
            };
            Some(row)
        } else { None };
        tx.trace_grant = super::observability_context::granting_incarnation_digest(fence, grants.trace_registration);
        tx.strict = grants.strict;
        let saved = tx.poll_savepoint().await?;
        let claimed = match self.claim_with_registration(&mut tx, body, kind, protocol_version, page, Some(request), registration).await {
            Ok(claimed) => {
                tx.release_poll_claim().await?;
                Ok(claimed)
            }
            Err(error) => {
                tx.rollback_poll_claim(saved).await?;
                Err(error)
            }
        };
        tx.commit().await?;
        Ok(FirstProbe::Claimed(claimed))
    }

    /// One claim inside the caller's transaction, which commits it: a
    /// multiplexed probe claims, turns the queue's cursor and records the
    /// poll request's answer as one unit.
    pub(super) async fn claim_in(
        &self,
        tx: &mut super::transaction::Transaction<'_, DB>,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
    ) -> Result<Option<Value>> {
        self.claim_with_registration(tx,body,kind,protocol_version,page,poll_request,None).await
    }

    fn check_targeted_replay(target: Option<&ClaimTarget>, kind: &str, task: &Value) -> Result<()> {
        let Some((target, observed)) = target.and_then(|target| {
            target.observed_attempt.map(|observed| (target, observed))
        }) else {
            return Ok(());
        };
        let attempt_field = if kind == "workflow" { "workflow_task_attempt" } else { "attempt_number" };
        if task["task_kind"] != "update_validation"
            && task["task_id"].as_str() == Some(target.task_id.as_str())
            && observed.checked_add(1).is_some_and(|attempt| task[attempt_field].as_i64() == Some(attempt))
        {
            return Ok(());
        }
        Err(refuse(StatusCode::CONFLICT, "task_offer_receipt_conflict"))
    }

    pub(super) async fn condition_resolution_clock_supported(
        connection: &mut DB::Connection,
        worker: &DB::Row,
        run_id: &str,
    ) -> Result<bool> {
        let capabilities = DB::optional_document_row(worker, "capabilities")?;
        let clock = capabilities.as_ref().is_some_and(super::condition_resolution_clock::enabled);
        Self::condition_history_supported(connection, run_id, true, clock).await
    }

    /// Whether replay requires the resolution-clock capability. A recorded
    /// value requires it even when the worker must treat the value as invalid.
    pub(super) async fn condition_resolution_clock_required(
        connection: &mut DB::Connection,
        run_id: &str,
    ) -> Result<bool> {
        Ok(!Self::condition_history_supported(connection, run_id, true, false).await?)
    }

    async fn condition_history_supported(
        connection: &mut DB::Connection,
        run_id: &str,
        ordered: bool,
        clock: bool,
    ) -> Result<bool> {
        if ordered && clock {
            return Ok(true);
        }
        Ok(Self::query(DB::UNSUPPORTED_CONDITION_HISTORY)
            .bind(run_id)
            .bind(i64::from(ordered))
            .bind(i64::from(clock))
            .fetch_optional(connection)
            .await?
            .is_none())
    }

    pub(super) async fn workflow_history_supported(
        connection: &mut DB::Connection, worker: &DB::Row, run_id: &str,
    ) -> Result<bool> {
        let flags = DB::optional_document_row(worker, "capabilities")?;
        let supports = |flag: &str| flags.as_ref().and_then(Value::as_array)
            .is_some_and(|flags| flags.iter().any(|value| value == flag));
        if !supports("memo_upserts") {
            let memo_history = Self::scalar("SELECT COUNT(*) FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='MemoUpserted'")
                .bind(run_id).fetch_one(&mut *connection).await?;
            if memo_history > 0 {
                return Ok(false);
            }
        }
        if !supports(super::search_attribute_upserts::CAPABILITY) {
            let typed_history = Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type='SearchAttributesUpserted' ORDER BY sequence LIMIT 1001")
                .bind(run_id).fetch_all(&mut *connection).await?;
            let mut typed = false;
            for event in &typed_history {
                typed |= DB::document_row(event, "payload")?.get("attribute_types").is_some();
            }
            if typed {
                return Ok(false);
            }
        }
        // Check both condition policies in one history scan. An embedded
        // import can carry a recorded clock without a marked opening.
        if !Self::condition_history_supported(
            &mut *connection,
            run_id,
            supports(super::wait_timeouts::CONDITION_INPUT_ORDER_FIELD),
            supports(super::condition_resolution_clock::CLOCK),
        ).await? {
            return Ok(false);
        }
        // .github#232: and every explicit group policy the run recorded.
        Self::group_policies_supported(connection, worker, run_id).await
    }

    fn execution_offer_digest(
        task: &DB::Row, run: &DB::Row, payload: &Value, eligibility: &TaskEligibility<DB::Row>,
        timeout_cleanup: Option<(&'static str, DateTime<Utc>, DateTime<Utc>)>,
    ) -> Result<[u8; 32]> {
        let activity = eligibility.activity.as_ref().map(|row| -> Result<Value> {
            Ok(json!([
                DB::string(row, "id")?, DB::string(row, "status")?, DB::number(row, "attempt_count")?,
                DB::optional_string(row, "current_attempt_id")?, DB::optional_string(row, "connection")?,
                DB::optional_instant(row, "schedule_deadline_at")?, DB::optional_instant(row, "close_deadline_at")?,
                DB::optional_instant(row, "schedule_to_close_deadline_at")?, DB::optional_instant(row, "heartbeat_deadline_at")?,
                DB::optional_document_row(row, "activity_options")?
            ]))
        }).transpose()?;
        super::task_offer_seal::authority_digest("execution_eligibility", &(
            (
                DB::string(task, "id")?, DB::string(task, "task_type")?, DB::string(task, "status")?,
                DB::number(task, "attempt_count")?, DB::optional_string(task, "compatibility")?,
                DB::optional_instant(task, "available_at")?, DB::optional_string(task, "lease_owner")?,
                DB::optional_instant(task, "lease_expires_at")?, payload,
            ),
            (
                DB::string(run, "id")?, DB::string(run, "status")?, DB::optional_string(run, "compatibility")?,
                DB::number(run, "last_history_sequence")?, DB::number(run, "message_cursor_position")?,
                DB::optional_instant(run, "execution_deadline_at")?, DB::optional_instant(run, "run_deadline_at")?,
                DB::optional_string(run, "sticky_worker_id")?, DB::optional_instant(run, "sticky_until")?,
            ),
            &eligibility.cancellation, &eligibility.definition, &eligibility.type_name, &eligibility.activity_queue, activity,
            timeout_cleanup,
        ))
    }

    /// Observe a workflow or activity candidate from one read-only snapshot.
    /// The observed attempt is checked again under the acceptance transition.
    pub(super) async fn peek_execution_offer(
        &self, worker_id: &str, queue: &str, kind: &'static str, protocol_version: &str,
        fence: &super::worker_poll_fence::WorkerPollFence,
    ) -> Result<Option<ClaimTarget>> {
        let type_field = match kind {
            "workflow" => "supported_workflow_types",
            "activity" => "supported_activity_types",
            _ => return Err(refuse(StatusCode::BAD_REQUEST, "invalid_task_offer_kind")),
        };
        let mut read = self.begin_repeatable_read().await?;
        let worker = self.fenced_claim_registration(&mut read, fence, worker_id).await?
            .ok_or_else(super::worker_poll_fence::stale_claim)?;
        if DB::string(&worker, "task_queue")? != queue {
            return Err(refuse(StatusCode::CONFLICT, "task_queue_mismatch"));
        }
        if kind == "activity" && Self::activity_dispatch_paused(&mut *read, self.namespace.as_ref(), queue).await? {
            read.commit().await?;
            return Ok(None);
        }
        let types = DB::document_row(&worker, type_field)?;
        let build = worker_build::<DB>(&worker)?;
        let at = now();
        let rows = self.task_candidate_query(queue, kind, build.as_deref(), at, at, false)
            .fetch_all(&mut *read).await?;
        for task in Self::fairness_batches(rows, kind, &types)? {
            let task_id = DB::string(&task, "id")?;
            let run_id = DB::string(&task, "workflow_run_id")?;
            if kind == "workflow" && !Self::workflow_history_supported(&mut *read, &worker, &run_id).await? {
                continue;
            }
            let run = Self::query("SELECT * FROM workflow_runs WHERE id=$1").bind(&run_id).fetch_one(&mut *read).await?;
            let payload = DB::document_row(&task, "payload")?;
            let Some(eligibility) = self.task_eligibility(&mut *read, &task, &payload, &run, &worker, &types, kind, queue, protocol_version, false).await?
            else { continue; };
            if let Some(session) = eligibility.session.as_ref() {
                let connection = match eligibility.activity.as_ref() {
                    Some(activity) => DB::optional_string(activity, "connection")?,
                    None => None,
                };
                if !self.session_activity_offerable(
                    &mut read, &worker, session, &eligibility.activity_queue, connection.as_deref(), &task_id,
                ).await? {
                    continue;
                }
            }
            let observed_attempt = DB::number(&task, "attempt_count")?;
            if observed_attempt.checked_add(1).is_none() {
                continue;
            }
            let timeout = if kind == "workflow" {
                Self::timeout_cleanup_due(&mut read, &run, at).await?
            } else {
                None
            };
            let eligibility_digest = Some(Self::execution_offer_digest(&task, &run, &payload, &eligibility, timeout)?);
            read.commit().await?;
            return Ok(Some(ClaimTarget { task_id, kind, observed_attempt: Some(observed_attempt), eligibility_digest }));
        }
        read.commit().await?;
        Ok(None)
    }

    /// Read the worker and execution conditions for a candidate. Timeout
    /// cleanup, session admission and lease effects belong to the caller.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn task_eligibility(
        &self,
        connection: &mut DB::Connection,
        task: &DB::Row,
        task_payload: &Value,
        run: &DB::Row,
        worker: &DB::Row,
        types: &Value,
        kind: &str,
        queue: &str,
        protocol_version: &str,
        activation_free: bool,
    ) -> Result<Option<TaskEligibility<DB::Row>>> {
        let run_id = DB::string(task, "workflow_run_id")?;
        // A closed run offers only an activity that keeps its abandon
        // authority, checked below. Its claim takes an ordinary activity
        // lease, past the closed request's cleanup deadline.
        let open = matches!(DB::string(run, "status")?.as_str(), "pending" | "running" | "waiting");
        if !open && kind != "activity" {
            return Ok(None);
        }
        // Server #1683: the census already answered the local policy probe,
        // and read the start payload that definition routing needs.
        let mut local_policies_censused = false;
        let mut censused_started = None;
        if kind == "workflow" {
            use super::workflow_turns;

            let negotiates = self.workflow_turn_mode.negotiates();
            if negotiates && DB::number(worker, "max_concurrent_workflow_tasks")? == 0 {
                return Ok(None);
            }
            let manifest = if negotiates && protocol_version.trim() == workflow_turns::PROTOCOL_VERSION {
                DB::optional_document_row(worker, "capability_manifest")?.unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let capabilities = DB::optional_document_row(worker, "capabilities")?;
            let last_sequence = DB::number(run, "last_history_sequence")?;
            // Server #1683: the probes below that this worker and task need,
            // decided without a read. Two or more are answered by one census
            // statement in this transaction instead of one round trip each.
            let needed = [
                negotiates && !workflow_turns::supported(&manifest),
                !workflow_turns::child_inputs_supported(&manifest)
                    && task_payload.get(workflow_turns::CHILD_RESUME_EVENT).is_none(),
                self.workflow_turn_mode.records() && !workflow_turns::outcome_inputs_supported(&manifest),
                !workflow_turns::group_inputs_supported(&manifest) && !workflow_turns::has_group_wake_inputs(task_payload),
                !super::failure_causes::declares_reader(&capabilities),
                self.workflow_turn_mode.reads_sdk_behavior_flags() && !activation_free,
                negotiates,
                negotiates,
                !super::prepared_local_attempts::serves_local_policies(
                    capabilities.as_ref().unwrap_or(&Value::Null), protocol_version),
            ].into_iter().filter(|needed| *needed).count();
            let census = if needed >= 2 {
                let (census, started) = Self::replay_census(connection, &run_id, last_sequence).await?;
                censused_started = Some(started);
                Some(census)
            } else {
                None
            };
            let answer = |probe: fn(&super::replay_census::ReplayCensus) -> bool| census.as_ref().map(probe);
            local_policies_censused = census.is_some();
            use super::replay_census::censused;
            if negotiates
                && !workflow_turns::supported(&manifest)
                && censused(answer(|census| census.turn_tracking), async {
                    Ok(Self::query(DB::WORKFLOW_TURN_TRACKING_SQL)
                        .bind(&run_id).bind(&run_id).fetch_optional(&mut *connection).await?.is_some())
                }).await?
            {
                return Ok(None);
            }
            if !workflow_turns::child_inputs_supported(&manifest)
                && (task_payload.get(workflow_turns::CHILD_RESUME_EVENT).is_some()
                    || censused(answer(|census| census.child_inputs),
                        Self::has_child_turn_input_through(connection, &run_id, DB::HISTORY_SEQUENCE_MAX)).await?)
            {
                return Ok(None);
            }
            // Server #1906: only a mode that serves turn projections can
            // expose a command outcome input.
            if self.workflow_turn_mode.records()
                && !workflow_turns::outcome_inputs_supported(&manifest)
                && censused(answer(|census| census.outcome_inputs),
                    Self::has_outcome_turn_input_through(connection, &run_id, DB::HISTORY_SEQUENCE_MAX)).await?
            {
                return Ok(None);
            }
            if !workflow_turns::group_inputs_supported(&manifest)
                && (workflow_turns::has_group_wake_inputs(task_payload)
                    || censused(answer(|census| census.group_inputs),
                        Self::requires_group_inputs_through(connection, &run_id, DB::HISTORY_SEQUENCE_MAX)).await?)
            {
                return Ok(None);
            }
            // Server #1477: a retained cause chain goes only to a worker
            // registered as its reader.
            if !super::failure_causes::declares_reader(&capabilities)
                && censused(answer(|census| census.cause_chain),
                    Self::requires_cause_reader_through(connection, &run_id, last_sequence)).await?
            {
                return Ok(None);
            }
            // `activation_free`: the claim's transaction already proved the
            // run has no activation (Server #1683).
            if self.workflow_turn_mode.reads_sdk_behavior_flags()
                && if activation_free {
                    Self::assert_no_activation(connection, &run_id, last_sequence).await?;
                    false
                } else {
                    censused(answer(|census| census.activation),
                        Self::has_sdk_behavior_activation_through(connection, &run_id, last_sequence)).await?
                }
                && (!super::sdk_behavior_flags::reader_supported(&manifest)
                    || !self.flag_reader_may_claim(connection, task_payload, &DB::string(worker, "worker_id")?).await?)
            {
                return Ok(None);
            }
            // With no marker or no open turn, the replay check has nothing
            // to compare and passes, as its own read would.
            if negotiates
                && (!(census.as_ref().is_some_and(|census| !census.patch_markers)
                        || Self::staged_patches_replayable(connection, &run_id, &manifest).await?)
                    || !(census.as_ref().is_some_and(|census| !census.open_turn)
                        || Self::staged_open_turn_replayable(connection, &run_id, &manifest).await?)
                    || !self.staged_patch_claim_allowed(connection, task_payload, &DB::string(worker, "worker_id")?).await?)
            {
                return Ok(None);
            }
            // `WorkflowReplayEligibility::allows`: an authored local
            // cancellation policy needs a worker that serves it. Read below
            // when there is no census.
            if census.as_ref().is_some_and(|census| census.local_policies)
                && !super::prepared_local_attempts::serves_local_policies(
                    capabilities.as_ref().unwrap_or(&Value::Null), protocol_version)
            {
                return Ok(None);
            }
        }
        let cancellation = if open { Self::cancellation_request(run)? } else { None };
        if cancellation.is_some()
            && (DB::optional_instant(run, "cancellation_deadline_at")?
                .is_none_or(|deadline| deadline <= now())
                || kind == "workflow"
                    && (!super::cooperative::supports(
                        &DB::optional_document_row(worker, "capabilities")?
                            .unwrap_or(Value::Null),
                        protocol_version,
                    ) || DB::string(worker, "status")? != "active"
                        || DB::instant(worker, "last_heartbeat_at")?
                            <= now() - chrono::Duration::seconds(60)))
        {
            return Ok(None);
        }
        // `WorkflowReplayEligibility::allows` (Server #1746): a caller whose
        // cancellation request reaches an open sync service call, or was
        // delivered at one, replays only on a worker with the Nexus
        // capability. A capable worker, and a run without a request, read
        // nothing more.
        if cancellation.is_some()
            && kind == "workflow"
            && !super::service_calls::cancellation::supports(
                &DB::optional_document_row(worker, "capabilities")?.unwrap_or(Value::Null),
                protocol_version,
            )
            && Self::nexus_capability_required_for_replay(connection, run).await?
        {
            return Ok(None);
        }
        // `WorkflowReplayEligibility::allows`: an authored local cancellation
        // policy needs a worker that serves it.
        if kind == "workflow"
            && !local_policies_censused
            && !Self::replays_local_policies(connection, &run_id,
                &DB::optional_document_row(worker, "capabilities")?.unwrap_or(Value::Null), protocol_version).await?
        {
            return Ok(None);
        }
        // `matchesRecordedWorkflowDefinition`: a run pinned to its recorded
        // definition goes to a worker that has it, while one is live.
        let definition = if kind == "workflow" {
            let required = DB::optional_string(task, "compatibility")?
                .map(|build| build.trim().to_owned())
                .filter(|build| !build.is_empty());
            let context = Self::definition_context(connection, run, Some(queue), required, censused_started.as_ref()).await?;
            let (allowed, decision) = self.definition_allows(connection, run, worker, &context).await?;
            if !allowed {
                return Ok(None);
            }
            Some((context.recorded, decision))
        } else {
            None
        };
        if kind == "workflow"
            && let Some(update_id) = task_payload["workflow_update_id"].as_str()
        {
            let update = Self::query("SELECT update_name,arguments FROM workflow_updates WHERE id=$1 AND workflow_run_id=$2 AND status='accepted'")
                .bind(update_id).bind(&run_id).fetch_optional(&mut *connection).await?;
            let Some(update) = update else {
                return Ok(None);
            };
            if !Self::update_worker_supported(
                worker,
                &DB::string(task, "workflow_type")?,
                &DB::string(&update, "update_name")?,
                super::updates::protected_update_arguments(&DB::string(&update, "arguments")?),
            )? {
                return Ok(None);
            }
        }
        let activity = if kind == "activity" {
            Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
                .bind(text(task_payload, "activity_execution_id")?)
                .bind(&run_id)
                .fetch_optional(&mut *connection)
                .await?
        } else {
            None
        };
        if let Some(activity) = activity.as_ref() {
            if !matches!(
                DB::string(activity, "status")?.as_str(),
                "pending" | "running"
            ) || super::activity_deadlines::expired_kind::<DB>(activity, now())?.is_some()
            {
                // The timeout sweep owns this original deadline. A claim
                // cannot erase it by starting another attempt.
                return Ok(None);
            }
        }
        if !open {
            let Some(activity) = activity.as_ref() else {
                return Ok(None);
            };
            if !Self::abandoned_activity_allowed(&mut *connection, run, activity).await? {
                return Ok(None);
            }
        }
        let type_name = activity.as_ref().map_or_else(
            || DB::string(task, "workflow_type"),
            |a| DB::string(a, "activity_type"),
        )?;
        if !types
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(&type_name)))
        {
            return Ok(None);
        }
        // `workerCanSatisfySession`: a session-bound activity goes only to
        // a worker on protocol 1.8 or newer that registered worker sessions
        // (Server #1880), on the session's queue, with every requirement
        // among its capabilities.
        let session = match activity.as_ref() {
            Some(activity) => DB::optional_document_row(activity, "activity_options")?
                .and_then(|options| super::worker_sessions::CommandSession::from_snapshot(&options["worker_session"])),
            None => None,
        };
        let activity_queue = match activity.as_ref() {
            Some(activity) => DB::optional_string(activity, "queue")?.unwrap_or_else(|| queue.to_owned()),
            None => queue.to_owned(),
        };
        if let Some(session) = &session {
            let listed = DB::optional_document_row(worker, "capabilities")?;
            let opted_in = super::sticky_execution::registration_supports(listed.as_ref(),
                DB::optional_document_row(worker, "capability_manifest")?.as_ref(), super::worker_sessions::CAPABILITY);
            let capabilities: Vec<String> = listed
                .as_ref()
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            if !session.claimable_by(protocol_version, opted_in, &DB::string(worker, "task_queue")?, &activity_queue, &capabilities) {
                return Ok(None);
            }
        }
        Ok(Some(TaskEligibility { activity, activity_queue, cancellation, definition, session, type_name }))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn claim_with_registration(
        &self,
        tx: &mut super::transaction::Transaction<'_, DB>,
        body: &Value,
        kind: &str,
        protocol_version: &str,
        page: Option<i64>,
        poll_request: Option<&super::workflow_poll_requests::WorkflowPollRequest>,
        registration: Option<Arc<DB::Row>>,
    ) -> Result<Option<Value>> {
        let worker_id = text(body, "worker_id")?;
        let queue = text(body, "task_queue")?;
        if tx.claim_only.as_ref().is_some_and(|target| target.kind != kind) {
            return Ok(None);
        }
        let worker = match registration {
            Some(row) => row,
            None => Self::query(super::worker_poll_fence::FENCE_REGISTRATION)
            .bind(self.namespace.as_ref())
            .bind(worker_id)
            .fetch_optional(&mut **tx)
            .await?
            .map(Arc::new)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "worker_not_registered"))?,
        };
        if DB::string(&worker, "task_queue")? != queue {
            return Err(refuse(StatusCode::CONFLICT, "task_queue_mismatch"));
        }
        // Server #1598: only a strict poll claims for a strict registration,
        // and it skips tasks marked as never deliverable to one.
        let strict = match kind {
            "activity" => super::avro_json_strict::claim_registration(DB::optional_document_row(&worker, "capabilities")?.as_ref(), tx.strict)?,
            // Server #1598 (W3): every workflow claim for a strict
            // registration checks the run's history first, whichever route
            // claims. With the workflow phase off nothing is claimed for it.
            "workflow" => match self.strict_workflow_claim(DB::optional_document_row(&worker, "capabilities")?.as_ref()) {
                Ok(limits) => limits,
                Err(()) => return Ok(None),
            },
            _ => None,
        };
        self.sweep_poll_receipts(tx).await?;
        // A concurrent duplicate may have leased since this poll began: the
        // binding row, locked here, makes it wait for that one's answer. Only
        // a workflow answer replays as a workflow claim; a multiplexed probe
        // replays a validation answer itself before claiming.
        if let Some(request) = poll_request
            && !request.replayed_in(tx)
        {
            let cached = Self::bind_workflow_poll(tx, request).await?;
            if let Some(answer) = self.deliverable_workflow_lease(tx, request, worker_id, queue, cached).await? {
                Self::check_targeted_replay(tx.claim_only.as_ref(), kind, &answer["task"])?;
                if answer["task"]["task_kind"] != "update_validation" {
                    return Ok(Some(answer["task"].clone()));
                }
            }
        }
        // Activity polls keep their receipts; workflow polls use the answer
        // above.
        let request_id = if kind == "workflow" {
            None
        } else {
            body.get("poll_request_id").map(|_| text(body, "poll_request_id")).transpose()?
        };
        if let Some(request_id) = request_id
            && let Some(receipt) = Self::query("SELECT p.*,t.status,t.attempt_count,t.lease_owner,t.lease_expires_at,t.payload AS delivery_task_payload FROM dw_poll_receipts p JOIN workflow_tasks t ON t.id=p.task_id WHERE p.worker_id=$1 AND p.kind=$2 AND p.request_id=$3 AND p.namespace=$4")
                .bind(worker_id).bind(kind).bind(request_id).bind(self.namespace.as_ref()).fetch_optional(&mut **tx).await? {
                let at = now();
                let expired = DB::instant(&receipt, "expires_at")? <= at
                    && (DB::string(&receipt, "status")? != "leased"
                        || DB::optional_instant(&receipt, "lease_expires_at")?.is_some_and(|lease| lease <= at));
                if expired {
                    Self::query("DELETE FROM dw_poll_receipts WHERE worker_id=$1 AND kind=$2 AND request_id=$3 AND namespace=$4")
                        .bind(worker_id).bind(kind).bind(request_id).bind(self.namespace.as_ref())
                        .execute(&mut **tx).await?;
                } else if DB::string(&receipt, "status")? == "leased"
                    && DB::optional_string(&receipt, "lease_owner")?.as_deref() == Some(worker_id)
                    && DB::optional_instant(&receipt, "lease_expires_at")?.is_some_and(|expires| expires > at)
                {
                    let task = DB::document_row(&receipt, "response")?;
                    if !super::activity_deliveries::poll_receipt_matches::<DB>(&receipt, &task, tx.activity_delivery_admission)? {
                        return Err(refuse(StatusCode::CONFLICT, "poll_cached_task_expired"));
                    }
                    Self::check_targeted_replay(tx.claim_only.as_ref(), kind, &task)?;
                    return Ok(Some(task));
                } else {
                    return Err(refuse(StatusCode::CONFLICT, "poll_cached_task_expired"));
                }
        }
        // Server #577: a paused queue leases no activity task. The pause is
        // read under the transition lock, so it holds for every later claim.
        if kind == "activity" && Self::activity_dispatch_paused(&mut **tx, self.namespace.as_ref(), queue).await? {
            return Ok(None);
        }
        let types: Value = DB::document_row(
            &worker,
            if kind == "workflow" {
                "supported_workflow_types"
            } else {
                "supported_activity_types"
            },
        )?;
        let build = worker_build::<DB>(&worker)?;
        let lease_at = now();
        let ready_at = now();
        // Scoped claims select one row under the transition lock. An observed
        // workflow lease can be recovered under the usual expired-lease rule.
        // A carried continuation can only take its ready resumed task.
        let first = match tx.claim_only.clone() {
            Some(target) => {
                let candidate = Self::query("SELECT t.*,r.workflow_type FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1 AND t.namespace=$2 AND t.queue=$3 AND t.task_type=$4 AND (t.status='ready' OR (t.status='leased' AND t.task_type='workflow' AND t.lease_expires_at<=$5)) AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) AND (t.available_at IS NULL OR t.available_at<=$6) AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$7)")
                    .bind(&target.task_id).bind(self.namespace.as_ref()).bind(queue).bind(kind)
                    .bind(DB::optional_time(target.observed_attempt.map(|_| lease_at)))
                    .bind(DB::bind_time(ready_at)).bind(build.as_deref()).fetch_optional(&mut **tx).await?;
                match candidate {
                    Some(task) => {
                        if let Some(attempt) = target.observed_attempt
                            && DB::number(&task, "attempt_count")? != attempt
                        {
                            return Ok(None);
                        }
                        vec![task]
                    }
                    None => Vec::new(),
                }
            }
            None => self.task_candidate_query(queue, kind, build.as_deref(), lease_at, ready_at, true)
                .fetch_all(&mut **tx).await?,
        };
        let first_is_full = tx.claim_only.is_none() && first.len() == super::priority_fairness::FAIRNESS_BATCH;
        let mut candidates = Self::fairness_batches(first, kind, &types)?;
        // Unsupported workflow types are removed before fairness batching.
        // A short eligible prefix cannot decide the first complete batch.
        let mut full_read = first_is_full && candidates.len() < super::priority_fairness::FAIRNESS_BATCH;
        if full_read {
            let full = self.task_candidate_query(queue, kind, build.as_deref(), lease_at, ready_at, false)
                .fetch_all(&mut **tx).await?;
            candidates = Self::fairness_batches(full, kind, &types)?;
        }
        let mut candidates = candidates.into_iter();
        let mut tried = std::collections::HashSet::new();
        loop {
            let task = match candidates.next() {
                Some(task) => task,
                None if first_is_full && !full_read => {
                    full_read = true;
                    let full = self.task_candidate_query(queue, kind, build.as_deref(), lease_at, ready_at, false)
                        .fetch_all(&mut **tx).await?;
                    // Reorder the original full page before dropping tried IDs,
                    // so later fairness batches retain their original boundaries.
                    let mut remaining = Vec::new();
                    for task in Self::fairness_batches(full, kind, &types)? {
                        if !tried.contains(&DB::string(&task, "id")?) { remaining.push(task); }
                    }
                    candidates = remaining.into_iter();
                    continue;
                }
                None => break,
            };
            tried.insert(DB::string(&task, "id")?);
            // Unsupported stored timestamp shapes fail before leasing work.
            // Takeover preflight must validate all records, including rows
            // that are not eligible for this poll's queue/type/deadline.
            DB::optional_instant(&task, "available_at")?;
            DB::optional_instant(&task, "lease_expires_at")?;
            let run_id = DB::string(&task, "workflow_run_id")?;
            let mut task_payload = DB::document_row(&task, "payload")?;
            if strict.is_some_and(|limits| super::avro_json_strict::skips(&task_payload, limits)) {
                continue;
            }
            // Server #1282: one live workflow task lease per run, under the
            // transition lock every node shares. Candidate pages are fenced in
            // SQL. A scoped claim selects its task by id, so it checks here.
            if kind == "workflow" && tx.claim_only.is_some() && !update_task(&task_payload)
                && Self::same_run_lease_held(&mut **tx, &run_id, &DB::string(&task, "id")?, lease_at).await?
            {
                continue;
            }
            // Server #1811: an update waits for the run's pending workflow
            // task, so its claim never ends at a resolved wait that no task
            // has consumed. An update task that writes the open logical turn
            // is exempt: the pending task cannot claim until that turn closes,
            // and its failure closes the turn (`fail_workflow_task`).
            if kind == "workflow" && update_task(&task_payload)
                && Self::update_waits_behind_wake(&mut **tx, &run_id, &DB::string(&task, "id")?).await?
                && !(self.workflow_turn_mode.records()
                    && Self::writes_open_turn(&mut **tx, &run_id, &DB::string(&task, "id")?).await?)
            {
                // Its worker lost the lease, or an earlier Server left it.
                Self::retire_held_updates(tx, &run_id).await?;
                continue;
            }
            if kind == "workflow" && !Self::workflow_history_supported(&mut **tx, &worker, &run_id).await? {
                // An accepted offer names this task. Say why it cannot be
                // claimed when the run's resolution clock is the gate.
                if tx.claim_only.is_some()
                    && !Self::condition_resolution_clock_supported(&mut **tx, &worker, &run_id).await?
                {
                    return Err(refuse(StatusCode::CONFLICT, "condition_wait_resolution_clock_worker_required"));
                }
                continue;
            }
            let mut run = Self::run_row(tx, &run_id).await?;
            // Server #1598 (W3): a strict worker never leases a task whose
            // history it could not read. An ineligible task is marked and left
            // ready for a binary-capable worker.
            if kind == "workflow" && let Some(limits) = strict
                && let Some(decline) = Box::pin(self.strict_history_reason(&mut **tx, &run_id, DB::number(&run, "last_history_sequence")?)).await?
            {
                if let super::avro_json_strict::Decline::Deterministic(reason) = decline {
                    Self::mark_strict_workflow_task(tx, &DB::string(&task, "id")?, &task_payload, reason, limits).await?;
                    tx.strict_declined_runs.push(run_id.clone());
                }
                if let Some(config) = &self.strict_workflow {
                    config.declines().record(decline);
                }
                continue;
            }
            let claim_time = now();
            let mut verified = None;
            if let Some(expected) = tx.claim_only.as_ref().and_then(|target| target.eligibility_digest) {
                let activation_free = Self::activation_known_free(tx, &run_id);
                let Some(eligibility) = self.task_eligibility(
                    &mut **tx, &task, &task_payload, &run, &worker, &types, kind, queue, protocol_version, activation_free,
                ).await? else { return Ok(None); };
                let timeout = if kind == "workflow" {
                    Self::timeout_cleanup_due(tx, &run, claim_time).await?
                } else {
                    None
                };
                if Self::execution_offer_digest(&task, &run, &task_payload, &eligibility, timeout)? != expected {
                    return Ok(None);
                }
                verified = Some(eligibility);
            }
            // Server #1201: a workflow claim past the work deadline enters
            // timeout cleanup first, so this claim carries the interruption.
            if kind == "workflow" && self.enter_timeout_cleanup(tx, &run, claim_time).await? {
                run = Self::run_row(tx, &run_id).await?;
                verified = None;
            }
            tx.remember_run_tags(&run_id,&run);
            let eligibility = match verified {
                Some(eligibility) => eligibility,
                None => {
                    let activation_free = Self::activation_known_free(tx, &run_id);
                    let Some(eligibility) = self.task_eligibility(
                        &mut **tx, &task, &task_payload, &run, &worker, &types, kind, queue, protocol_version, activation_free,
                    ).await? else { continue; };
                    eligibility
                }
            };
            let TaskEligibility { activity, activity_queue, cancellation, session, type_name, .. } = eligibility;
            let task_id = DB::string(&task, "id")?;
            // `admitActivity`: the session admits the claim or the claim is
            // rolled back, so a held or full session leaves the task ready.
            let session_view = match &session {
                Some(session) => {
                    let connection = match activity.as_ref() {
                        Some(activity) => DB::optional_string(activity, "connection")?,
                        None => None,
                    };
                    match self.admit_session_activity(tx, &worker, session, &activity_queue, connection.as_deref(), &task_id).await? {
                        Some(view) => Some(view),
                        None => continue,
                    }
                }
                None => None,
            };
            let attempt = DB::number(&task, "attempt_count")?
                .checked_add(1)
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "task_attempt_exhausted"))?;
            let expires = if kind == "activity" && cancellation.is_none() {
                now() + chrono::Duration::seconds(self.activity_task_lease_seconds)
            } else {
                self.cancellation_lease_expiry(&run)?
            };
            let ready_origin = super::ready_age::origin::<DB>(&task, kind);
            #[cfg(not(test))]
            let leased_at = now();
            #[cfg(test)]
            let leased_at = self.test_claim_at.unwrap_or_else(now);
            // PHP exports an empty task payload as an array. Normalize it
            // after validating the offer digest and before binding the claim.
            if matches!(kind, "workflow" | "activity") && !task_payload.is_object() {
                if !task_payload.is_null() && !task_payload.as_array().is_some_and(Vec::is_empty) {
                    return Err(refuse(StatusCode::CONFLICT, "invalid_workflow_task_payload"));
                }
                task_payload = json!({});
            }
            if kind == "workflow" {
                let fields = task_payload.as_object_mut().expect("normalized workflow task payload");
                fields.remove(super::workflow_turns::CLAIM_GROUP_AUTHORING);
                fields.remove(super::workflow_turns::CLAIM_OUTCOME_AUTHORING);
            }
            let tracked = if kind == "workflow" && self.workflow_turn_mode.records() {
                use super::workflow_turns::{self, CLAIM_CURSOR_KEY, CLAIM_GROUP_AUTHORING, CLAIM_ORDINAL, CLAIM_SNAPSHOT, Claim, ENROLLMENT};
                let enrolled_at_start = task_payload[ENROLLMENT] == true;
                match self.record_workflow_turn_claim(tx, &run, &task_id, queue, enrolled_at_start).await? {
                    Claim::Legacy => None,
                    Claim::Open(turn) => {
                        task_payload[CLAIM_ORDINAL] = json!(turn.turn_sequence);
                        let last = DB::number(&run, "last_history_sequence")?;
                        let snapshot = Self::workflow_turn_history_snapshot(tx, &run_id, turn.turn_sequence, last).await?;
                        let cursor_key = super::worker_incarnations::token().await?;
                        task_payload[CLAIM_SNAPSHOT] = json!(snapshot);
                        task_payload[CLAIM_CURSOR_KEY] = json!(cursor_key);
                        let manifest = DB::optional_document_row(&worker, "capability_manifest")?.unwrap_or(Value::Null);
                        if self.workflow_turn_mode.group_input_authoring()
                            && protocol_version.trim() == workflow_turns::PROTOCOL_VERSION
                            && workflow_turns::group_inputs_supported(&manifest)
                        {
                            task_payload[CLAIM_GROUP_AUTHORING] = json!(true);
                        }
                        // Server #1906: only a reader that negotiated
                        // command outcome inputs authors one.
                        if workflow_turns::resumes_on_command_outcome(&task_payload)
                            && self.workflow_turn_mode.negotiates()
                            && protocol_version.trim() == workflow_turns::PROTOCOL_VERSION
                            && workflow_turns::outcome_inputs_supported(&manifest)
                        {
                            task_payload[workflow_turns::CLAIM_OUTCOME_AUTHORING] = json!(true);
                        }
                        self.bind_staged_patch_claim(tx, &mut task_payload, &manifest, worker_id).await?;
                        if self.workflow_turn_mode.reads_sdk_behavior_flags() {
                            let effective = Self::effective_sdk_behavior_flags(tx, &run_id, &turn).await?;
                            let reader = super::sdk_behavior_flags::reader_supported(&manifest);
                            self.bind_sdk_behavior_flag_reader(tx, &mut task_payload, worker_id, &effective, reader).await?;
                        }
                        Some((turn, snapshot, cursor_key))
                    }
                    Claim::OtherWriter => continue,
                }
            } else {
                None
            };
            // `PollRequestLeaseBinding::bindClaimedTask`: a workflow claim
            // records its poll request ID, or clears an older one.
            if kind == "workflow"
                && let Some(map) = task_payload.as_object_mut()
            {
                map.remove(super::continuations::REFUSAL_FIELD);
                match poll_request {
                    Some(request) => {
                        map.insert("_server_poll_request_id".into(), json!(request.id));
                    }
                    None => {
                        map.remove("_server_poll_request_id");
                    }
                }
            }
            // PHP binds the immutable claim on every workflow and activity
            // claim (`PollRequestLeaseBinding::bindClaimedTask`); cooperative
            // delivery and the activity's stop acknowledgement read it back.
            if matches!(kind, "workflow" | "activity") {
                task_payload[super::cooperative::CLAIM_KEY] = json!({"registration_id":DB::number(&worker,"id")?,
                    "worker_id":worker_id,"namespace":self.namespace.as_ref(),"protocol_version":protocol_version,
                    "capabilities":DB::optional_document_row(&worker,"capabilities")?.unwrap_or(json!([])),
                    "updated_at":DB::instant(&worker,"updated_at")?,"last_heartbeat_at":DB::instant(&worker,"last_heartbeat_at")?,
                    "task_id":task_id,"run_id":run_id,"lease_owner":worker_id,"attempt":attempt});
            }
            // Server #1811: the history an update task is delivered, which
            // its completion is checked against. A signal task's too, for a
            // selection another member wins meanwhile (Server #1875).
            if kind == "workflow" && (update_task(&task_payload) || task_payload["resume_source_kind"] == "workflow_signal") {
                task_payload[super::cooperative::CLAIM_KEY][super::updates::CLAIM_HISTORY_CUT] =
                    json!(DB::number(&run, "last_history_sequence")?);
            }
            // Server #2033: the registration this attempt belongs to. Its token
            // still reports the attempt after the worker registers again.
            if kind == "activity" && let Some(token) = DB::optional_string(&worker, "incarnation_token")? {
                task_payload[super::cooperative::CLAIM_KEY][super::activity_registrations::STARTED_BY] =
                    json!(super::worker_sessions::incarnation_digest(&token));
            }
            if kind == "activity" && let Some(grant) = &tx.trace_grant {
                task_payload[super::cooperative::CLAIM_KEY][super::observability_context::ACTIVITY_GRANT] = json!(grant);
            }
            if kind == "workflow" && task_payload["resume_source_kind"] == "workflow_signal"
                && let Some(name) = task_payload["signal_name"].as_str()
                && DB::optional_document_row(&worker, "workflow_command_contracts")?
                    .is_some_and(|contracts| contracts[&type_name]["signals"].as_array().is_some_and(|signals| {
                        signals.iter().any(|signal| signal.as_str() == Some(name))
                    }))
            {
                let handler = json!(name);
                task_payload[super::cooperative::CLAIM_KEY]["declared_signal_handler"] = handler;
            }
            let delivery = if tx.activity_delivery_admission
                && session.is_none()
                && cancellation.is_none()
                && matches!(DB::string(&run, "status")?.as_str(), "pending" | "running" | "waiting")
                && let Some(activity) = activity.as_ref()
                && DB::string(activity, "status")? == "pending"
            {
                super::activity_deliveries::Delivery::for_registration::<DB>(&worker)?
            } else {
                None
            };
            if let Some(delivery) = &delivery {
                task_payload[super::activity_deliveries::DELIVERY_KEY] = serde_json::to_value(delivery)?;
            } else if kind == "activity" && let Some(payload) = task_payload.as_object_mut() {
                // A legacy claimant can take a task returned by a replaced worker.
                // Its poll receipt and lease settlement must use the new claim's mode.
                payload.remove(super::activity_deliveries::DELIVERY_KEY);
            }
            let count = if delivery.is_some() { attempt - 1 } else { attempt };
            let allow_ordered_condition_open = kind == "workflow"
                && self.ordered_condition_wait_authoring
                && super::wait_timeouts::supports_condition_input_order(
                    &task_payload[super::cooperative::CLAIM_KEY]["capabilities"],
                );
            if allow_ordered_condition_open {
                task_payload[super::cooperative::CLAIM_KEY][super::wait_timeouts::CONDITION_INPUT_AUTHORING] = json!(true);
            }
            let allow_condition_clock = kind == "workflow" && super::condition_resolution_clock::enabled(
                &task_payload[super::cooperative::CLAIM_KEY]["capabilities"],
            );
            if kind == "workflow" && cancellation.is_some() {
                task_payload[super::cooperative::CLAIM_KEY]["carried_cancellation"] = json!(true);
            }
            let condition_clock_wait = if allow_condition_clock {
                let wait = Self::condition_clock_wait_for_claim(tx, &run_id, &task_payload).await?;
                let claim = &mut task_payload[super::cooperative::CLAIM_KEY];
                claim[super::condition_resolution_clock::AUTHORING] = json!(true);
                claim[super::condition_resolution_clock::CLAIM_HISTORY_SEQUENCE] = json!(DB::number(&run, "last_history_sequence")?);
                if let Some(wait_id) = &wait {
                    claim[super::condition_resolution_clock::CONFIRMATION] = json!(wait_id);
                }
                wait
            } else {
                None
            };
            // `claimStatus`: a workflow claim records the replay its worker
            // should expect from the run's sticky affinity (Server #1017).
            let (sticky_worker, sticky_until, sticky_mode) = if kind == "workflow" {
                let worker = DB::optional_string(&run, "sticky_worker_id")?.filter(|worker| !worker.is_empty());
                let until = DB::optional_instant(&run, "sticky_until")?;
                let mode = super::sticky_execution::claim_mode(worker.as_deref(), until, worker_id, leased_at);
                (worker, until.filter(|_| mode != super::sticky_execution::COLD_REPLAY), Some(mode))
            } else {
                (None, None, None)
            };
            if kind == "workflow" && DB::string(&task, "status")? == "leased" {
                Self::record_workflow_lease_loss(tx, &task_id, leased_at).await?;
            }
            Self::query("UPDATE workflow_tasks SET ready_origin_at=CASE WHEN status='leased' AND task_type='workflow' THEN $1 ELSE ready_origin_at END,status='leased',lease_owner=$2,lease_expires_at=$3,attempt_count=$4,leased_at=$5,payload=$6,sticky_worker_id=$7,sticky_until=$8,sticky_replay_mode=$9,sticky_claimed_at=$10 WHERE id=$11")
                .bind(DB::optional_time(ready_origin)).bind(worker_id).bind(DB::bind_time(expires)).bind(count).bind(DB::bind_time(leased_at))
                .bind(DB::document(&task_payload)).bind(sticky_worker.as_deref()).bind(DB::optional_time(sticky_until)).bind(sticky_mode)
                .bind(DB::optional_time(sticky_mode.map(|_| leased_at))).bind(&task_id).execute(&mut **tx).await?;
            // The workflow's turn after its cancellation holds its updates.
            if kind == "workflow" && cancellation.is_some() && !update_task(&task_payload) {
                Self::retire_held_updates(tx, &run_id).await?;
            }
            // A lease is worker authority, not an authored lifecycle commit.
            if kind == "workflow" {
                Self::query("UPDATE workflow_run_waits SET task_status='leased',updated_at=$1 WHERE workflow_run_id=$2 AND task_id=$3 AND ((kind='child' AND status IN ('resolved','cancelled')) OR (kind='update' AND status='open'))")
                    .bind(DB::bind_time(leased_at)).bind(&run_id).bind(&task_id).execute(&mut **tx).await?;
            }
            tx.summary_changed(&run_id);
            let workflow_id = DB::string(&run, "workflow_instance_id")?;
            if kind == "workflow" {
                Self::grant_command_trace(tx, &task_id, attempt, &run_id, &workflow_id, &task_payload, cancellation.as_ref()).await?;
            }
            // Published PHP keeps the admitted run pending until commands
            // change its state; the poll and description must agree.
            let mut claim = json!({"task_id": task_id, "workflow_id": workflow_id,
                "run_id": run_id, "workflow_instance_id": workflow_id, "workflow_run_id": run_id,
                "workflow_type": DB::string(&run,"workflow_type")?, "namespace": self.namespace.as_ref(), "payload_codec": "avro",
                "queue": queue, "task_queue": queue, "lease_owner": worker_id, "lease_expires_at": super::cooperative::timestamp(expires)});
            super::ready_age::annotate(&mut claim, kind, ready_origin, leased_at);
            if let Some(activity) = activity {
                let activity_id = DB::string(&activity, "id")?;
                let policy =
                    DB::optional_document_row(&activity, "retry_policy")?.unwrap_or(Value::Null);
                super::activity_deadlines::validate_policy(&policy)?;
                let attempt_id = delivery.as_ref().map(|delivery| delivery.attempt_id.clone()).unwrap_or_else(id);
                let deadlines = if delivery.is_some() {
                    claim["admission_required"] = json!(true);
                    super::activity_deadlines::AttemptDeadlines { start_to_close: None, heartbeat: None }
                } else {
                    Self::start_activity_attempt(tx, &task, &activity, super::activity_deliveries::Start {
                        attempt_id: &attempt_id, attempt, worker_id, leased_at, expires, started_at: now(),
                    }).await?
                };
                claim["activity_execution_id"] = json!(activity_id);
                claim["activity_attempt_id"] = json!(attempt_id);
                claim["attempt_number"] = json!(attempt);
                claim["activity_type"] = json!(type_name);
                claim["idempotency_key"] = json!(activity_id);
                if let Some(view) = session_view.clone() {
                    claim["worker_session"] = view;
                }
                // A standalone activity started without input has none.
                if let Some(arguments) = DB::optional_string(&activity, "arguments")? {
                    claim["arguments"] = wire(&arguments);
                }
                claim["retry_policy"] =
                    DB::optional_document_row(&activity, "retry_policy")?.unwrap_or(Value::Null);
                // Server #1139 (.github#218): a retry attempt claimed by a
                // worker that resumes from heartbeats carries the execution's
                // latest heartbeat details from its earlier attempts.
                let resumes = DB::optional_document_row(&worker, "capabilities")?.as_ref().and_then(Value::as_array)
                    .is_some_and(|listed| listed.iter().any(|item| item.as_str() == Some(HEARTBEAT_RESUME)));
                if resumes {
                    let (details, at) = if attempt > 1 {
                        Self::last_heartbeat(tx, &run_id, &activity_id).await?
                    } else {
                        (Value::Null, Value::Null)
                    };
                    claim["last_heartbeat_details"] = details;
                    claim["last_heartbeat_at"] = at;
                }
                // PHP omits the field when the activity has no deadline.
                let deadlines = super::activity_deadlines::deadlines_view::<DB>(&activity, Some(deadlines))?;
                if !deadlines.is_null() {
                    claim["deadlines"] = deadlines;
                }
            } else {
                claim["workflow_task_attempt"] = json!(attempt);
                if let Some((turn, _, _)) = &tracked {
                    claim["workflow_task_turn"] = json!(turn);
                    if self.workflow_turn_mode.reads_sdk_behavior_flags() {
                        claim[super::sdk_behavior_flags::EFFECTIVE] = task_payload[super::sdk_behavior_flags::CLAIM_EFFECTIVE].clone();
                    }
                    let manifest = DB::optional_document_row(&worker, "capability_manifest")?.unwrap_or(Value::Null);
                    if let Some(state) = turn.patch_state(&manifest) {
                        claim["staged_workflow_patch_state"] = state;
                    }
                    if self.workflow_turn_mode.negotiates() && !tx.claim_without_history
                        && let Some(input) = Self::pending_workflow_turn_input(tx, &run_id, turn, &task_payload).await?
                    {
                        claim["workflow_task_pending_input"] = json!(input);
                    }
                    if super::workflow_turns::has_group_wake_inputs(&task_payload) && !tx.claim_without_history {
                        let pending = Self::pending_group_wake_inputs(tx, &run_id, turn, &task_payload).await?;
                        if !pending.is_empty() {
                            claim["workflow_task_pending_group_inputs"] = json!(pending);
                        }
                    }
                }
                if allow_ordered_condition_open {
                    claim[super::wait_timeouts::CONDITION_INPUT_AUTHORING] = json!(true);
                }
                if allow_condition_clock {
                    claim[super::condition_resolution_clock::AUTHORING] = json!(true);
                    if let Some(wait_id) = &condition_clock_wait
                        && let Some(clock) = super::condition_resolution_clock::claimed_candidate(&task_payload, wait_id)
                    {
                        claim[super::condition_resolution_clock::CLOCK] = clock.clone();
                        claim[super::condition_resolution_clock::CONFIRMATION] = json!(wait_id);
                    }
                }
                claim["arguments"] = wire(&DB::string(&run, "arguments")?);
                if let Some(update_id) = task_payload["workflow_update_id"].as_str() {
                    claim["workflow_update_id"] = json!(update_id);
                }
                claim["sticky_worker_id"] = json!(sticky_worker);
                claim["sticky_until"] = json!(sticky_until.map(super::cooperative::timestamp));
                claim["sticky_replay_mode"] = json!(sticky_mode);
                claim["compatibility"] = json!(DB::optional_string(&task, "compatibility")?
                    .filter(|build| !build.trim().is_empty())
                    .or(DB::optional_string(&run, "compatibility")?.filter(|build| !build.trim().is_empty())));
                if let Some(cancellation) = cancellation {
                    claim["cancellation_request"] = cancellation;
                }
                // Server #1132: the run's replay entry instant, when proved.
                if let Some(clock) = Self::replay_clock(&mut **tx, &run).await? {
                    claim["replay_clock"] = clock;
                }
                // `WorkflowTaskPoller::workflowTaskResumeContext`: every
                // documented resume field is present, null when it does not
                // apply (Server #1968).
                for field in RESUME_CONTEXT_FIELDS {
                    if claim.get(field).is_none() {
                        claim[field] = Value::Null;
                    }
                }
                for field in [
                    "workflow_wait_kind",
                    "activity_execution_id",
                    "activity_attempt_id",
                    "activity_type",
                    "child_call_id",
                    "child_workflow_run_id",
                    "resume_source_kind",
                    "resume_source_id",
                    "workflow_sequence",
                    "workflow_event_type",
                    "open_wait_id",
                    "timer_id",
                    "timer_kind",
                    "signal_wait_id",
                    "signal_name",
                    "condition_wait_id",
                    "condition_wait_occurrence_id",
                    "condition_key",
                    "condition_definition_fingerprint",
                ] {
                    if let Some(value) = task_payload.get(field) {
                        claim[field] = value.clone();
                    }
                }
                // `WorkflowTaskPoller::workflowTaskResumeContext`: a signal task
                // names its signal and command and carries the signal's
                // arguments, which the Rust SDK resumes the wait with.
                for field in ["workflow_signal_id", "workflow_command_id"] {
                    if let Some(value) = task_payload[field].as_str().map(str::trim).filter(|value| !value.is_empty()) {
                        claim[field] = json!(value);
                    }
                }
                if let Some(signal_id) = task_payload["workflow_signal_id"].as_str() {
                    let signal = Self::query("SELECT arguments,workflow_command_id FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2")
                        .bind(signal_id)
                        .bind(&run_id)
                        .fetch_optional(&mut **tx)
                        .await?;
                    if let Some(signal) = signal {
                        if let Some(arguments) =
                            DB::optional_string(&signal, "arguments")?.filter(|arguments| !arguments.is_empty())
                        {
                            claim["signal_arguments"] = wire(&arguments);
                        }
                        // PHP's signal task payload names its command; older
                        // native tasks take it from the signal record.
                        if claim["workflow_command_id"].is_null() {
                            claim["workflow_command_id"] = json!(DB::string(&signal, "workflow_command_id")?);
                        }
                    }
                }
                let last = DB::number(&run, "last_history_sequence")?;
                // Server #1181: a v2 continuation completes this task in the
                // same transaction, so no worker reads its history.
                if tx.claim_without_history && tx.claim_only.is_some() {
                    claim["history_events"] = json!([]);
                    claim["next_history_page_token"] = Value::Null;
                } else {
                    // Server #1017: a worker that takes history suffixes and is
                    // expected to hit its cache gets only the events after the
                    // boundary it reported with its previous completion of the run.
                    let capabilities = DB::optional_document_row(&worker, "capabilities")?;
                    if capabilities.as_ref().is_some_and(super::wait_timeouts::supports_condition_input_order)
                        && Self::query(DB::ORDERED_CONDITION_HISTORY).bind(&run_id).fetch_optional(&mut **tx).await?.is_some()
                    {
                        claim[super::wait_timeouts::PENDING_CONDITION_INPUT] = json!(
                            Self::first_pending_condition_input(&mut **tx, &run_id).await?
                        );
                    }
                    let suffix_worker = super::sticky_execution::takes_suffixes(capabilities.as_ref())
                        && super::sticky_execution::registration_supports(capabilities.as_ref(),
                            DB::optional_document_row(&worker, "capability_manifest")?.as_ref(), "sticky_execution");
                    let after = if suffix_worker && sticky_mode == Some(super::sticky_execution::STICKY_HIT_EXPECTED) {
                        Self::query("SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' AND lease_owner=$2 AND id<>$3 ORDER BY id DESC LIMIT 1")
                            .bind(&run_id).bind(worker_id).bind(&task_id).fetch_optional(&mut **tx).await?
                            .map(|row| DB::optional_document_row(&row, "payload")).transpose()?.flatten()
                            .and_then(|payload| payload[super::sticky_execution::CACHED_THROUGH_KEY].as_i64())
                            .filter(|through| (1..=last).contains(through))
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    if let Some((_, snapshot, key)) = tracked {
                        let cursor = super::workflow_turns::HistoryCursor::new(&task_id, attempt, snapshot, after);
                        let size = page.unwrap_or(super::history_pages::HistoryPages::default().default);
                        Self::write_workflow_turn_history_page(&mut **tx, &run_id, self.namespace.as_ref(), cursor, size, &key, &mut claim).await?;
                        snapshot.write_budget(tx.history_budget, &mut claim);
                    } else {
                        let (mut events, next) = match page {
                            Some(size) => Self::history_page_connection_with_total(&mut **tx, &run_id, after, size, Some(last)).await?,
                            None if after > 0 => Self::history_page_connection_with_total(&mut **tx, &run_id, after, last - after, Some(last)).await?,
                            None => (Self::whole_history(&mut **tx, &run_id, last).await?, None),
                        };
                        Self::present_task_history(&mut **tx, &run_id, self.namespace.as_ref(), &mut events).await?;
                        claim["history_events"] = json!(events);
                        claim["next_history_page_token"] = json!(next);
                        Self::workflow_history_budget(tx, &run_id, last).await?.write_task(&mut claim);
                    }
                    if suffix_worker {
                        claim["history_after_sequence"] = json!(after);
                        claim["history_last_sequence"] = json!(last);
                    }
                }
            }
            if let Some(request_id) = request_id {
                Self::query("INSERT INTO dw_poll_receipts(worker_id,kind,request_id,task_id,attempt,response,expires_at,namespace) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
                    .bind(worker_id).bind(kind).bind(request_id).bind(&task_id).bind(attempt).bind(DB::document(&claim)).bind(DB::bind_time(after(120))).bind(self.namespace.as_ref()).execute(&mut **tx).await?;
            }
            if let Some(request) = poll_request {
                let mut answer = leased_answer(claim);
                Self::remember_workflow_poll(tx, request, &answer).await?;
                claim = answer["task"].take();
            }
            return Ok(Some(claim));
        }
        Ok(None)
    }

    /// Commit an application attempt. Legacy polls do this while claiming.
    /// Workers with provisional deliveries do it during explicit admission.
    pub(super) async fn start_activity_attempt(
        tx: &mut super::transaction::Transaction<'_, DB>,
        task: &DB::Row,
        activity: &DB::Row,
        start: super::activity_deliveries::Start<'_>,
    ) -> Result<super::activity_deadlines::AttemptDeadlines> {
        let super::activity_deliveries::Start { attempt_id, attempt, worker_id, leased_at, expires, started_at } = start;
        let task_id = DB::string(task, "id")?;
        let run_id = DB::string(task, "workflow_run_id")?;
        let activity_id = DB::string(activity, "id")?;
        let policy = DB::optional_document_row(activity, "retry_policy")?.unwrap_or(Value::Null);
        Self::drop_old_attempt(tx, activity, attempt).await?;
        Self::query("UPDATE activity_attempts SET status='expired',lease_expires_at=NULL,closed_at=$1 WHERE activity_execution_id=$2 AND status='running'")
            .bind(DB::bind_time(started_at)).bind(&activity_id).execute(&mut **tx).await?;
        Self::query("INSERT INTO activity_attempts(id,activity_execution_id,workflow_run_id,workflow_task_id,attempt_number,status,lease_owner,lease_expires_at,started_at) VALUES ($1,$2,$3,$4,$5,'running',$6,$7,$8)")
            .bind(attempt_id).bind(&activity_id).bind(&run_id).bind(&task_id).bind(attempt)
            .bind(worker_id).bind(DB::bind_time(expires)).bind(DB::bind_time(started_at)).execute(&mut **tx).await?;
        let deadlines = super::activity_deadlines::AttemptDeadlines {
            start_to_close: Self::activity_start_to_close_deadline(activity, &policy, started_at)?,
            heartbeat: super::activity_deadlines::deadline(&policy, "heartbeat_timeout", started_at)?,
        };
        Self::query("UPDATE activity_executions SET status='running',attempt_count=$1,current_attempt_id=$2,started_at=$3,last_heartbeat_at=NULL,close_deadline_at=$4,heartbeat_deadline_at=$5 WHERE id=$6")
            .bind(attempt).bind(attempt_id).bind(DB::bind_time(started_at))
            .bind(DB::optional_time(deadlines.start_to_close)).bind(DB::optional_time(deadlines.heartbeat))
            .bind(&activity_id).execute(&mut **tx).await?;
        let mut payload = Self::activity_payload_after(activity, ActivityPayloadState::Started { attempt_id, attempt, started_at })?;
        payload["activity_attempt_id"] = json!(attempt_id);
        payload["attempt_number"] = json!(attempt);
        payload["task"] = json!({"id":task_id,"type":"activity","status":"leased",
            "repair_count":DB::number(task,"repair_count")?,
            "available_at":DB::optional_instant(task,"available_at")?,"leased_at":leased_at,
            "lease_owner":worker_id,"lease_expires_at":expires,"attempt_count":attempt,"queue":DB::string(task,"queue")?,
            "connection":DB::PHP_CONNECTION});
        Self::append_at(tx, &run_id, "ActivityStarted", payload, Some(&task_id), None, Some(started_at)).await?;
        Ok(deadlines)
    }

    /// A task clock can be used only for the open wait the claim exposes.
    /// A later opening may be newer than the original candidate.
    async fn condition_clock_wait_for_claim(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &Value,
    ) -> Result<Option<String>> {
        use super::condition_resolution_clock as clock;

        let Some(candidate) = clock::instant(task) else { return Ok(None); };
        let waits = Self::waits(tx, run_id).await?;
        let marked_open = waits.conditions.iter().filter(|wait| {
            wait.advanceable() && waits.condition_opening(&wait.id)
                .is_some_and(|opening| clock::marked(&opening.payload))
        });
        if marked_open.skip(1).next().is_some() {
            return Ok(None);
        }
        let wait = if let Some(id) = task["condition_wait_id"].as_str() {
            waits.conditions.iter().find(|wait| wait.is_open() && wait.id == id)
        } else {
            let ordered_open = || waits.conditions.iter().rev().find(|wait| {
                wait.is_open() && waits.condition_opening(&wait.id)
                    .is_some_and(|opening| super::wait_timeouts::uses_condition_input_order(&opening.payload))
            });
            if task["resume_source_kind"] == "workflow_signal" {
                waits.latest_open_condition().or_else(ordered_open)
            } else {
                ordered_open()
            }
        };
        let Some((wait, opening)) = wait.and_then(|wait| {
            waits.condition_opening(&wait.id).filter(|opening| clock::marked(&opening.payload))
                .map(|opening| (wait, opening))
        }) else { return Ok(None); };
        let row = Self::query("SELECT recorded_at FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=$2")
            .bind(run_id).bind(opening.history_sequence).fetch_one(&mut **tx).await?;
        let opened_at = DB::optional_instant(&row, "recorded_at")?;
        Ok(opened_at.filter(|opened| candidate >= *opened).map(|_| wait.id.clone()))
    }

    /// The task's `replay_clock` (#1132, see replay_clock.rs), or `None` when its authority is not proved.
    pub(super) async fn replay_clock(connection: &mut DB::Connection, run: &DB::Row) -> Result<Option<Value>> {
        let run_id = DB::string(run, "id")?;
        let instance_id = DB::string(run, "workflow_instance_id")?;
        // Server #1171: the redrive count an unmarked start needs rides along
        // as a column, so the common case costs one statement, not two.
        let opening = Self::query("SELECT event_type,payload,workflow_command_id,(SELECT COUNT(*) FROM workflow_commands WHERE workflow_run_id=$1 AND command_type='redrive') AS redriven FROM workflow_history_events WHERE workflow_run_id=$2 AND sequence<=$3 ORDER BY sequence")
            .bind(run_id.as_str())
            .bind(run_id.as_str())
            .bind(super::replay_clock::OPENING_EVENTS)
            .fetch_all(&mut *connection)
            .await?;
        let mut starts = Vec::new();
        for row in &opening {
            if DB::string(row, "event_type")? == "WorkflowStarted" {
                starts.push(row);
            }
        }
        let [started] = starts.as_slice() else {
            return Ok(None);
        };
        let payload = DB::optional_document_row(started, "payload")?.unwrap_or(Value::Null);
        if payload["workflow_run_id"].as_str().is_some_and(|recorded| recorded != run_id) {
            return Ok(None);
        }
        if payload.get("recovery_kind").is_some_and(|kind| !kind.is_null()) {
            if payload["recovery_kind"] != "redrive" {
                return Ok(None);
            }
            return Self::redrive_anchor(connection, &run_id, &instance_id, &payload, DB::optional_string(started, "workflow_command_id")?).await;
        }
        // An unmarked start of a run some redrive created is ambiguous.
        if DB::number(started, "redriven")? > 0 {
            return Ok(None);
        }
        Ok(DB::optional_instant(run, "started_at")?.map(|started_at| super::replay_clock::carrier(&run_id, started_at, super::replay_clock::RUN_STARTED)))
    }

    /// A redrive successor's anchor, when its command, link and single start
    /// all name this redrive.
    async fn redrive_anchor(connection: &mut DB::Connection, run_id: &str, instance_id: &str, payload: &Value,
        event_command: Option<String>) -> Result<Option<Value>> {
        let text = |field: &str| payload[field].as_str().filter(|value| !value.is_empty());
        let (Some(command_id), Some(source_run), Some(link_id), Some(resume), Some(anchor)) = (
            text("workflow_command_id"),
            text("continued_from_run_id"),
            text("workflow_link_id"),
            payload["resume_step_sequence"].as_i64(),
            text("replayed_started_at"),
        ) else {
            return Ok(None);
        };
        let Ok(anchor) = chrono::DateTime::parse_from_rfc3339(anchor) else {
            return Ok(None);
        };
        if event_command.as_deref() != Some(command_id) || source_run == run_id {
            return Ok(None);
        }
        let command = Self::query("SELECT id,workflow_instance_id,workflow_run_id,requested_workflow_run_id,command_type,status,outcome FROM workflow_commands WHERE id=$1")
            .bind(command_id)
            .fetch_optional(&mut *connection)
            .await?;
        let Some(command) = command else {
            return Ok(None);
        };
        // The lookup's collation may fold case; the identities must match exactly.
        let command_matches = DB::string(&command, "id")? == command_id
            && DB::string(&command, "workflow_instance_id")? == instance_id
            && DB::optional_string(&command, "workflow_run_id")?.as_deref() == Some(run_id)
            && DB::optional_string(&command, "requested_workflow_run_id")?.as_deref() == Some(source_run)
            && DB::string(&command, "command_type")? == "redrive"
            && DB::string(&command, "status")? == "accepted"
            && DB::optional_string(&command, "outcome")?.as_deref() == Some("redriven");
        if !command_matches {
            return Ok(None);
        }
        let link = Self::query("SELECT id,link_type,sequence,parent_workflow_instance_id,parent_workflow_run_id,child_workflow_instance_id,child_workflow_run_id FROM workflow_links WHERE id=$1")
            .bind(link_id)
            .fetch_optional(&mut *connection)
            .await?;
        let Some(link) = link else {
            return Ok(None);
        };
        let link_matches = DB::string(&link, "id")? == link_id
            && DB::string(&link, "link_type")? == "redrive"
            && DB::optional_number(&link, "sequence")? == Some(resume)
            && DB::optional_string(&link, "parent_workflow_instance_id")?.as_deref() == Some(instance_id)
            && DB::optional_string(&link, "parent_workflow_run_id")?.as_deref() == Some(source_run)
            && DB::optional_string(&link, "child_workflow_instance_id")?.as_deref() == Some(instance_id)
            && DB::optional_string(&link, "child_workflow_run_id")?.as_deref() == Some(run_id);
        if !link_matches {
            return Ok(None);
        }
        // The command started exactly one run.
        let starts = Self::scalar("SELECT COUNT(*) FROM workflow_history_events WHERE workflow_command_id=$1 AND event_type='WorkflowStarted'")
            .bind(command_id)
            .fetch_one(&mut *connection)
            .await?;
        if starts != 1 {
            return Ok(None);
        }
        Ok(Some(super::replay_clock::carrier(run_id, anchor.with_timezone(&chrono::Utc), super::replay_clock::REDRIVE_ANCHOR)))
    }

    pub(crate) async fn heartbeat_task(&self, task_id: &str, body: Value) -> Result<Value> {
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds).await?;
        let run = Self::active_run(&mut tx, &DB::string(&task, "workflow_run_id")?).await?;
        let expires = self.cancellation_lease_expiry(&run)?;
        tx.summary_changed(&DB::string(&run, "id")?);
        Self::query("UPDATE workflow_tasks SET lease_expires_at=$1 WHERE id=$2")
            .bind(DB::bind_time(expires))
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        // PHP's heartbeat also reports the run's and the task's status.
        let mut response = json!({"task_id": task_id, "workflow_task_attempt": body["workflow_task_attempt"],
            "lease_owner": body["lease_owner"], "lease_expires_at": super::cooperative::timestamp(expires), "renewed": true,
            "run_status": DB::string(&run, "status")?, "task_status": "leased", "reason": null});
        if let Some(cancellation) = Self::cancellation_request(&run)? {
            response["cancellation_request"] = cancellation;
        }
        Ok(response)
    }

    pub(crate) async fn task_history(
        &self,
        task_id: &str,
        body: Value,
        pages: super::history_pages::HistoryPages,
        protocol: &str,
    ) -> Result<Value> {
        let size = pages.continuation(super::history_pages::requested_size(&body)?);
        let encoding = super::history_pages::requested(&body)?;
        let mut tx = self.begin_read().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds).await?;
        let run_id = DB::string(&task, "workflow_run_id")?;
        let namespace = DB::string(&task, "namespace")?;
        let payload = DB::optional_document_row(&task, "payload")?.unwrap_or_default();
        let token = &body["next_history_page_token"];
        let mut response = json!({"task_id":task_id,"workflow_task_attempt":body["workflow_task_attempt"]});
        if let Some(snapshot) = payload.get(super::workflow_turns::CLAIM_SNAPSHOT) {
            if self.workflow_turn_mode.negotiates() && protocol.trim() != super::workflow_turns::PROTOCOL_VERSION {
                return Err(refuse(StatusCode::CONFLICT, "workflow_task_turns_required"));
            }
            use super::sdk_behavior_flags as flags;
            use super::workflow_turns::{CLAIM_CURSOR_KEY, HistoryCursor, HistorySnapshot};

            if flags::carries_effective_flags(&payload[flags::CLAIM_EFFECTIVE])
                && !self.sdk_flag_claim_reader_current(&mut tx, &payload, text(&body, "lease_owner")?).await?
            {
                return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_reader_not_negotiated"));
            }
            let mut snapshot: HistorySnapshot = serde_json::from_value(snapshot.clone())?;
            let key = text(&payload, CLAIM_CURSOR_KEY)?;
            let attempt = DB::number(&task, "attempt_count")?;
            // Scope opening and cancellation delivery use the legacy start
            // token to request a fresh view under the same live lease.
            if token == "MA==" {
                let run = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                    .bind(&run_id).fetch_one(&mut *tx).await?;
                let last = DB::number(&run, "last_history_sequence")?;
                snapshot = Self::workflow_turn_history_snapshot(&mut tx, &run_id, snapshot.turn_sequence, last).await?;
            }
            let cursor = if token.is_null() || token == "MA==" {
                HistoryCursor::new(task_id, attempt, snapshot, 0)
            } else {
                HistoryCursor::read(task_id, attempt, snapshot.turn_sequence, token, key)?
            };
            let snapshot = cursor.snapshot;
            Self::write_workflow_turn_history_page(&mut tx, &run_id, &namespace, cursor, size, key, &mut response).await?;
            // A refresh can move the history cutoff, but the effective
            // flags are frozen at this claim's logical turn start.
            if self.workflow_turn_mode.reads_sdk_behavior_flags()
                && let Some(effective) = payload.get(super::sdk_behavior_flags::CLAIM_EFFECTIVE)
            {
                response[super::sdk_behavior_flags::EFFECTIVE] = effective.clone();
            }
            snapshot.write_budget(tx.history_budget, &mut response);
        } else {
            let after = super::http::decode_cursor(token.as_str());
            let (mut events, next) = Self::history_page_connection(&mut tx, &run_id, after, size).await?;
            Self::present_task_history(&mut tx, &run_id, &namespace, &mut events).await?;
            response["history_events"] = json!(events);
            response["next_history_page_token"] = json!(next);
            let run = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                .bind(&run_id).fetch_one(&mut *tx).await?;
            let last = DB::number(&run, "last_history_sequence")?;
            Self::workflow_history_budget(&mut tx, &run_id, last).await?.write_task(&mut response);
        }
        // Server #1477: a page that reaches a retained cause chain goes only
        // to a lease owner registered as its reader, whenever it claimed.
        if response["history_events"].as_array().is_some_and(|events| super::failure_causes::events_require_reader(events))
            && !Self::registered_cause_reader(&mut tx, &namespace, text(&body, "lease_owner")?).await?
        {
            return Err(super::failure_causes::reader_required());
        }
        tx.commit().await?;
        super::history_pages::compress(&mut response, encoding)?;
        Ok(response)
    }

    /// `timeoutIfDeadlineExpired`: a workflow task report on a run whose
    /// execution or run deadline has passed closes the run as timed out and
    /// refuses the report with the completion's receipt (`409`, outcome
    /// `completed`, `run_status` `failed`, reason `run_timed_out`). PHP SDK
    /// 3.6.1 recognises that receipt, and does not recognise a timeout refusal
    /// shaped as `waiting_for_history` (Server #794). Completions, failures
    /// and history waits all use it. A run still inside its deadlines gets its
    /// transaction back unchanged.
    pub(super) async fn close_expired_run<'tx>(
        &self,
        mut tx: Transaction<'tx, DB>,
        run: &DB::Row,
        task: &DB::Row,
        attempt: &Value,
    ) -> Result<Transaction<'tx, DB>> {
        let expired = [DB::optional_instant(run, "execution_deadline_at")?, DB::optional_instant(run, "run_deadline_at")?]
            .into_iter()
            .flatten()
            .any(|deadline| deadline <= now());
        if !expired {
            return Ok(tx);
        }
        let response = Self::time_out_run(&mut tx, run, task, attempt).await?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Err(super::RuntimeError::Protocol { status: StatusCode::CONFLICT, response })
    }

    pub(crate) async fn fail_workflow_task(
        &self,
        task_id: &str,
        body: Value,
        transition_codec: Arc<Semaphore>,
        signal: Option<&super::signal_payloads::ResolvedSignal>,
    ) -> Result<Value> {
        // A waiting acknowledgement ends the task. After any other failure the
        // same task is offered again, after a pause that grows with each try.
        let failure = workflow_task_failure_shape(&body)?;
        let message = failure["message"].as_str().unwrap_or_default();
        let promoted_refusal = failure.get("reason").and_then(Value::as_str)
            == Some(super::continuations::PROMOTED_BUILD_UNAVAILABLE);
        let kind = failure
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\0' | '\x0b'));
        let waiting = !promoted_refusal && waiting_acknowledgement(&body["failure"]);
        let selection_handle = failure.get("selection_handle");
        if selection_handle.is_some() && !waiting {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_child_selection_await"));
        }
        let blocked = !promoted_refusal
            && !waiting
            && (failure
                .get("reason")
                .and_then(Value::as_str)
                .map(super::task_failures::php_trim)
                .is_some_and(|reason| matches!(reason, "version_marker_incompatible_range" | "activity_retry_policy_mismatch"))
                // Published Rust Workers report their replay error in the
                // message, without synthesizing PHP reason/sequence fields.
                || super::task_failures::blocks_replay(&body["failure"]));
        // The task is read within the request's namespace, and its retry
        // copies the run's namespace.
        let mut tx = self.begin().await?;
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds)
            .await
            .map_err(|error| Self::not_recorded(&task, &body, error))?;
        if promoted_refusal {
            Self::require_target_build_registration(&mut tx, &task, text(&body, "lease_owner")?).await?;
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        let run = Self::active_run(&mut tx, &run_id)
            .await
            .map_err(|error| Self::not_recorded(&task, &body, error))?;
        // Server #794: a failure or history wait reported after the run's
        // deadline closes the run as timed out, with the receipt a completion
        // gets. Published 2.11.8 acknowledged the wait and left the run waiting.
        let mut tx = self.close_expired_run(tx, &run, &task, &body["workflow_task_attempt"]).await?;
        let mut payload = DB::document_row(&task, "payload")?;
        let turn = payload[super::workflow_turns::CLAIM_ORDINAL].as_i64();
        // Published PHP retries a failed task as it is, with any signal or
        // update it carries. A waiting acknowledgement of a signal task
        // applies its signal, as PHP completes that task with no commands; an
        // update task's acknowledgement still needs its own contract. A
        // pending update or deliverable signal gets its own task after the
        // acknowledgement, as in PHP; a signal that cannot advance the run
        // stays received.
        //
        // Server #1807: a pending run cancellation does not refuse the
        // acknowledgement, as PHP accepts it. A worker whose only open waits
        // are inside a shielded scope cannot deliver the request there. The
        // acknowledgement below leaves the request undelivered and creates no
        // task for it (only `resume_undelivered_cancellation`, after a
        // completion, would), so a shielded member's resolution wakes the
        // run and the request is delivered at its next wait outside the scope.
        if waiting && payload["workflow_update_id"].is_string() {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "development_workflow_task_waiting_messages_unqualified",
            ));
        }
        if !waiting {
            tx.summary_changed(&run_id);
            // A failed try writes no history, so trying for weeks doesn't bring
            // a run closer to its event limit.
            let failed_at = now();
            let faults = super::task_failures::next_fault_count(&payload);
            let fields = payload
                .as_object_mut()
                .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_workflow_task_payload"))?;
            fields.insert(super::task_failures::CONSECUTIVE_FAULTS.into(), json!(faults));
            for (field, target) in [("type", "failure_type"), ("reason", "failure_reason"), ("sequence", "failure_sequence")] {
                let value = match failure.get(field) {
                    Some(Value::String(value)) => Some(super::task_failures::php_trim(value)).filter(|value| !value.is_empty()).map(Value::from),
                    value => value.filter(|value| value.is_i64()).cloned(),
                };
                match value {
                    Some(value) => fields.insert(target.into(), value),
                    None => fields.remove(target),
                };
            }
            if promoted_refusal {
                payload[super::continuations::REFUSAL_FIELD] = json!({
                    "reason": super::continuations::PROMOTED_BUILD_UNAVAILABLE,
                    "workflow_task_attempt": DB::number(&task, "attempt_count")?,
                    "recorded_at": super::cooperative::timestamp(failed_at),
                });
            }
            // Since when no worker could replay the run, until a try gets past it.
            let blocked_since = match DB::optional_instant(&task, "blocked_since")? {
                since if blocked => since.or(Some(failed_at)),
                _ => None,
            };
            Self::query("UPDATE workflow_tasks SET status='failed',lease_expires_at=NULL,last_error=$1,payload=$2,blocked_since=$3,updated_at=$4 WHERE id=$5")
                .bind(message).bind(DB::document(&payload)).bind(DB::optional_time(blocked_since)).bind(DB::bind_time(failed_at))
                .bind(task_id).execute(&mut *tx).await?;
            // Another turn takes the place of this one's retry. An update's
            // task doesn't, because it doesn't run the workflow (Server #2063).
            let other = if update_task(&payload) {
                Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status IN ('ready','leased') ORDER BY id LIMIT 1")
                    .bind(&run_id).fetch_optional(&mut *tx).await?.map(|row| DB::string(&row, "id")).transpose()?
            } else {
                Self::ready_turn(&mut tx, &run_id).await?
            };
            let mut next_task_id = None;
            if other.is_none() || turn.is_some() {
                // Server #1811: a failed update task that waits behind the
                // run's pending workflow task closes its turn, which recorded
                // nothing, instead of handing it to its retry. Otherwise the
                // pending task could never claim, and the retry would fail on
                // the same unconsumed resolution every time.
                if let Some(ordinal) = turn
                    && update_task(&payload)
                    && Self::update_waits_behind_wake(&mut *tx, &run_id, task_id).await?
                {
                    use super::workflow_turns::{CLAIM_CURSOR_KEY, CLAIM_ORDINAL, CLAIM_SNAPSHOT};
                    if let Some(map) = payload.as_object_mut() {
                        for key in [CLAIM_ORDINAL, CLAIM_SNAPSHOT, CLAIM_CURSOR_KEY] {
                            map.remove(key);
                        }
                    }
                    Self::advance_workflow_turn(&mut tx, &run_id, ordinal, task_id).await?;
                }
                // Server #2016: a promoted-build refusal backs off like any
                // other fault. Retrying it at once only replays the same
                // refusal until an operator promotes a build, and a promotion
                // makes the parked retry available at once
                // (`wake_promoted_build_refusals`).
                let pause = super::task_failures::fault_delay_ms(&run_id, faults, blocked);
                // As PHP in poll mode, a task is dispatched to pollers when it is offered.
                Self::query("UPDATE workflow_tasks SET status='ready',available_at=$1,leased_at=NULL,lease_owner=NULL,\
                    sticky_worker_id=NULL,sticky_until=NULL,sticky_replay_mode=NULL,sticky_claimed_at=NULL,\
                    lost_lease_count=0,last_lease_lost_at=NULL,last_dispatched_at=$2,last_dispatch_attempt_at=$3,ready_origin_at=$4,payload=$5 WHERE id=$6")
                    .bind(DB::bind_time(failed_at + chrono::Duration::milliseconds(pause)))
                    .bind(DB::bind_time(failed_at)).bind(DB::bind_time(failed_at)).bind(DB::bind_time(failed_at))
                    .bind(DB::document(&payload)).bind(task_id).execute(&mut *tx).await?;
                next_task_id = Some(task_id);
                if update_task(&payload) && Self::updates_held(&mut tx, &run_id).await? {
                    Self::retire_held_updates(&mut tx, &run_id).await?;
                    next_task_id = None;
                }
            } else if let Some(other) = other.filter(|_| !update_task(&payload)) {
                // The run has another turn: one that something woke while this
                // try ran, or one that waits for its own next try. It takes
                // over what is known about the failing run.
                let row = Self::query("SELECT payload,blocked_since FROM workflow_tasks WHERE id=$1").bind(&other).fetch_one(&mut *tx).await?;
                let mut carried = DB::document_row(&row, "payload")?;
                let blocked_since = blocked_since.map(|since| DB::optional_instant(&row, "blocked_since").map(|first| first.map_or(since, |first| first.min(since)))).transpose()?;
                carried[super::task_failures::CONSECUTIVE_FAULTS] = json!(faults.max(super::task_failures::next_fault_count(&carried)));
                for field in ["failure_type", "failure_reason", "failure_sequence"] {
                    carried[field] = payload[field].clone();
                }
                Self::query("UPDATE workflow_tasks SET payload=$1,last_error=$2,blocked_since=$3 WHERE id=$4")
                    .bind(DB::document(&carried)).bind(message).bind(DB::optional_time(blocked_since)).bind(&other).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            self.wake.notify_waiters();
            return Ok(
                json!({"task_id":task_id,"workflow_task_attempt":body["workflow_task_attempt"],
                "outcome":"failed","recorded":true,"reason":null,"next_task_id":next_task_id}),
            );
        }
        // `acknowledgeWorkflowTaskWaitingForHistory` completes a signal task
        // through the bridge, which records its signal as applied.
        if let Some(resolved) = Self::signal_behind_selection(&mut tx, &run_id, &task).await? {
            let response = Self::release_signal_behind_selection(&mut tx, &run_id, &task, &body["workflow_task_attempt"], resolved).await?;
            tx.commit().await?;
            self.wake.notify_waiters();
            return Err(super::RuntimeError::Protocol { status: StatusCode::CONFLICT, response });
        }
        let confirmation = super::condition_resolution_clock::confirmation(Some(&body))?;
        let selection_winner =
            Self::apply_task_inputs(&mut tx, &run_id, task_id, &task, transition_codec, false, &[], signal, Some(&body)).await?;
        if let Some(handle) = selection_handle {
            Self::record_child_selection_await(&mut tx, &run_id, task_id, handle).await?;
        } else if let Some(winner) = selection_winner {
            // This turn saw the pending input. Give the worker a turn that
            // can replay the winner recorded by the acknowledgement.
            Self::selection_resume(&mut tx, &run_id, &DB::string(&run, "queue")?, json!({}), &winner, true).await?;
        }
        payload["waiting_for_history_acknowledged"] = json!(true);
        tx.summary_changed(&run_id);
        payload["waiting_for_history_message"] = json!(message);
        if !kind.is_empty() {
            payload["waiting_for_history_failure_type"] = json!(kind);
        }
        Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL,payload=$1 WHERE id=$2")
            .bind(DB::document(&payload)).bind(task_id).execute(&mut *tx).await?;
        Self::query("UPDATE workflow_runs SET status='waiting',last_progress_at=$1 WHERE id=$2")
            .bind(DB::bind_time(now()))
            .bind(&run_id)
            .execute(&mut *tx)
            .await?;
        // PHP releases the run and schedules its next message together.
        Self::enqueue_next_message(&mut tx, &run_id, &DB::string(&run, "queue")?, HeldWaits::Scoped).await?;
        // A stop receipt that arrived during this claim wakes the scope
        // delivery the claim held.
        Self::resume_scope_activity_wait_after_claim(&mut tx, &run_id, DB::optional_instant(&task, "leased_at")?).await?;
        if payload["resume_source_kind"] == "workflow_signal" {
            Self::enqueue_condition_evaluation(&mut tx, &run_id, &DB::string(&run, "queue")?, task_id, false).await?;
        }
        if let Some(wait_id) = confirmation {
            Self::enqueue_confirmed_condition_replay(&mut tx, &run_id, &DB::string(&run, "queue")?, wait_id).await?;
        }
        if let Some(ordinal) = turn {
            Self::advance_workflow_turn(&mut tx, &run_id, ordinal, task_id).await?;
        }
        let next = Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready' ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(&run_id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| DB::string(&row, "id"))
            .transpose()?;
        tx.commit().await?;
        self.wake.notify_waiters();
        Ok(
            json!({"task_id":task_id,"workflow_task_attempt":body["workflow_task_attempt"],
            "outcome":"waiting_for_history","recorded":true,"reason":null,"next_task_id":next}),
        )
    }

    /// A workflow task completion, or with `checkpoint` a cancellation scope
    /// prefix checkpoint: the same validation and Server guards, then Core's
    /// checkpoint instead of the completion (`mutateWorkflowTaskCommands`).
    ///
    /// Not an `async fn`: the completion's future is built and boxed here,
    /// so neither this call nor its callers hold it in a poll frame (debug
    /// test threads have 2 MiB stacks).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn complete_or_checkpoint<'a>(
        &'a self,
        task_id: &'a str,
        body: Value,
        transition_codec: Arc<Semaphore>,
        external: super::external_resolution::PreparedCommands,
        worker: Option<super::runtime_credentials::Principal>,
        polling: super::carried_polls::Config<'a>,
        limits: super::memo_limits::StructuralLimits,
        checkpoint: Option<&'a super::scope_checkpoint::Checkpoint>,
        signal: Option<&'a super::signal_payloads::ResolvedSignal>,
    ) -> super::group_commit::BoxedTurn<'a, Value> {
        // MySQL group commit (Server #1683): an ordinary completion with no
        // external payload or resolved signal can share its commit.
        // Its carriers are admitted before it queues; one that cannot be
        // admitted takes the ordinary path, which refuses in the usual order.
        if self.grouped_transitions.is_some() && checkpoint.is_none() && signal.is_none() && external.is_empty() {
            return Box::pin(async move {
                match self.admit_completion_carriers(&body, polling).await {
                    Ok(carriers) => {
                        let turn = super::group_commit::WorkflowTaskTurn { task_id: task_id.to_owned(), body,
                            transition_codec, worker, limits, carriers };
                        self.submit_grouped(super::group_commit::Turn::WorkflowTask(turn),
                            super::group_commit::Polling::of(polling)).await
                    }
                    Err(_) => self.complete_ordinarily(task_id, body, transition_codec, external, worker, polling,
                        limits, None, None).await,
                }
            });
        }
        self.complete_ordinarily(task_id, body, transition_codec, external, worker, polling, limits, checkpoint, signal)
    }

    /// [`complete_or_checkpoint`](Self::complete_or_checkpoint)'s ordinary
    /// transition, built and boxed here.
    #[allow(clippy::too_many_arguments)]
    fn complete_ordinarily<'a>(
        &'a self,
        task_id: &'a str,
        body: Value,
        transition_codec: Arc<Semaphore>,
        external: super::external_resolution::PreparedCommands,
        worker: Option<super::runtime_credentials::Principal>,
        polling: super::carried_polls::Config<'a>,
        limits: super::memo_limits::StructuralLimits,
        checkpoint: Option<&'a super::scope_checkpoint::Checkpoint>,
        signal: Option<&'a super::signal_payloads::ResolvedSignal>,
    ) -> super::group_commit::BoxedTurn<'a, Value> {
        use futures_util::FutureExt;
        Box::pin(self.complete_or_checkpoint_in(task_id, body, transition_codec, external, worker, polling,
            limits, checkpoint, signal, None, None, false, None).map(|result| result.map(|(_, answer)| answer)))
    }

    /// The checks that put a completed task back behind the run's next turn,
    /// and the answer for its worker. Nothing of the completion is recorded.
    ///
    /// Not an `async fn`, like
    /// [`complete_or_checkpoint`](Self::complete_or_checkpoint): the
    /// completion's own poll frame is the largest there is.
    fn release_behind_turn<'a>(
        tx: &'a mut Transaction<'_, DB>, run: &'a DB::Row, task: &'a DB::Row, attempt: &'a Value, commands: &'a [Value], deferred: bool,
    ) -> super::group_commit::BoxedTurn<'a, Option<Value>> {
        Box::pin(async move {
            let run_id = DB::string(run, "id")?;
            let refused = |reason| if deferred { Err(refuse(StatusCode::CONFLICT, reason)) } else { Ok(()) };
            // Server #1811: an update completed at a wait that resolved after
            // the history its task was delivered is not recorded. The task
            // returns to polling, behind the run's pending workflow task, and
            // its worker applies the update again against the newer history.
            if commands.iter().any(|command| command["type"] == "complete_update")
                && let Some(resolved) = Self::update_behind_wake(tx, &run_id, task).await?
            {
                refused(super::updates::QUEUED_BEHIND_WAKE)?;
                return Self::release_update_behind_wake(tx, &run_id, task, attempt, resolved).await.map(Some);
            }
            // Server #2063: likewise an update completed after the run's
            // cancellation was requested.
            if let Some(response) = Self::release_update_behind_cancellation(tx, run, task, attempt, commands).await? {
                refused(super::updates::QUEUED_BEHIND_WAKE)?;
                return Ok(Some(response));
            }
            // The cancellation was requested while the worker ran this task,
            // and a command of it can't follow the request. The worker has
            // nothing left to do with the task, so it is delivered again at
            // once, with the request. A claim that carried the request keeps
            // its lease: its cleanup would write the same command again.
            if !deferred
                && Self::cancellation_request(run)?.is_some()
                && DB::document_row(task, "payload")?[super::cooperative::CLAIM_KEY]["carried_cancellation"].is_null()
                && let Some(reason) = refused_under_request(commands, Self::request_movable(tx, run).await?)
            {
                return Self::release_behind_request(tx, &run_id, task, attempt, reason).await.map(Some);
            }
            // Server #1875: likewise a signal applied to a selection that
            // another member won after the history its task was delivered.
            if let Some(resolved) = Self::signal_behind_selection(tx, &run_id, task).await? {
                refused(super::updates::SIGNAL_BEHIND_SELECTION)?;
                return Self::release_signal_behind_selection(tx, &run_id, task, attempt, resolved).await.map(Some);
            }
            Ok(None)
        })
    }

    /// Reuse the ordinary completion validators and mutations while the
    /// caller retains the enclosing atomic transition (Server #1078).
    ///
    /// With `grouped` (Server #1683), `transaction` is a group-commit
    /// member's savepoint and the completion keeps every ordinary rule: the
    /// deadline close, timeout cleanup and SDK behavior flags. It hands the
    /// transaction back instead of committing it, or `None` for a replay,
    /// which keeps nothing.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_or_checkpoint_in<'tx>(
        &self,
        task_id: &str,
        body: Value,
        transition_codec: Arc<Semaphore>,
        external: super::external_resolution::PreparedCommands,
        worker: Option<super::runtime_credentials::Principal>,
        polling: super::carried_polls::Config<'_>,
        limits: super::memo_limits::StructuralLimits,
        checkpoint: Option<&super::scope_checkpoint::Checkpoint>,
        signal: Option<&super::signal_payloads::ResolvedSignal>,
        transaction: Option<Transaction<'tx, DB>>,
        continuation_after: Option<i64>,
        grouped: bool,
        admitted: Option<super::carried_polls::Carriers>,
    ) -> Result<(Option<Transaction<'tx, DB>>, Value)> {
        use super::sdk_behavior_flags as flags;

        let protocol = polling.protocol;
        let transition_codec_for_streams = transition_codec.clone();
        let mut body = body;
        // Transport poll identities do not change the authored completion
        // receipt. Repeating a completion never dispatches another task.
        let activity_poll = if checkpoint.is_none() {
            body.as_object_mut().and_then(|fields| fields.remove("activity_poll"))
        } else { None };
        let workflow_poll = if checkpoint.is_none() {
            body.as_object_mut().and_then(|fields| fields.remove("workflow_poll"))
        } else { None };
        // Server #1181: asking for the history tail does not change the
        // authored completion receipt either.
        let tail = if checkpoint.is_none() {
            let member = body.as_object_mut().and_then(|fields| fields.remove("continuation_tail"));
            super::continuation_tail::parse(member.as_ref(), &body)?
        } else { None };
        let sdk_flags = flags::proposal(&body, self.workflow_turn_mode.reads_sdk_behavior_flags()
            && protocol == Some(super::workflow_turns::PROTOCOL_VERSION) && checkpoint.is_none() && (grouped || transaction.is_none()))?;
        // A confirmation or a flag activation can advance a turn on its own.
        // Checkpoints still require commands of their own.
        let confirmation = super::condition_resolution_clock::confirmation(Some(&body))?;
        let commands = body["commands"]
            .as_array()
            .filter(|commands| !commands.is_empty() || (checkpoint.is_none() && (confirmation.is_some() || !sdk_flags.is_empty())))
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_commands"))?;
        let selection_handle = body.get("selection_handle");
        let selection_waiting = if let Some(handle) = selection_handle {
            let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_child_selection_await");
            let authored = super::selections::ChildSelectionAwait::parse(handle).ok_or_else(invalid)?;
            if checkpoint.is_some() || (authored.waiting && commands.iter().any(is_terminal)) {
                return Err(invalid());
            }
            authored.waiting
        } else {
            false
        };
        let partial_occurrences = super::workflow_failures::validate_batch(commands)?;
        // Validate the entire batch before mutation. Unknown commands and
        // options cannot be silently accepted as unsupported durable effects.
        for (index, command) in commands.iter().enumerate() {
            // `cancellation_scope_id` is checked by the scope admission guard
            // after ownership, before PHP's normalizer reads field scopes.
            // Native records activity, timer and child membership
            // (Server #1800), and signal and condition wait membership
            // (Server #1808).
            let unscoped;
            let authored = command;
            let scoped = command.get("cancellation_scope_id").is_some();
            let command = if scoped {
                let mut stripped = command.clone();
                if let Some(fields) = stripped.as_object_mut() {
                    fields.remove("cancellation_scope_id");
                    // A shielded scoped timer's cleanup proof is admitted
                    // with its scope (Server #1808).
                    if command["type"] == "start_timer" {
                        fields.remove("cancellation_cleanup");
                    }
                }
                unscoped = stripped;
                &unscoped
            } else {
                command
            };
            // The command normalizer's field scopes and value rules, with
            // PHP's messages, before native's own refusals. A local activity
            // record meets the normalizer after the ownership guards, as in PHP.
            if command["type"] != super::local_activities::COMMAND {
                super::completion_rules::normalizer_checks(index, command)?;
            }
            let command_type = text(command, "type")?;
            // A non-member command naming a scope is refused by the admission
            // guard after ownership, before PHP reads its payload.
            if scoped
                && matches!(command_type, "fail_workflow" | "complete_workflow" | "continue_as_new" | "record_version_marker"
                    | "record_side_effect" | "upsert_search_attributes" | "upsert_memo" | "complete_update" | "fail_update")
            {
                continue;
            }
            match command_type {
                "record_local_activity" => {}
                "fail_workflow" => {
                    super::workflow_failures::validate(command)?;
                }
                "complete_workflow" => {
                    reject_fields(command, &["type", "result"])?;
                    if !external.contains_key(&(index, "result")) {
                        envelope(command, "result")?;
                    }
                }
                "continue_as_new" => {
                    let protected = external.get(&(index, "arguments")).is_some_and(|payload| payload.protected);
                    super::continuations::validate(command, protocol, protected)?;
                }
                "schedule_activity" => {
                    super::selections::fields(
                        command,
                        &[
                            "type",
                            "activity_type",
                            "arguments",
                            "connection",
                            "queue",
                            "worker_session",
                            "retry_policy",
                            "start_to_close_timeout",
                            "schedule_to_start_timeout",
                            "schedule_to_close_timeout",
                            "heartbeat_timeout",
                            "cancellation_policy",
                        ],
                    )?;
                    text(command, "activity_type")?;
                    if !external.contains_key(&(index, "arguments")) {
                        envelope(command, "arguments")?;
                    }
                    super::activity_failures::retry_policy(command)?;
                }
                "start_child_workflow" => {
                    let protected = external.get(&(index, "arguments")).is_some_and(|payload| payload.protected);
                    super::children::validate_child(command, protected)?;
                }
                "start_timer" => {
                    super::selections::fields(command, &["type", "delay_seconds"])?;
                    timer_deadline(command)?;
                }
                super::selection_cancellation::COMMAND => {
                    super::selection_cancellation::validate(command)?;
                }
                "record_version_marker" => {
                    version_marker_payload(command)?;
                }
                "record_side_effect" => {
                    reject_fields(command, &["type", "result", "payload_codec", "workflow_stream"])?;
                    side_effect_result(command, external.get(&(index, "result")))?;
                    // Server #1870: a stream directive commits with its side effect.
                    super::workflow_streams::directive(command)?;
                }
                "upsert_search_attributes" => {
                    reject_fields(command, &["type", "attributes", "attribute_types"])?;
                    super::search_attribute_upserts::validate_shape(command, index)?;
                }
                "upsert_memo" => {
                    reject_fields(command, &["type", "entries"])?;
                    envelope(command, "entries")?;
                    if !super::memos::UPDATES_SUPPORTED {
                        return Err(super::RuntimeError::Protocol {
                            status: StatusCode::CONFLICT,
                            response: json!({"reason":"workflow_memo_updates_unavailable",
                                "command_type":"upsert_memo","recorded":false}),
                        });
                    }
                }
                "open_condition_wait" => {
                    // Server #1142: a condition wait may be an all() member.
                    super::selections::fields(
                        command,
                        &[
                            "type",
                            "condition_key",
                            "condition_definition_fingerprint",
                            "condition_wait_occurrence_id",
                            "timeout_seconds",
                            "deadline_policy",
                            "condition_wait_timeout_budget_seconds",
                            super::wait_timeouts::CONDITION_INPUT_ORDER_FIELD,
                            super::condition_resolution_clock::POLICY,
                        ],
                    )?;
                    if command
                        .get("condition_wait_occurrence_id")
                        .is_some_and(|value| !value.is_null() && !value.is_string())
                    {
                        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
                    }
                    // `normalizeOpenConditionWaitCommand`: the key and the
                    // definition fingerprint are optional strings, of any form.
                    super::wait_timeouts::timeout_for(command, "invalid_condition_timeout")?;
                    super::wait_timeouts::occurrence_deadline(command)?;
                    super::wait_timeouts::validate_condition_input_order(command)?;
                    super::condition_resolution_clock::validate_open(authored)?;
                }
                super::external_signals::COMMAND => {
                    super::external_signals::validate(command)?;
                }
                // Server #1746: not advertised until every handler kind runs.
                super::service_calls::authored::COMMAND => {
                    super::service_calls::authored::validate(index, command)?;
                }
                super::cancellation_scopes::REQUEST_COMMAND => {
                    super::cancellation_scopes::request_command(command)?;
                }
                super::wait_timeouts::RESOLVE_CONDITION_WAIT => {
                    reject_fields(command, &["type", "condition_wait_id", "satisfied", "input_receipt_sequence", "competing_resolution_event_id"])?;
                    super::wait_timeouts::ConditionDecision::parse(command)?;
                }
                "open_signal_wait" => {
                    super::selections::fields(command, &["type", "signal_name", "timeout_seconds"])?;
                    text(command, "signal_name")?;
                    super::wait_timeouts::timeout(command)?;
                }
                "complete_update" => {
                    reject_fields(command, &["type", "update_id", "result"])?;
                    text(command, "update_id")?;
                    // A verified reference, protected or not, as on
                    // `complete_workflow` (Server #1802).
                    if !external.contains_key(&(index, "result")) {
                        envelope(command, "result")?;
                    }
                }
                "fail_update" => {
                    super::updates::update_failure(command)?;
                }
                _ => {
                    return Err(refuse(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "unsupported_workflow_command",
                    ));
                }
            }
        }
        // Carriers a queued turn admitted before its turn (Server #1683).
        let carriers = if let Some(admitted) = admitted {
            admitted
        } else if activity_poll.is_some() || workflow_poll.is_some() {
            let owner = text(&body, "lease_owner")?;
            if super::carried_polls::paired_owners_match(activity_poll.as_ref(), workflow_poll.as_ref(), owner) {
                (self.admit_activity_carrier(activity_poll, owner, protocol).await?,
                    self.admit_workflow_carrier(workflow_poll, owner, polling).await?)
            } else { (None, None) }
        } else { (None, None) };
        let (activity_poll, workflow_poll) = carriers;
        debug_assert!(!grouped || transaction.is_some(), "a grouped completion stages on its member");
        let deferred = transaction.is_some() && !grouped;
        let mut tx = match transaction { Some(tx) => tx, None => self.begin().await? };
        let task = self.task_row(&mut tx, task_id).await?;
        if DB::string(&task, "task_type")? != "workflow" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        // A completion that differs from the recorded one, or follows a
        // waiting acknowledgement, comes from a lost claim: the guard refuses
        // it with the fields a worker uses to recognize that.
        // A checkpoint has no completion receipt to replay.
        let replay = checkpoint.is_none() && match Self::duplicate_receipt(&task, &body) {
            Err(super::RuntimeError::Refused {
                reason: "conflicting_completion" | "task_not_leased",
                ..
            }) => false,
            other => other?,
        };
        if replay {
            let run_id = DB::string(&task, "workflow_run_id")?;
            let receipt = DB::optional_document_row(&task, "receipt")?.unwrap_or_default();
            let completion = &receipt[COMPLETION_RECEIPT];
            let created = completion.get("created_task_ids").cloned().unwrap_or_else(|| json!([]));
            let run_status = match completion["run_status"].as_str() {
                Some(original) => original.to_owned(),
                None => Self::read_run_status(&mut tx, &run_id).await?,
            };
            let mut response = json!({"task_id": task_id, "run_id": run_id, "run_status": run_status, "workflow_task_attempt": body["workflow_task_attempt"],
                "outcome": "completed", "recorded": false, "reason": "already_completed", "created_task_ids": created});
            for field in ["carried_workflow_task_turn", flags::RECEIPT_ACTIVATION] {
                if let Some(value) = completion.get(field) {
                    response[field] = value.clone();
                }
            }
            // The original tail is not kept, so the worker does not speculate
            // on the activity that completion leased.
            if let Some(request) = tail {
                response["continuation_tail"] = super::continuation_tail::Tail::Omitted {
                    after_sequence: request.after_sequence, reason: super::continuation_tail::UNAVAILABLE }.answer();
            }
            return Ok((deferred.then_some(tx), response));
        }
        Self::workflow_task_guard(&mut tx, &task, &body, self.worker_stale_after_seconds)
            .await
            .map_err(|error| Self::not_recorded(&task, &body, error))?;
        // An exact recorded completion can be replayed above after flag authoring
        // is disabled. Only a new completion needs permission to author flags.
        if body.get(flags::PROPOSAL).is_some() && !self.workflow_turn_mode.sdk_behavior_flag_authoring() {
            return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_unavailable"));
        }
        // Server #1784: only the live registration that acknowledged the
        // reader, and made this claim, may author. A flag recorded by any
        // other worker could reach a successor that can't read it.
        // A claim outside a logical turn has nowhere to record a flag.
        if !sdk_flags.is_empty() {
            let claimed = DB::document_row(&task, "payload")?;
            if claimed.get(super::workflow_turns::CLAIM_ORDINAL).is_none() {
                return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flags_unavailable"));
            }
            if !self.sdk_flag_claim_reader_current(&mut tx, &claimed, text(&body, "lease_owner")?).await? {
                return Err(refuse(StatusCode::CONFLICT, flags::AUTHOR_NOT_READER));
            }
        }
        // Workflow-turn workers can use a later protocol for an implicit inherited continuation.
        // An explicit build target still requires the capability on the current registration.
        if super::continuations::target_build_protocol(protocol)
            && commands.iter().any(|command| {
                command["type"] == "continue_as_new" && command.get("target_build").is_some()
            })
        {
            Self::require_target_build_registration(&mut tx, &task, text(&body, "lease_owner")?).await?;
        }
        // PHP admits cancellation scopes before it guards worker-session
        // commands, and guards both before validating streams.
        Box::pin(Self::cancellation_scope_admission(&mut tx, &task, &body, commands, protocol)).await?;
        self.guard_worker_session_commands(&mut tx, &task, task_id, &body, protocol, commands).await?;
        // .github#232: explicit group failure policies, before anything changes.
        self.guard_parallel_group_policies(&mut tx, &task, commands).await?;
        // `MessageStreamService::validateCompletion`, before anything changes.
        let streams = super::message_streams::Completion::of(&body);
        let stream_instance = Self::run_columns(&mut tx, &DB::string(&task, "workflow_run_id")?,
            "SELECT workflow_instance_id FROM workflow_runs WHERE id=$1").await?;
        let stream_instance = DB::string(&stream_instance, "workflow_instance_id")?;
        if !streams.is_empty() {
            self.validate_stream_completion(&mut tx, &stream_instance, &DB::string(&task, "workflow_run_id")?, &streams)
                .await?;
        }
        // `childCancellationPolicyGuard`: a child that requests cancellation
        // on parent close, or propagates the parent's cancellation, needs a
        // cooperative worker's claim and a protocol 1.20 request.
        let mut cooperative_child = false;
        for command in commands.iter().filter(|command| command["type"] == "start_child_workflow") {
            cooperative_child |= super::children::policies(command)?.cooperative();
        }
        if cooperative_child {
            Self::cancellation_policy_guard(&task, task_id, &body, protocol, false, "child_cancellation_policy_not_supported",
                "Use a runtime with child cancellation policies and a claim from a cooperative worker on protocol 1.20 or newer.")?;
        }
        // `guardRemoteActivityCancellationPoliciesAvailable`: an explicit
        // activity cancellation policy, any value, needs protocol 1.20 and a
        // cooperative claim (Server #958).
        if commands.iter().any(|command| command["type"] == "schedule_activity" && !command["cancellation_policy"].is_null()) {
            Self::cancellation_policy_guard(&task, task_id, &body, protocol, true, "activity_cancellation_policy_not_supported",
                "Use a runtime with remote activity cancellation policies and a cooperative worker claim on protocol 1.20 or newer.")?;
            // The normalizer: a remote activity abandoned on cancellation
            // outlives its run only until its own finite schedule-to-close
            // deadline (Server #971).
            let mut errors = vec![];
            for (index, command) in commands.iter().enumerate() {
                if command["type"] == "schedule_activity" && command["cancellation_policy"] == "abandon"
                    && !command["schedule_to_close_timeout"].as_i64().is_some_and(|timeout| timeout >= 1)
                {
                    errors.push((format!("commands.{index}.schedule_to_close_timeout"),
                        vec!["An abandoned remote activity requires a finite schedule_to_close_timeout.".to_owned()]));
                }
            }
            if let Some(error) = super::laravel_validation::failure_messages(errors) {
                return Err(error);
            }
        }
        // `guardPortableWorkerAffinityCompletion`, then the normalizer's
        // local activity rules inside the transaction.
        let mut local = std::collections::BTreeMap::new();
        let mut exceptions = std::collections::BTreeMap::new();
        if commands.iter().any(|command| command["type"] == super::local_activities::COMMAND) {
            Self::guard_local_activities(&mut tx, self.namespace.as_ref(), &task, &body, protocol).await?;
            local = super::local_activities::normalize(commands, protocol, &external)?;
            exceptions = super::local_activities::exceptions(&local, transition_codec.clone()).await?;
        }
        let sticky_metrics = if body.get("sticky_cache").is_some_and(|claim| !claim.is_null()) {
            Some(Self::guard_sticky_cache(&mut tx, self.namespace.as_ref(), &task, &body, protocol, &stream_instance).await?)
        } else {
            None
        };
        if let Some(checkpoint) = checkpoint {
            // Server #994: Core's refused checkpoint for a run that closed
            // after the guard is the same not-recorded receipt.
            let identity = (DB::string(&task, "id")?, DB::string(&task, "workflow_run_id")?, DB::string(&task, "status")?);
            let (receipt_task, receipt_run, receipt_status) = &identity;
            let attempt = body["workflow_task_attempt"].clone();
            // Boxed: the checkpoint's own state stays off the completion's
            // stack frame.
            return Box::pin(self
                .checkpoint_prefix(tx, task, &body, commands, checkpoint, transition_codec, &external, &local, &exceptions, limits, signal, &partial_occurrences))
                .await
                .map(|answer| {
                    super::workflow_task_guard::not_recorded_answer(answer, receipt_task, &attempt, receipt_run, receipt_status)
                })
                .map_err(|error| {
                    super::workflow_task_guard::not_recorded(error, receipt_task, &attempt, receipt_run, receipt_status)
                }).map(|answer| (None, answer));
        }
        // `parseCommands`: at most one terminal command, anywhere in the
        // batch. It applies after every other command.
        if commands.iter().filter(|command| is_terminal(command)).count() > 1 {
            return Err(refuse(StatusCode::CONFLICT, "invalid_commands"));
        }
        let run_id = DB::string(&task, "workflow_run_id")?;
        let run = Self::active_run(&mut tx, &run_id)
            .await
            .map_err(|error| Self::not_recorded(&task, &body, error))?;
        // A boundary past the run's history has no tail to continue it.
        if let Some(request) = tail
            && request.after_sequence > DB::number(&run, "last_history_sequence")?
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_continuation_tail"));
        }
        // `timeoutIfDeadlineExpired`: published PHP applies a run's deadlines
        // when one of its workflow tasks completes, and closes the run.
        let mut tx = if deferred {
            // A nested completion cannot commit a deadline close independently
            // of its activity result. The outer request visibly fails instead.
            if [DB::optional_instant(&run, "execution_deadline_at")?, DB::optional_instant(&run, "run_deadline_at")?]
                .into_iter().flatten().any(|deadline| deadline <= now()) {
                return Err(refuse(StatusCode::CONFLICT, "continuation_run_deadline_expired"));
            }
            tx
        } else {
            self.close_expired_run(tx, &run, &task, &body["workflow_task_attempt"]).await?
        };
        if let Some(response) = Self::release_behind_turn(&mut tx, &run, &task, &body["workflow_task_attempt"], &commands, deferred).await? {
            tx.commit().await?;
            self.wake.notify_waiters();
            return Err(super::RuntimeError::Protocol { status: StatusCode::CONFLICT, response });
        }
        // Server #1201: a completion that first notices the work deadline
        // enters timeout cleanup before its commands apply, so the outcome
        // does not depend on whether the idle wake ran first.
        let run = if !deferred && self.enter_timeout_cleanup(&mut tx, &run, now()).await? {
            Self::run_row(&mut tx, &run_id).await?
        } else {
            run
        };
        // Workflow #930: the deadline close above is never metered. Before
        // the worker's first write, its local activities' exact events and
        // rows (other commands at one event) must fit the limits; then the
        // rest of the completion runs under the history meter.
        let (mut events, mut rows) = if sdk_flags.is_empty() { (0usize, 0usize) } else { (1, 2) };
        for index in 0..commands.len() {
            let (command_events, command_rows) = match local.get(&index) {
                Some(record) => record.budget(),
                None => (super::history_meter::MIN_COMMAND_HISTORY_EVENTS, 2 * super::history_meter::MIN_COMMAND_HISTORY_EVENTS),
            };
            events = events.saturating_add(command_events);
            rows = rows.saturating_add(command_rows);
        }
        let over = |limit: Option<usize>, used: usize| limit.filter(|limit| *limit > 0 && used > *limit).map(|limit| (used, limit));
        if let Some((kind, (used, limit))) = over(limits.history_events, events).map(|over| ("history_transaction_size", over))
            .or_else(|| over(limits.history_rows, rows).map(|over| ("history_transaction_rows", over)))
        {
            // Beyond PHP's fields, the limit met and the counted value
            // (.github#228).
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"task_id": task_id, "workflow_task_attempt": body["workflow_task_attempt"], "outcome": "completed",
                    "recorded": false, "run_id": run_id, "run_status": null, "created_task_ids": [],
                    "reason": "completion_budget_exceeded", "limit_kind": kind, "current_value": used, "configured_limit": limit,
                    "message": format!("Structural limit exceeded: {kind}: this workflow task completion would write at least {used} {} in one transaction (limit {limit}).",
                        if kind == "history_transaction_size" { "history events" } else { "rows" })}),
            });
        }
        tx.meter = Some(super::history_meter::Meter::new(&limits, task_id, &body["workflow_task_attempt"]));
        if let Some(after) = continuation_after {
            // The enclosing activity result is part of this same history
            // transaction, so it consumes the same event/row/byte budget. A v2
            // continuation remembered exactly those events as it wrote them
            // (Server #1181); otherwise they are read back.
            let remembered = tx.remembered_events.take().filter(|events| {
                i64::try_from(events.len()).ok().and_then(|count| after.checked_add(count))
                    .is_some_and(|last| tx.history_sequences.get(&run_id) == Some(&last))
            });
            match remembered {
                Some(events) => {
                    for (event_type, payload) in &events {
                        tx.charge_event(event_type, payload)?;
                    }
                }
                None => {
                    let prior = Self::query("SELECT event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 ORDER BY sequence")
                        .bind(&run_id).bind(after).fetch_all(&mut *tx).await?;
                    for event in prior {
                        tx.charge_event(&DB::string(&event, "event_type")?, &DB::document_row(&event, "payload")?)?;
                    }
                }
            }
        }
        let task_payload = DB::document_row(&task, "payload")?;
        let turn = task_payload[super::workflow_turns::CLAIM_ORDINAL].as_i64();
        let flag_writer = if sdk_flags.is_empty() {
            None
        } else {
            let unavailable = || refuse(StatusCode::CONFLICT, "sdk_behavior_flags_unavailable");
            let effective = flags::ids(&task_payload[flags::CLAIM_EFFECTIVE]).ok_or_else(unavailable)?;
            if !sdk_flags.is_disjoint(&effective) {
                return Err(refuse(StatusCode::CONFLICT, "sdk_behavior_flag_already_active"));
            }
            Some(turn.ok_or_else(unavailable)?)
        };
        // The commands a worker may write once the run holds a cancellation
        // request: cleanup, and the steps that can precede the wait at which
        // the workflow sees the cancellation (Server #2056). A local activity
        // ran inside this claim, so its report is fenced like the rest of the
        // batch: the claim's lease, and `active_run`'s refusal once the
        // cleanup deadline has passed
        // (Server #1821). Local activities cannot join a cancellation scope,
        // so a scope's cleanup records them at the root, as the engine does.
        // A request that wasn't delivered moves along when the run continues
        // as new (Server #2088).
        let request_moves = Self::request_movable(&mut tx, &run).await?;
        if Self::cancellation_request(&run)?.is_some()
            && let Some(reason) = refused_under_request(commands, request_moves)
        {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, reason));
        }
        // `validateCancellationScopeMembership` in the bridge's completion: a
        // prepared scope admits no new member, and an undelivered preparation
        // reserves its boundary for every command.
        let non_terminal: Vec<&Value> = commands.iter().filter(|command| !is_terminal(command)).collect();
        let (scope_refusal, mut sequence) = Self::cancellation_scope_completion_refusal(&mut tx, &run_id, &non_terminal, None).await?;
        if let Some(reason) = scope_refusal {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: super::cancellation_scopes::enveloped(json!({"task_id": task_id,
                    "workflow_task_attempt": body["workflow_task_attempt"], "outcome": "completed", "recorded": false,
                    "run_id": run_id, "run_status": DB::string(&run, "status")?, "created_task_ids": [], "reason": reason})),
            });
        }
        Self::validate_update_commands(&mut tx, &run_id, &task, commands).await?;
        let grouped_condition_repeats = Self::checked_grouped_condition_repeats(&mut tx, &run_id, commands, &partial_occurrences).await?;
        let continued_build = match commands.iter().find(|command| command["type"] == "continue_as_new") {
            Some(command) => Some(self.continued_build(&mut tx, &run, command, protocol).await?),
            None => None,
        };
        // Server #962: a run that captured no update contract at start binds
        // the completing worker's, once, with this accepted completion.
        Self::bind_update_contract(&mut tx, &task).await?;
        // The tasks this batch's commands create, in order, as PHP reports them.
        let mut created = Vec::new();
        let codec = transition_codec.clone();
        Self::apply_task_inputs(&mut tx, &run_id, task_id, &task, transition_codec, false, commands, signal, Some(&body)).await?;
        if let Some(handle) = selection_handle.filter(|_| !selection_waiting) {
            Self::record_child_selection_await(&mut tx, &run_id, task_id, handle).await?;
        }
        // Record inside the emitting turn, before any terminal command and
        // before a successor can claim the committed history. Later errors
        // roll this back along with the rest of the completion.
        let activation = if let Some(ordinal) = flag_writer {
            let position = Self::allocate_history_sequence(&mut tx, &run_id).await?;
            let payload = json!({"schema_version":1,"turn_sequence":ordinal,
                "effective_history_sequence":position,"added_sdk_behavior_flags":sdk_flags});
            Self::record_allocated(&mut tx, &run_id, position, flags::ACTIVATED, payload.clone(), Some(task_id), None, None, false).await?;
            Some(payload)
        } else {
            None
        };
        // Published parseCommands applies every other command first, whatever
        // the terminal command's position in the batch.
        let start_turn = std::sync::Mutex::new(None);
        let apply = Apply {
            codec: &codec,
            run: &*run,
            task: &task,
            task_id,
            run_id: &run_id,
            attempt: &body["workflow_task_attempt"],
            limits: &limits,
            external: &external,
            local: &local,
            exceptions: &exceptions,
            start_turn: &start_turn,
            grouped_condition_repeats: &grouped_condition_repeats,
            worker: worker.as_ref(),
        };
        let order = (0..commands.len())
            .filter(|index| !is_terminal(&commands[*index]))
            .chain((0..commands.len()).filter(|index| is_terminal(&commands[*index])));
        for index in order {
            let command = &commands[index];
            if command["type"] != super::local_activities::COMMAND {
                Self::write_local_activities(&mut tx).await?;
            }
            if command["type"] == "fail_workflow" {
                // Applied after the loop.
                continue;
            } else if command["type"] == "continue_as_new" {
                sequence += 1;
                if (request_moves || Self::cancellation_request(&run)?.is_none())
                    && Self::deliverable_signal(&mut tx, &run_id, task_payload["workflow_signal_id"].as_str()).await?
                {
                    Self::mark_run_waiting(&mut tx, &run_id).await?;
                } else {
                    let build = continued_build.as_ref().expect("resolved continue-as-new build");
                    let prepared = external.get(&(index, "arguments")).filter(|payload| payload.protected);
                    created.push(self.continue_run(&mut tx, &run, &task, command, sequence, build, prepared).await?);
                }
            } else if command["type"] != "complete_workflow" {
                self.apply_non_terminal(&mut tx, &apply, index, command, &mut sequence, &mut created)
                    .await
                    .map_err(|error| super::search_attribute_upserts::with_memo_commands(commands, error))?;
                // The completion leaves the run waiting on what it scheduled
                // or opened. A prefix checkpoint changes no run status:
                // Core's markRunWaiting runs only at completion.
                if matches!(
                    command["type"].as_str(),
                    Some("schedule_activity" | "start_timer" | "open_condition_wait" | "open_signal_wait")
                ) {
                    Self::mark_run_waiting(&mut tx, &run_id).await?;
                }
            } else {
                if Self::cancellation_request(&run)?.is_some() {
                    Self::finish_root_cancellation(&mut tx, &run, Some(&task)).await?;
                } else if Self::deliverable_signal(&mut tx, &run_id, task_payload["workflow_signal_id"].as_str()).await? {
                    // A signal committed after the worker read history: give
                    // it a turn before the close (Server 2.10.0).
                    Self::mark_run_waiting(&mut tx, &run_id).await?;
                } else {
                    // Core settles the run's open activities and timers before
                    // the terminal event (Server #1193, workflow#1117); open
                    // children follow their parent-close policies.
                    let output = match external.get(&(index, "result")) {
                        Some(prepared) => prepared.stored(),
                        None => envelope(command, "result")?,
                    };
                    let closed_at = now();
                    if let Some(prepared) = external.get(&(index, "result")) {
                        self.claim_external_in(&mut tx, &prepared.reference, &prepared.uri)
                            .await?;
                    }
                    Self::settle_closing_open_work(&mut tx, &run_id, task_id, closed_at).await?;
                    Self::append(
                        &mut tx,
                        &run_id,
                        "WorkflowCompleted",
                        json!({"output": wire(&output), "payload_codec": "avro", "task":Self::task_snapshot(&task)?}),
                        Some(task_id),
                        None,
                    )
                    .await?;
                    Self::query("UPDATE workflow_runs SET status='completed',closed_reason='completed',output=$1,closed_at=$2 WHERE id=$3")
                    .bind(&output).bind(DB::bind_time(closed_at)).bind(&run_id).execute(&mut *tx).await?;
                    Self::close_pending_updates(&mut tx, &run_id, Some(&task)).await?;
                    Self::enforce_parent_close_policies(&mut tx, &run, "completed", 0).await?;
                    Self::complete_child(&mut tx, &run, &output, closed_at).await?;
                }
            }
        }
        Self::write_local_activities(&mut tx).await?;
        if let Some(handle) = selection_handle.filter(|_| selection_waiting) {
            Self::record_child_selection_await(&mut tx, &run_id, task_id, handle).await?;
        }
        let failed = if let Some(command) = commands
            .iter()
            .find(|command| command["type"] == "fail_workflow")
        {
            Self::apply_workflow_failure(&mut tx, &run, &task, command).await?;
            Self::cancellation_request(&run)?.is_none()
        } else {
            false
        };
        // PHP clears a completed task's lease expiry and keeps its owner.
        Self::query("UPDATE workflow_tasks SET status=$1,lease_expires_at=NULL WHERE id=$2")
            .bind(if failed { "failed" } else { "completed" })
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        // Commands and failure handling have finished changing the run status.
        // The follow-up operations below only create tasks, under this same
        // transition, so they and the completion response can share the read.
        let mut run_status = Self::read_run_status(&mut tx, &run_id).await?;
        if Self::open_run_status(&run_status) {
            let queue = DB::string(&run, "queue")?;
            if let Some(successor) = Self::resume_undelivered_cancellation(&mut tx, &run_id, &task, &queue).await? {
                created.push(successor);
            }
            // Server #1683: one census decides which follow-up reads below
            // can find anything. Without a scope request or a stop receipt,
            // neither step below writes, and the message step takes the
            // census's answers.
            let leased_at = DB::optional_instant(&task, "leased_at")?;
            let messages = Self::follow_up_census(&mut tx, &run_id, task_id).await?.messages(leased_at.is_some());
            if messages.is_none() {
                if let Some(successor) = Box::pin(Self::scope_request_resume(&mut tx, &run_id, task_id, &queue)).await? {
                    created.push(successor);
                }
                if Self::resume_scope_activity_wait_after_claim(&mut tx, &run_id, leased_at).await?
                    && let Some(next) = Self::query("SELECT id FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='ready' ORDER BY created_at DESC,id DESC LIMIT 1")
                        .bind(&run_id).fetch_optional(&mut *tx).await?
                {
                    created.push(DB::string(&next, "id")?);
                }
            }
            // PHP reports the run's next message task with the tasks the
            // commands created. A signal a scope's fence kept on its wait
            // gets its task here (Server #1882).
            let attempted = task_payload["workflow_signal_id"].as_str().or_else(|| task_payload["resume_source_id"].as_str())
                .filter(|signal| !signal.is_empty());
            if let Some(next) = Box::pin(Self::next_message_task(&mut tx, &run_id, &queue, attempted, HeldWaits::Scoped, messages)).await? {
                created.push(next);
            }
            let start_turn = start_turn.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(turn) = start_turn
                && let Some(next) = Self::child_start_turn(&mut tx, &run_id, task_id, &queue, turn).await?
            {
                created.push(next);
            }
            let completed_update = commands.iter().any(|command| command["type"] == "complete_update");
            if (task_payload["resume_source_kind"] == "workflow_signal" || completed_update
                || commands.iter().any(|command| command["type"] == "fail_update"))
                && let Some(next) = Self::enqueue_condition_evaluation(
                    &mut tx, &run_id, &queue, task_id, completed_update,
                ).await?
            {
                created.push(next);
            }
            if let Some(wait_id) = confirmation.filter(|_| commands.is_empty())
                && let Some(next) = Self::enqueue_confirmed_condition_replay(&mut tx, &run_id, &queue, wait_id).await?
            {
                created.push(next);
            }
        }
        // PHP's executor leaves every run a completed task did not close
        // waiting, even when the task recorded only markers or side effects.
        if matches!(run_status.as_str(), "pending" | "running") {
            Self::query("UPDATE workflow_runs SET status='waiting' WHERE id=$1 AND status IN ('pending','running')")
                .bind(&run_id)
                .execute(&mut *tx)
                .await?;
            run_status = "waiting".into();
        }
        if let Some(worker) = &worker {
            Self::attribute_worker_terminal(&mut tx, &run_id, task_id, worker).await?;
        }
        // `MessageStreamService::recordCompletion`: only a continued run
        // changes the instance's current run, which then receives the streams.
        if !streams.is_empty() || commands.iter().any(|command| command["type"] == "continue_as_new") {
            self.record_stream_completion(&mut tx, &stream_instance, &run_id, task_id, &streams, transition_codec_for_streams, limits)
                .await?;
        }
        if let Some(ordinal) = turn {
            Self::advance_workflow_turn(&mut tx, &run_id, ordinal, task_id).await?;
        }
        tx.summary_changed(&run_id);
        // With a tail, only an activity this completion created can be
        // carried, so the tail ends in its `ActivityStarted`.
        let carried = match activity_poll.as_ref() {
            Some(poll) => self.claim_carried_activity(&mut tx, poll, &DB::string(&task, "lease_owner")?,
                tail.is_some().then_some(created.as_slice())).await?,
            None => super::carried_polls::Outcome::Declined,
        };
        let carried_workflow = if matches!(&carried, super::carried_polls::Outcome::Leased(_)) {
            // One completion never delivers both kinds. Omission means no
            // workflow lease, so the SDK can release its reservation.
            super::carried_polls::Outcome::Declined
        } else {
            match workflow_poll.as_ref() {
                Some(poll) => self.claim_carried_workflow(&mut tx, poll, &DB::string(&task, "lease_owner")?).await?,
                None => super::carried_polls::Outcome::Declined,
            }
        };
        // Server #1181: after every write of the completion, before the claim
        // records the boundary the worker's cache then holds.
        let tail = match tail {
            Some(request) => Some(self.continuation_tail(
                &mut tx, &run_id, &DB::string(&task, "namespace")?, request.after_sequence,
            ).await?),
            None => None,
        };
        if let Some(metrics) = sticky_metrics {
            let cached_through = tail.as_ref().map(super::continuation_tail::Tail::cached_through);
            Self::record_sticky_cache(&mut tx, self.namespace.as_ref(), &run_id, task_id, &body, &run_status, metrics, cached_through).await?;
        }
        let mut receipt = json!({COMPLETION_REQUEST_DIGEST: completion_request_digest(&body), "created_task_ids": created});
        // Store the original logical boundary separately from the live poll
        // answer. Completion replay cannot grant or revive a carried lease.
        let successor = match &carried_workflow {
            super::carried_polls::Outcome::Leased(task) => task.get("workflow_task_turn").map(|turn| {
                let mut snapshot = json!({"run_id":task["run_id"], "workflow_task_turn":turn});
                if let Some(effective) = task.get(flags::EFFECTIVE) {
                    snapshot[flags::EFFECTIVE] = effective.clone();
                }
                snapshot
            }),
            _ => None,
        };
        if turn.is_some() || successor.is_some() {
            receipt["run_status"] = json!(run_status);
        }
        if let Some(snapshot) = &successor {
            receipt["carried_workflow_task_turn"] = snapshot.clone();
        }
        if let Some(payload) = &activation {
            receipt[flags::RECEIPT_ACTIVATION] = payload.clone();
        }
        Self::record_completion(&mut tx, task_id, &json!({COMPLETION_RECEIPT: receipt})).await?;
        let transaction = if deferred || grouped { Some(tx) } else {
            tx.commit().await?;
            self.wake.notify_waiters();
            None
        };
        let mut response = json!({"task_id": task_id, "run_id": run_id, "run_status": run_status, "workflow_task_attempt": body["workflow_task_attempt"], "outcome": "completed", "recorded": true, "reason": null, "created_task_ids": created});
        if let Some(snapshot) = successor { response["carried_workflow_task_turn"] = snapshot; }
        if let Some(payload) = activation { response[flags::RECEIPT_ACTIVATION] = payload; }
        if let Some(tail) = tail { response["continuation_tail"] = tail.answer(); }
        if let Some(poll) = carried.activity_response()? { response["activity_poll"] = poll; }
        if let Some(poll) = carried_workflow.workflow_response(workflow_poll.as_ref())? { response["workflow_poll"] = poll; }
        Ok((transaction, response))
    }

    /// One non-terminal command of a workflow task completion or of a
    /// cancellation scope prefix checkpoint (`applyNonTerminalCommand`), at
    /// `sequence`, adding the tasks it creates to `created`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_non_terminal(
        &self,
        tx: &mut Transaction<'_, DB>,
        apply: &Apply<'_, DB::Row>,
        index: usize,
        command: &Value,
        sequence_ref: &mut i64,
        created: &mut Vec<String>,
    ) -> Result<()> {
        let Apply { run, task, task_id, run_id, attempt, limits, external, local, exceptions, start_turn, codec, grouped_condition_repeats, worker } = *apply;
        let ordered_open = super::wait_timeouts::uses_condition_input_order(command);
        if ordered_open {
            let payload = DB::document_row(task, "payload")?;
            let claim = &payload[super::cooperative::CLAIM_KEY];
            if !super::wait_timeouts::supports_condition_input_order(&claim["capabilities"]) {
                return Err(refuse(StatusCode::CONFLICT, "condition_wait_input_order_not_supported"));
            }
            if claim[super::wait_timeouts::CONDITION_INPUT_AUTHORING] != true {
                return Err(refuse(StatusCode::CONFLICT, "condition_wait_input_order_authoring_disabled"));
            }
        }
        if super::condition_resolution_clock::marked(command) {
            let payload = DB::document_row(task, "payload")?;
            if !super::condition_resolution_clock::authorized(&payload) {
                return Err(super::condition_resolution_clock::authoring_required());
            }
        }
        if command["type"] != super::local_activities::COMMAND {
            Self::write_local_activities(tx).await?;
        }
        let mut sequence = *sequence_ref;
        if matches!(
            command["type"].as_str(),
            Some("complete_update" | "fail_update")
        ) {
            // `applyCompleteUpdate` and `applyFailUpdate` record the update at
            // the next sequence and return the one after it, so a later
            // command in the batch takes the following sequence. History
            // does not count update events toward the next turn's sequence.
            sequence += 1;
            Self::apply_update(tx, &run, &task, command, sequence, external.get(&(index, "result"))).await?;
        } else if command["type"] == super::wait_timeouts::RESOLVE_CONDITION_WAIT {
            let decision = super::wait_timeouts::ConditionDecision::parse(command)?;
            if let Some(next) = Self::record_condition_decision(tx, run_id, &DB::string(run, "queue")?, task_id, task, decision).await? {
                created.push(next);
            }
        } else if command["type"] == super::selection_cancellation::COMMAND {
            Self::cancel_selection_operation(tx, run_id, task_id, command).await?;
        } else if command["type"] == "start_child_workflow" {
            Self::guard_pending(tx, &run_id, super::memo_limits::Pending::Children, &limits, task_id, attempt).await?;
            sequence += 1;
            let prepared = external.get(&(index, "arguments")).filter(|payload| payload.protected);
            let started = Self::start_child(tx, &run, &task, command, sequence, self.worker_stale_after_seconds, prepared).await?;
            created.push(started.task);
            if command["await"] == super::children::AWAIT_STARTED {
                let mut turn = start_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                turn.get_or_insert(started.turn);
            }
        } else if command["type"] == super::cancellation_scopes::REQUEST_COMMAND {
            // Server #1800: one authored sequence; the scope's request and
            // the step event commit with the turn.
            sequence += 1;
            Box::pin(self.request_scope_cancellation(tx, run_id, task, command, sequence)).await?;
        } else if command["type"] == super::service_calls::authored::COMMAND {
            // Server #1746: one authored sequence; the call is admitted, its
            // handler run and its admission event recorded with the turn.
            sequence += 1;
            Box::pin(self.apply_authored_service_call(tx, run, task, index, command, sequence, worker, start_turn,
                codec.clone(), *limits, external.service_request(index))).await?;
        } else if command["type"] == super::external_signals::COMMAND {
            // Server #1134: one authored sequence, delivered and resolved in
            // this transaction; the sender's next turn reads the outcome.
            sequence += 1;
            let turn = self.signal_external(tx, run, task_id, run_id, command, sequence, codec.clone(), *limits).await?;
            let mut first = start_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            first.get_or_insert(turn);
        } else if command["type"] == super::local_activities::COMMAND {
            // `applyRecordLocalActivity`: one authored sequence.
            sequence += 1;
            let record = local.get(&index).expect("a normalized local activity record");
            // The record keeps each verified reference, so the objects are
            // retained with it (Server #1684).
            for field in ["arguments", "result"] {
                if let Some(prepared) = external.get(&(index, field)) {
                    self.claim_external_in(tx, &prepared.reference, &prepared.uri).await?;
                }
            }
            Self::record_local_activity(tx, &run, &task, record, exceptions.get(&index).map(String::as_str), sequence).await?;
        } else if command["type"] == "record_side_effect" {
            // `applyRecordSideEffect`: one authored sequence and its result.
            sequence += 1;
            let prepared = external.get(&(index, "result"));
            let result = side_effect_result(command, prepared)?;
            if let Some(prepared) = prepared {
                self.claim_external_in(tx, &prepared.reference, &prepared.uri).await?;
            }
            let payload = json!({"sequence": sequence, "result": wire(&result), "task": Self::task_snapshot(&task)?});
            Self::append(tx, &run_id, "SideEffectRecorded", payload, Some(task_id), None).await?;
            if let Some(directive) = super::workflow_streams::directive(command)? {
                Self::apply_stream_directive(tx, self.namespace.as_ref(), &DB::string(&run, "workflow_instance_id")?, &run_id, directive)
                    .await?;
            }
        } else if command["type"] == "record_version_marker" {
            sequence += 1;
            let mut payload = version_marker_payload(command)?;
            let staged = self.validate_staged_patch_marker(tx, run_id, task_id, task, &payload).await?;
            payload["sequence"] = json!(sequence);
            payload["task"] = Self::task_snapshot(&task)?;
            if staged {
                let change_id = payload["change_id"].as_str().expect("normalized version marker").to_owned();
                let version = payload["version"].as_i64().expect("normalized version marker");
                payload["staged_workflow_patch"] = json!(true);
                let event = Self::append_returning(tx, run_id, "VersionMarkerRecorded", payload, Some(task_id), None).await?;
                Self::bind_staged_patch_marker(tx, run_id, &event, &change_id, version).await?;
            } else {
                Self::append(tx, run_id, "VersionMarkerRecorded", payload, Some(task_id), None).await?;
            }
        } else if command["type"] == "upsert_memo" {
            sequence += 1;
            self.upsert_memo(tx, &run, &task, command, sequence)
                .await?;
        } else if command["type"] == "upsert_search_attributes" {
            sequence += 1;
            self.upsert_search_attributes(tx, &run, &task, command, index, sequence)
                .await?;
        } else if command["type"] == "schedule_activity" {
            Self::guard_pending(tx, &run_id, super::memo_limits::Pending::Activities, &limits, task_id, attempt).await?;
            sequence += 1;
            let metadata = super::selections::metadata(command, "activity")?;
            super::selections::check_sequence(&metadata, sequence)?;
            let activity_id = id();
            // A session-bound activity without its own queue or
            // connection takes the session's (`applyWorkerSessionRouting`).
            let session = super::worker_sessions::command_session(command);
            let queue = match command.get("queue").filter(|queue| !queue.is_null()) {
                Some(_) => text(command, "queue")?.to_owned(),
                None => session.as_ref().and_then(|session| session.queue.clone()).map_or_else(|| DB::string(&run, "queue"), Ok)?,
            };
            let connection = command["connection"].as_str().map(str::trim).filter(|connection| !connection.is_empty()).map(str::to_owned)
                .or_else(|| session.as_ref().and_then(|session| session.connection.clone()));
            let activity_options = session.as_ref().map(|session| json!({"worker_session": session.snapshot()}));
            let activity_type = text(command, "activity_type")?;
            let arguments = match external.get(&(index, "arguments")) {
                Some(prepared) => {
                    self.claim_external_in(tx, &prepared.reference, &prepared.uri)
                        .await?;
                    prepared.stored()
                }
                None => envelope(command, "arguments")?,
            };
            let scheduled = super::activity_attempts::scheduled_policy(command, super::activity_failures::retry_policy(command)?, self.activity_default_attempts);
            let policy = scheduled.policy.clone();
            let scheduled_at = now();
            let schedule_deadline = super::activity_deadlines::deadline(
                policy.as_ref().unwrap_or(&Value::Null),
                "schedule_to_start_timeout",
                scheduled_at,
            )?;
            let lifecycle_deadline = super::activity_deadlines::deadline(
                policy.as_ref().unwrap_or(&Value::Null),
                "schedule_to_close_timeout",
                scheduled_at,
            )?;
            // PHP keeps an activity's scope in its options, after the
            // worker session; its snapshot and the scope's members read it
            // from there.
            let mut activity_options = activity_options;
            scheduled.open_record(&mut activity_options);
            self.capture_activity_timeout_fallback(tx, policy.as_ref().unwrap_or(&Value::Null), &mut activity_options).await?;
            if let Some(policy) = command.get("cancellation_policy").filter(|policy| !policy.is_null()) {
                activity_options.get_or_insert_with(|| json!({}))["cancellation_policy"] = policy.clone();
            }
            if let Some(scope) = command.get("cancellation_scope_id") {
                activity_options.get_or_insert_with(|| json!({}))["cancellation_scope_id"] = scope.clone();
            }
            // The preserved SQL schema defaults this counter to one.
            // Published authored scheduling explicitly starts at zero;
            // only the original worker claim consumes its first attempt.
            Self::query("INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_type,activity_class,status,attempt_count,payload_codec,arguments,queue,retry_policy,parallel_group_path,schedule_deadline_at,schedule_to_close_deadline_at,connection,activity_options) VALUES ($1,$2,$3,$4,$5,'pending',0,'avro',$6,$7,$8,$9,$10,$11,$12,$13)")
                .bind(&activity_id).bind(&run_id).bind(sequence).bind(activity_type).bind(activity_type)
                .bind(&arguments).bind(&queue).bind(policy.as_ref().map(DB::document))
                .bind(DB::optional_document(&metadata["parallel_group_path"]))
                .bind(DB::optional_time(schedule_deadline)).bind(DB::optional_time(lifecycle_deadline))
                .bind(connection.as_deref()).bind(activity_options.as_ref().map(DB::document)).execute(&mut **tx).await?;
            let activity = Self::query("SELECT * FROM activity_executions WHERE id=$1")
                .bind(&activity_id)
                .fetch_one(&mut **tx)
                .await?;
            let mut payload = Self::scheduled_activity_payload(&activity)?;
            Self::mark_group_input_authoring(tx, run_id, &DB::document_row(&task, "payload")?, &mut payload, "activity").await?;
            payload["task"] = Self::task_snapshot(&task)?;
            let recorded_at = now();
            Self::append_at(
                tx,
                &run_id,
                "ActivityScheduled",
                payload,
                Some(task_id),
                None,
                Some(recorded_at),
            )
            .await?;
            // PHP publishes only timer tasks a completion creates, so this
            // activity task waits for a poller undispatched.
            let activity_task = Self::create_task_dispatched(
                tx,
                &run_id,
                &queue,
                "activity",
                json!({"activity_execution_id": activity_id}),
                false,
            )
            .await?;
            created.push(activity_task.clone());
            Self::create_activity_wait(
                tx,
                &activity,
                &DB::string(run, "workflow_instance_id")?,
                &activity_task,
                recorded_at,
            )
            .await?;
        } else if command["type"] == "start_timer" {
            Self::guard_pending(tx, &run_id, super::memo_limits::Pending::Timers, &limits, task_id, attempt).await?;
            sequence += 1;
            let metadata = super::selections::metadata(command, "timer")?;
            super::selections::check_sequence(&metadata, sequence)?;
            let timer_id = id();
            let delay = command["delay_seconds"].as_i64().unwrap();
            let fire_at = timer_deadline(command)?;
            let scheduled_at = now();
            Self::query("INSERT INTO workflow_run_timers(id,workflow_run_id,sequence,status,delay_seconds,fire_at) VALUES ($1,$2,$3,'pending',$4,$5)")
                .bind(&timer_id).bind(&run_id).bind(sequence).bind(delay).bind(DB::bind_time(fire_at)).execute(&mut **tx).await?;
            // PHP records the fire time with `toJSON` (microseconds); a
            // scoped timer's descriptor reads it back exactly.
            let mut timer_payload = json!({"timer_id":timer_id,"sequence":sequence,"delay_seconds":delay,
                "fire_at":super::cancellation_scopes::iso(fire_at),"task":Self::task_snapshot(&task)?});
            if let Some(scope) = command.get("cancellation_scope_id") {
                timer_payload["cancellation_scope_id"] = scope.clone();
            }
            // Admission proved the cleanup against the same locked history.
            if let Some(proof) = command.get("cancellation_cleanup") {
                let scope = command["cancellation_scope_id"].as_str().unwrap_or(super::cancellation_scopes::ROOT);
                timer_payload["cancellation_cleanup"] = Self::scoped_cleanup_snapshot(tx, &run_id, proof, sequence, scope).await?
                    .ok_or_else(|| refuse(StatusCode::CONFLICT, "cancellation_scope_cleanup_authority_mismatch"))?;
            }
            super::selections::merge(&mut timer_payload, &metadata);
            Self::append_at(
                tx,
                &run_id,
                "TimerScheduled",
                timer_payload,
                Some(task_id),
                None,
                Some(scheduled_at),
            )
            .await?;
            let mut timer_task_payload = json!({"timer_id":timer_id});
            if let Some(scope) = command.get("cancellation_scope_id") {
                timer_task_payload["cancellation_scope_id"] = scope.clone();
            }
            super::selections::merge(&mut timer_task_payload, &metadata);
            let timer_task = Self::create_task(
                tx,
                &run_id,
                &DB::string(&run, "queue")?,
                "timer",
                timer_task_payload,
            )
            .await?;
            created.push(timer_task.clone());
            Self::query("UPDATE workflow_tasks SET available_at=$1 WHERE id=$2")
                .bind(DB::bind_time(fire_at))
                .bind(&timer_task)
                .execute(&mut **tx)
                .await?;
            Self::create_timer_wait(
                tx,
                &run_id,
                &timer_id,
                &timer_task,
                sequence,
                scheduled_at,
                fire_at,
            )
            .await?;
        } else if command["type"] == "open_condition_wait"
            || command["type"] == "open_signal_wait"
        {
            let direct = command["type"] == "open_signal_wait";
            // Server #269: decide the occurrence chain first, so an opted-in
            // repeat of a still-open wait is checked like any reopen, and an
            // anchored chain never takes a legacy fresh budget. Refusals
            // write nothing.
            let anchor = if direct {
                super::wait_timeouts::OccurrenceAnchor::Legacy { open: false, overdue: None }
            } else {
                Self::occurrence_anchor(tx, &run_id, command, task).await?
            };
            // A queued task can replay an occurrence another task already
            // opened. Keep that unresolved wait and its original deadline.
            // Keys and fingerprints can name distinct concurrent waits.
            if matches!(anchor, super::wait_timeouts::OccurrenceAnchor::StillOpen
                | super::wait_timeouts::OccurrenceAnchor::Legacy { open: true, .. })
            {
                return Ok(());
            }
            // Legacy opens and resolved occurrences keep PHP's per-open
            // behavior, including several waits with the same key.
            sequence += 1;
            let mut payload = command.clone();
            payload.as_object_mut().unwrap().remove("type");
            // A replacement gets a new physical sequence and timeout row
            // while its authored group position stays tied to the original.
            let group = super::selections::metadata(command, if direct { "signal" } else { "condition" })?;
            let repeat = command["condition_wait_occurrence_id"].as_str()
                .is_some_and(|id| grouped_condition_repeats.contains(id));
            if group.get("parallel_group_id").is_some() && !repeat {
                super::selections::check_sequence(&group, sequence)?;
            }
            super::selections::replace_group(&mut payload, &group);
            // Match PHP's optional occurrence payload: retain authored
            // nonempty strings and omit null/empty legacy values.
            if !direct
                && payload
                    .get("condition_wait_occurrence_id")
                    .is_some_and(|value| value.is_null() || value.as_str() == Some(""))
            {
                payload
                    .as_object_mut()
                    .unwrap()
                    .remove("condition_wait_occurrence_id");
            }
            // `normalizeOptionalString`: PHP trims the condition's key and
            // definition fingerprint and drops them when empty.
            if !direct {
                for field in ["condition_key", "condition_definition_fingerprint"] {
                    match payload[field].as_str().map(str::trim).filter(|value| !value.is_empty()) {
                        Some(value) => payload[field] = json!(value),
                        None => {
                            payload.as_object_mut().unwrap().remove(field);
                        }
                    }
                }
            }
            let pending_wait_id = if direct {
                Self::pending_signal_wait_id(tx, &run_id, text(command, "signal_name")?).await?
            } else {
                None
            };
            let wait_id = pending_wait_id.clone().unwrap_or_else(id);
            if payload["timeout_seconds"].is_null() {
                payload.as_object_mut().unwrap().remove("timeout_seconds");
            }
            payload[if direct {
                "signal_wait_id"
            } else {
                "condition_wait_id"
            }] = json!(wait_id);
            payload["sequence"] = json!(sequence);
            let deadline = match anchor {
                super::wait_timeouts::OccurrenceAnchor::Reopen(at) => Some(at),
                super::wait_timeouts::OccurrenceAnchor::First => super::wait_timeouts::timeout_for(command, "invalid_condition_timeout")?
                    .map(|(_, fire_at)| fire_at),
                _ => None,
            };
            if let Some(at) = deadline {
                payload["occurrence_deadline_at"] = json!(super::cancellation_scopes::iso(at));
            }
            Self::append(
                tx,
                &run_id,
                if direct {
                    "SignalWaitOpened"
                } else {
                    "ConditionWaitOpened"
                },
                payload.clone(),
                Some(task_id),
                None,
            )
            .await?;
            if (!direct || pending_wait_id.is_none())
                && let Some(timeout_task) = Self::schedule_wait_timeout(tx, &run, &payload, task_id, deadline, anchor.overdue()).await?
            {
                created.push(timeout_task);
            }
        } else {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "unsupported_workflow_command"));
        }
        *sequence_ref = sequence;
        Ok(())
    }

    pub(super) async fn upsert_memo(
        &self,
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task: &DB::Row,
        command: &Value,
        sequence: i64,
    ) -> Result<()> {
        let run_id = DB::string(run, "id")?;
        let worker_id = DB::optional_string(task, "lease_owner")?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "task_not_leased"))?;
        let worker = Self::query("SELECT capabilities,status FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2")
            .bind(self.namespace.as_ref()).bind(&worker_id).fetch_optional(&mut **tx).await?;
        let capable = worker
            .as_ref()
            .map(|worker| -> Result<bool> {
                Ok(DB::string(worker, "status")? == "active"
                    && DB::optional_document_row(worker, "capabilities")?.is_some_and(|flags| {
                        flags
                            .as_array()
                            .is_some_and(|flags| flags.iter().any(|flag| flag == "memo_upserts"))
                    }))
            })
            .transpose()?
            .unwrap_or(false);
        if !capable {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: json!({"reason":"workflow_metadata_capability_not_advertised",
                    "worker_capability":"memo_upserts","worker_id":worker_id,
                    "command_type":"upsert_memo","recorded":false}),
            });
        }
        let rows = Self::query(DB::MEMO_READ)
            .bind(&run_id)
            .fetch_all(&mut **tx)
            .await?;
        let mut stored = Vec::with_capacity(rows.len());
        for row in rows {
            let portable = if DB::optional_number(&row, "portable_value_sequence")?
                == Some(DB::number(&row, "upserted_at_sequence")?)
            {
                DB::optional_document_row(&row, "portable_value")?
                    .filter(|value| value.is_object() || value.is_array())
            } else {
                None
            };
            stored.push((
                DB::string(&row, "key")?,
                DB::document_row(&row, "value")?,
                portable,
            ));
        }
        let task_id = DB::string(task, "id")?;
        let task_attempt = DB::number(task, "attempt_count")?;
        let prepared = super::memos::prepare_update(
            self.memo_codec.clone(),
            stored,
            envelope(command, "entries")?,
            self.memo_size_limit,
        )
        .await
        .map_err(|error| match error {
            super::RuntimeError::Protocol {
                status,
                mut response,
            } if response["reason"] == "structural_limit_exceeded" => {
                response["task_id"] = json!(task_id);
                response["workflow_task_attempt"] = json!(task_attempt);
                super::RuntimeError::Protocol { status, response }
            }
            error => error,
        })?;
        let written_at = now();
        for (key, value) in prepared.changes {
            if let Some(value) = value {
                Self::query(DB::MEMO_UPSERT)
                    .bind(&run_id)
                    .bind(DB::string(run, "workflow_instance_id")?)
                    .bind(key)
                    .bind(DB::document(&value.projection))
                    .bind(sequence)
                    .bind(DB::bind_time(written_at))
                    .bind(DB::bind_time(written_at))
                    .bind(DB::document(&value.envelope))
                    .bind(sequence)
                    .execute(&mut **tx)
                    .await?;
            } else {
                Self::query(DB::MEMO_DELETE)
                    .bind(&run_id)
                    .bind(key)
                    .execute(&mut **tx)
                    .await?;
            }
        }
        Self::append(
            tx,
            &run_id,
            "MemoUpserted",
            json!({"sequence":sequence,
            "entries":prepared.entries,"merged":prepared.merged,"task":Self::task_snapshot(task)?}),
            Some(&DB::string(task, "id")?),
            None,
        )
        .await?;
        Ok(())
    }

    /// An ordinary activity completion; the runtime calls the continuing
    /// form directly.
    #[cfg(test)]
    pub(crate) async fn complete_activity(
        &self,
        task_id: &str,
        body: Value,
        external: Option<super::external_resolution::PreparedExternal>,
        polling: super::carried_polls::Config<'_>,
    ) -> Result<Value> {
        self.complete_activity_continuing(task_id, body, external, polling, None).await
    }

    /// An activity completion. A continuation (Server #1078) also names where
    /// the worker read the run's history; whether it still ends there, before
    /// this result is appended, is reported as `continuation_prefix_holds`.
    pub(crate) async fn complete_activity_continuing(
        &self,
        task_id: &str,
        body: Value,
        external: Option<super::external_resolution::PreparedExternal>,
        polling: super::carried_polls::Config<'_>,
        prefix: Option<(i64, &str)>,
    ) -> Result<Value> {
        let mut body = body;
        let workflow_poll = body.as_object_mut().and_then(|fields| fields.remove("workflow_poll"));
        let workflow_poll = match workflow_poll {
            Some(poll) => self.admit_workflow_carrier(Some(poll), text(&body, "lease_owner")?, polling).await?,
            None => None,
        };
        let result = match &external {
            Some(prepared) => prepared.stored(),
            None => envelope(&body, "result")?,
        };
        // MySQL group commit (Server #1683): a plain completion can share
        // its commit.
        if self.grouped_transitions.is_some() && external.is_none() && prefix.is_none() {
            let turn = super::group_commit::ActivityTurn { task_id: task_id.to_owned(), body, result, workflow_poll };
            return self.submit_grouped(super::group_commit::Turn::Activity(turn), super::group_commit::Polling::of(polling)).await;
        }
        let mut tx = self.begin().await?;
        let prefix = prefix.map(|(through, last_event_id)| super::continuation::Prefix::V1(through, last_event_id));
        let mut response = self.complete_activity_in(&mut tx, task_id, body, external.as_ref(), result, workflow_poll, prefix, None).await?;
        tx.commit().await?;
        super::carried_polls::refresh_workflow_clock(&mut response);
        self.wake.notify_waiters();
        Ok(response)
    }

    /// The ordinary activity mutation, under a caller-owned transition. The
    /// v2 caller supplies the task from its receipt check and writes the final
    /// receipt after deciding whether to accept the continuation.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn complete_activity_in(
        &self, tx: &mut Transaction<'_, DB>, task_id: &str, body: Value,
        external: Option<&super::external_resolution::PreparedExternal>, result: String,
        workflow_poll: Option<super::carried_polls::WorkflowPoll>, prefix: Option<super::continuation::Prefix<'_>>,
        v2_task: Option<&DB::Row>,
    ) -> Result<Value> {
        let attempt_id = text(&body, "activity_attempt_id")?;
        let fetched;
        let task = match v2_task {
            Some(task) => task,
            None => {
                fetched = self.task_row(tx, task_id).await?;
                &fetched
            }
        };
        if DB::string(task, "task_type")? != "activity" {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        Self::cancelled_activity_outcome(tx, task, &body).await?;
        // A repeat of the result that finished the attempt, identical or not,
        // gets published PHP's stale-attempt receipt below: the attempt is no
        // longer running. The published SDKs read that receipt, with its
        // completed statuses, as their own committed completion.
        let attempt =
            Self::query("SELECT * FROM activity_attempts WHERE id=$1 AND workflow_task_id=$2")
                .bind(attempt_id)
                .bind(task_id)
                .fetch_optional(&mut **tx)
                .await?
                .ok_or_else(|| refuse(StatusCode::CONFLICT, "stale_attempt"))?;
        // PHP judges the attempt before the task's lease: a late result from
        // an attempt that is no longer current is stale even after another
        // attempt finished the task.
        if DB::string(&attempt, "status")? != "running"
            || DB::number(&attempt, "attempt_number")? != DB::number(task, "attempt_count")?
        {
            // Published PHP's stale completion receipt: nothing is recorded,
            // and the owner of that attempt learns where its work stands.
            let mut receipt = json!({"task_id": task_id, "activity_attempt_id": attempt_id,
                "outcome": "completed", "recorded": false, "reason": "stale_attempt", "next_task_id": null});
            let owner = text(&body, "lease_owner")?;
            if DB::optional_string(&attempt, "lease_owner")?.as_deref() == Some(owner) {
                let activity = Self::query("SELECT status FROM activity_executions WHERE id=$1")
                    .bind(DB::string(&attempt, "activity_execution_id")?)
                    .fetch_optional(&mut **tx)
                    .await?;
                receipt["lease_owner"] = json!(owner);
                receipt["activity_status"] = match activity {
                    Some(activity) => json!(DB::string(&activity, "status")?),
                    None => Value::Null,
                };
                receipt["attempt_status"] = json!(DB::string(&attempt, "status")?);
                receipt["task_status"] = json!(DB::string(task, "status")?);
            }
            // Every worker answer carries PHP's protocol fields.
            receipt["protocol_version"] = json!(super::WORKER_PROTOCOL_VERSION);
            receipt["server_capabilities"] = capabilities_slot();
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: receipt,
            });
        }
        Self::closed_run_outcome(tx, task, &body, "completed").await?;
        // A replaced registration's result counts, but its carried poll is a
        // poll, which only the current registration may make.
        let workflow_poll = match Self::fence_activity(tx, task, &body).await? {
            Reporter::Current => workflow_poll,
            Reporter::Replaced => None,
        };
        let run_id = DB::string(task, "workflow_run_id")?;
        let activity_id = DB::string(&attempt, "activity_execution_id")?;
        let activity =
            Self::query("SELECT * FROM activity_executions WHERE id=$1 AND workflow_run_id=$2")
                .bind(&activity_id)
                .bind(&run_id)
                .fetch_one(&mut **tx)
                .await?;
        let (run, run_closed) = Self::activity_run(tx, &run_id, &activity).await?;
        if DB::optional_string(&activity, "current_attempt_id")?.as_deref() != Some(attempt_id)
            || DB::number(&activity, "attempt_count")? != DB::number(&attempt, "attempt_number")?
            || DB::string(&activity, "status")? != "running"
        {
            return Err(refuse(StatusCode::CONFLICT, "stale_attempt"));
        }
        super::activity_deadlines::fence::<DB>(&activity)?;
        let mut v2_decline = None;
        let prefix_holds = match prefix {
            Some(super::continuation::Prefix::V1(through, last_event_id)) => Some(super::selections::stored_path::<DB>(&activity)?.is_none()
                && Self::continuation_prefix_holds(tx, &run_id, through, last_event_id).await?),
            Some(super::continuation::Prefix::V2(request)) => {
                let decline = self.continuation_v2_decline(tx, task, &run, &activity, request).await?;
                v2_decline = Some(decline);
                Some(decline.is_none())
            }
            None => None,
        };
        if let Some(prepared) = &external {
            self.claim_external_in(tx, &prepared.reference, &prepared.uri)
                .await?;
        }
        let closed_at = now();
        Self::query("UPDATE activity_executions SET status='completed',result=$1,exception=NULL,closed_at=$2 WHERE id=$3")
            .bind(&result).bind(DB::bind_time(closed_at)).bind(&activity_id).execute(&mut **tx).await?;
        // The fenced row and these exact writes determine the snapshot.
        // now() is whole milliseconds, preserved by every supported backend.
        let mut payload = Self::activity_payload_after(&activity, ActivityPayloadState::Completed(closed_at))?;
        let metadata = super::selections::activity_metadata(DB::optional_document_row(
            &activity,
            "parallel_group_path",
        )?)?;
        payload["activity_attempt_id"] = json!(attempt_id);
        payload["attempt_number"] = json!(DB::number(&attempt, "attempt_number")?);
        payload["result"] = wire(&result);
        payload["payload_codec"] = json!("avro");
        payload["task"] = json!({"id":task_id,"type":"activity","status":"leased",
            "repair_count":DB::number(task,"repair_count")?,
            "available_at":DB::optional_instant(task,"available_at")?,"leased_at":DB::optional_instant(task,"leased_at")?,
            "lease_owner":DB::optional_string(task,"lease_owner")?,"lease_expires_at":DB::optional_instant(task,"lease_expires_at")?,
            "attempt_count":DB::number(task,"attempt_count")?,"queue":DB::string(task,"queue")?,"connection":DB::PHP_CONNECTION});
        let resume = super::activity_results::resolution(&payload, "ActivityCompleted");
        Self::append(
            tx,
            &run_id,
            "ActivityCompleted",
            payload,
            Some(task_id),
            None,
        )
        .await?;
        // An abandoned activity's outcome after its run closed is history
        // only: it resolves nothing and resumes nothing.
        if !run_closed {
            Self::resolve_selection(
                tx,
                &run_id,
                &metadata,
                "activity",
                &activity_id,
                "ActivityCompleted",
            )
            .await?;
        }
        Self::query("UPDATE activity_attempts SET status='completed',lease_expires_at=NULL,closed_at=$1 WHERE id=$2")
            .bind(DB::bind_time(now()))
            .bind(attempt_id)
            .execute(&mut **tx)
            .await?;
        Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
            .bind(task_id)
            .execute(&mut **tx)
            .await?;
        if v2_task.is_none() {
            Self::record_completion(tx, task_id, &body).await?;
        }
        // A standalone activity's host run closes with its result.
        let closed = run_closed
            || Self::close_standalone_host(tx, &run_id, super::standalone_activities::HostClose::Completed { output: &result }).await?;
        let next_task_id = if closed {
            None
        } else {
            Self::selection_resume(
                tx,
                &run_id,
                &DB::string(&run, "queue")?,
                resume,
                &metadata,
                true,
            )
            .await?
        };
        // A continuation whose prefix still holds claims only its resumed
        // task: a same-worker priority, like eager activity dispatch.
        tx.claim_only = if prefix_holds == Some(true) {
            next_task_id.clone().map(|task_id| ClaimTarget { task_id, kind: "workflow", observed_attempt: None, eligibility_digest: None })
        } else {
            None
        };
        tx.claim_without_history = tx.claim_only.is_some() && v2_decline.is_some();
        let carried = match workflow_poll.as_ref() {
            Some(poll) => self.claim_carried_workflow(tx, poll, &DB::string(task, "lease_owner")?).await?,
            None => super::carried_polls::Outcome::Declined,
        };
        tx.claim_only = None;
        tx.claim_without_history = false;
        let mut response = json!({"task_id": task_id, "activity_attempt_id": attempt_id, "outcome": "completed", "recorded": true, "reason": null, "next_task_id": next_task_id});
        if let Some(poll) = carried.workflow_response(workflow_poll.as_ref())? { response["workflow_poll"] = poll; }
        if let Some(decline) = v2_decline {
            response[super::continuation_v2::DECLINE_FIELD] = json!(decline);
        } else if let Some(holds) = prefix_holds {
            response["continuation_prefix_holds"] = json!(holds);
        }
        Ok(response)
    }
    pub(crate) async fn fire_due_timers(&self) -> Result<()> {
        // Expired root authority wins before any ordinary due timer fires.
        self.expire_cooperative_deadlines().await?;
        // An opted-in run reaches its work deadline even while idle (#1201).
        self.enter_due_timeout_cleanups().await?;
        self.expire_activity_deadlines().await?;
        // An activity task whose lease expired is settled, not re-claimed.
        self.expire_activity_leases().await?;
        // New timers use the canonical PHP timestamp shape on SQLite and typed
        // UTC values elsewhere. Existing PHP data still cannot be adopted.
        // The read probe avoids acquiring the transition lock when idle.
        // Maintenance visits every namespace; each timer's persisted run
        // supplies its namespace, independently of the store that woke it.
        // Timers known to wait for an input that arrived in time (Server
        // #2109) come on top of the batch, so they never crowd others out.
        const DUE: &str = "SELECT t.id FROM workflow_run_timers t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE r.status IN ('running','waiting') AND t.status='pending' AND t.fire_at<=$1 ORDER BY t.fire_at,t.id LIMIT $2";
        const TIMER: &str = "SELECT t.*,r.queue,r.namespace AS run_namespace FROM workflow_run_timers t JOIN workflow_runs r ON r.id=t.workflow_run_id WHERE t.id=$1 AND r.status IN ('running','waiting') AND t.status='pending'";
        const BATCH: usize = 50;
        let limit = BATCH + self.waiting_timers.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
        let mut due = Vec::new();
        for row in Self::query(DUE).bind(DB::bind_time(now())).bind(i64::try_from(limit).unwrap_or(i64::MAX)).fetch_all(&self.pool).await? {
            due.push(DB::string(&row, "id")?);
        }
        {
            let at = std::time::Instant::now();
            let mut waiting = self.waiting_timers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if due.len() < limit {
                waiting.retain(&due);
            }
            due.retain(|timer| !waiting.skips(timer, at));
            due.truncate(BATCH);
        }
        if due.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin().await?;
        let mut left = Vec::new();
        for timer_id in due {
            // Read under the same durable transition lock as worker
            // completion. Another node, a completion or another timer of
            // this batch may already have settled a timer from the probe.
            let Some(timer) = Self::query(TIMER).bind(&timer_id).fetch_optional(&mut *tx).await? else { continue };
            if DB::instant(&timer, "fire_at")? > now() {
                continue;
            }
            // Debug builds: a test may hold this timer pending (`timer_holds`).
            #[cfg(debug_assertions)]
            if super::timer_holds::held(&timer_id) {
                continue;
            }
            match Self::active_run(&mut tx, &DB::string(&timer, "workflow_run_id")?).await {
                Ok(_) => {}
                Err(super::RuntimeError::Refused {
                    reason: "cancellation_deadline_expired",
                    ..
                }) => continue,
                Err(error) => return Err(error),
            }
            if !Box::pin(Self::settle_due_timer(&mut tx, &timer)).await? {
                left.push(timer_id);
            }
        }
        tx.commit().await?;
        {
            let at = std::time::Instant::now();
            let mut waiting = self.waiting_timers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for timer in &left {
                waiting.wait(timer, at);
            }
        }
        self.wake.notify_waiters();
        Ok(())
    }

    /// Fires one due timer of an open run and wakes its workflow.
    pub(super) async fn fire_timer(tx: &mut Transaction<'_, DB>, timer: &DB::Row, fired_at: DateTime<Utc>) -> Result<()> {
        let fire_at = DB::instant(timer, "fire_at")?;
        let run_id = DB::string(timer, "workflow_run_id")?;
        let lease_seconds = tx.workflow_task_lease_seconds;
        let timer_id = DB::string(timer, "id")?;
        let task = Self::query(DB::TIMER_TASK_SQL)
            .bind(&run_id)
            .bind(&timer_id)
            .bind(DB::string(timer, "run_namespace")?)
            .fetch_one(&mut **tx)
            .await?;
        let task_id = DB::string(&task, "id")?;
        let task_payload = DB::document_row(&task, "payload")?;
        let (member, operation_id) = if let Some(signal) = task_payload["signal_wait_id"].as_str() {
            ("signal", signal)
        } else if let Some(condition) = task_payload["condition_wait_id"].as_str() {
            ("condition", condition)
        } else {
            ("timer", timer_id.as_str())
        };
        let metadata = super::selections::metadata(&task_payload, member)?;
        let mut payload = json!({"timer_id":timer_id,"sequence":DB::number(timer,"sequence")?,"delay_seconds":DB::number(timer,"delay_seconds")?,"fire_at":super::cancellation_scopes::iso(fire_at),"fired_at":fired_at});
        if task_payload.get("signal_wait_id").is_some() {
            payload["timer_kind"] = json!("signal_timeout");
            payload["signal_wait_id"] = task_payload["signal_wait_id"].clone();
            payload["signal_name"] = task_payload["signal_name"].clone();
        }
        if task_payload.get("condition_wait_id").is_some() {
            payload["timer_kind"] = json!("condition_timeout");
        }
        payload.as_object_mut().unwrap().extend(
            super::wait_timeouts::wait_fields(&task_payload)
                .as_object()
                .unwrap()
                .clone(),
        );
        let resume = if matches!(
            payload["timer_kind"].as_str(),
            Some("signal_timeout" | "condition_timeout")
        ) {
            super::wait_timeouts::resolution(&payload)
        } else {
            // `WorkflowTaskPayload::forTimerResolution` for a plain timer.
            json!({"workflow_wait_kind":"timer","open_wait_id":format!("timer:{timer_id}"),
                "resume_source_kind":"timer","resume_source_id":timer_id,"timer_id":timer_id,
                "workflow_sequence":payload["sequence"],"workflow_event_type":"TimerFired"})
        };
        super::selections::merge(&mut payload, &metadata);
        // `RunTimerTask`: the timer task is leased to itself while its
        // timer fires, so `TimerFired` carries the leased task.
        Self::query("UPDATE workflow_tasks SET status='leased',leased_at=$1,lease_owner=$2,lease_expires_at=$3,attempt_count=attempt_count+1 WHERE id=$4")
            .bind(DB::bind_time(fired_at))
            .bind(&task_id)
            .bind(DB::bind_time(fired_at + chrono::Duration::seconds(lease_seconds)))
            .bind(&task_id)
            .execute(&mut **tx)
            .await?;
        let evaluates_receipt_prefix = super::wait_timeouts::uses_condition_input_order(&payload);
        Self::append(
            tx,
            &run_id,
            "TimerFired",
            payload,
            Some(&task_id),
            None,
        )
        .await?;
        // The timer supplies the ordered-input boundary. A marked
        // condition's outcome is decided separately from its timer fire.
        if !evaluates_receipt_prefix {
            Self::resolve_selection(
                tx,
                &run_id,
                &metadata,
                member,
                operation_id,
                "TimerFired",
            )
            .await?;
        }
        Self::query("UPDATE workflow_run_timers SET status='fired',fired_at=$1 WHERE id=$2")
            .bind(DB::bind_time(fired_at))
            .bind(&timer_id)
            .execute(&mut **tx)
            .await?;
        Self::query("UPDATE workflow_tasks SET status='completed',lease_expires_at=NULL WHERE id=$1")
            .bind(&task_id)
            .execute(&mut **tx)
            .await?;
        if evaluates_receipt_prefix {
            Self::selection_resume_now(
                tx,
                &run_id,
                &DB::string(timer, "queue")?,
                resume,
                &metadata,
            )
            .await?;
        } else {
            Self::selection_resume(
                tx,
                &run_id,
                &DB::string(timer, "queue")?,
                resume,
                &metadata,
                true,
            )
            .await?;
        }
        Ok(())
    }
    /// Whether the namespace holds the task: PHP's ownership guard looks it
    /// up before the command normalizer reads any payload.
    pub(super) async fn task_held(&self, task_id: &str) -> Result<bool> {
        Ok(Self::scalar("SELECT COUNT(*) FROM workflow_tasks WHERE id=$1 AND namespace=$2")
            .bind(task_id)
            .bind(self.namespace.as_ref())
            .fetch_one(&self.pool)
            .await?
            > 0)
    }

    pub(super) async fn task_row(
        &self,
        tx: &mut Transaction<'_, DB>,
        task_id: &str,
    ) -> Result<DB::Row> {
        Self::query("SELECT t.*,c.receipt FROM workflow_tasks t LEFT JOIN dw_task_completions c ON c.task_id=t.id WHERE t.id=$1 AND t.namespace=$2")
        .bind(task_id)
        .bind(self.namespace.as_ref())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, "task_not_found"))
    }

    pub(super) async fn record_completion(
        tx: &mut Transaction<'_, DB>,
        task_id: &str,
        body: &Value,
    ) -> Result<()> {
        Self::query("INSERT INTO dw_task_completions(task_id,receipt) VALUES ($1,$2)")
            .bind(task_id)
            .bind(DB::document(body))
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub(super) fn duplicate_receipt(task: &DB::Row, body: &Value) -> Result<bool> {
        let status = DB::string(task, "status")?;
        if status != "completed" && status != "failed" {
            return Ok(false);
        }
        // Retryable task failures have no terminal completion receipt.
        if status == "failed" && DB::optional_document_row(task, "receipt")?.is_none() {
            return Ok(false);
        }
        // A waiting acknowledgement completes the lease without a command
        // receipt. A later completion must refuse it, not decode SQL NULL.
        let receipt = DB::optional_document_row(task, "receipt")?
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "task_not_leased"))?;
        let matches = match receipt.get(COMPLETION_RECEIPT) {
            Some(stored) => completion_receipt_matches(stored, body),
            None => receipt == *body,
        };
        if matches {
            return Ok(true);
        }
        // Any other result for a closed activity task comes from an attempt
        // that is no longer current; the caller reports it as stale, as PHP
        // does, rather than as a conflicting duplicate.
        if DB::string(task, "task_type")? == "activity" {
            return Ok(false);
        }
        Err(refuse(StatusCode::CONFLICT, "conflicting_completion"))
    }

    /// Server #994: a workflow task completion, failure or scope checkpoint
    /// that the ownership guard or the open-run check refuses
    /// `task_not_leased` or `run_closed` has written nothing (its transaction
    /// is dropped), so its 409 carries the full not-recorded receipt:
    /// `recorded: false` with the request's `workflow_task_attempt` and this
    /// task row's own `task_id` and `run_id`, on top of the refusal's fields.
    /// Workers settle on these fields alone and never infer them from the
    /// reason. Every other refusal and error is returned as is.
    fn not_recorded(task: &DB::Row, body: &Value, error: super::RuntimeError) -> super::RuntimeError {
        let fields = (|| -> Result<(String, String, String)> {
            Ok((DB::string(task, "id")?, DB::string(task, "workflow_run_id")?, DB::string(task, "status")?))
        })();
        match fields {
            Ok((task_id, run_id, task_status)) => super::workflow_task_guard::not_recorded(
                error,
                &task_id,
                &body["workflow_task_attempt"],
                &run_id,
                &task_status,
            ),
            Err(read) => read,
        }
    }

    /// Server #1824: the ownership guard's refusal for a completion whose
    /// body was refused, or `None` when the claim is still current. PHP runs
    /// its ownership guard before it normalizes commands or reads their
    /// payloads, so a stale owner learns that its claim was lost (409), not
    /// that its commands were malformed (422). Native checks most of a
    /// batch before it takes the transition lock, so this asks the guard
    /// afterwards, and only on that refusal path; an accepted completion
    /// pays nothing. A stale claim never becomes current again, since every
    /// new claim takes a new attempt. `claim` holds the request's
    /// `lease_owner`, `workflow_task_attempt` and `registration_token`.
    pub(super) async fn stale_claim_refusal(&self, task_id: &str, claim: &Value) -> Result<Option<super::RuntimeError>> {
        let mut tx = self.begin().await?;
        let task = match self.task_row(&mut tx, task_id).await {
            Ok(task) => task,
            Err(_) => {
                tx.rollback().await?;
                return Ok(None);
            }
        };
        let refusal = if DB::string(&task, "task_type")? == "workflow" {
            Self::workflow_task_guard(&mut tx, &task, claim, self.worker_stale_after_seconds)
                .await
                .err()
                .filter(|error| !matches!(error, super::RuntimeError::Database(_) | super::RuntimeError::TransitionQueueTimeout))
                .map(|error| Self::not_recorded(&task, claim, error))
        } else {
            None
        };
        tx.rollback().await?;
        Ok(refusal)
    }

    /// PHP's workflow task ownership guard, in PHP's order: a task that is
    /// no longer leased first (run_closed when its run has closed), then the
    /// lease's expiry, owner and attempt, and finally the owner's
    /// registration: a claim whose owner is no longer fresh
    /// (`WorkerPollFence::isFresh`) is refused `stale_worker_registration`, and
    /// one whose owner has no record `worker_not_registered`.
    pub(super) async fn workflow_task_guard(
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        body: &Value,
        stale_after_seconds: i64,
    ) -> Result<()> {
        use super::query_authority::wire;
        let lease_owner = text(body, "lease_owner")?;
        let task_id = DB::string(task, "id")?;
        let attempt = body["workflow_task_attempt"]
            .as_i64()
            .map_or(Value::Null, Value::from);
        let refused = |error: &str, reason: &str, fields: Value| {
            super::workflow_task_guard::refusal(&task_id, &attempt, error, reason, fields)
        };
        let status = DB::string(task, "status")?;
        let owner = DB::optional_string(task, "lease_owner")?
            .map(|owner| owner.trim().to_owned())
            .filter(|owner| !owner.is_empty());
        let expires = DB::optional_instant(task, "lease_expires_at")?;
        if status != "leased" {
            let run =
                Self::query("SELECT status,closed_reason,closed_at FROM workflow_runs WHERE id=$1")
                    .bind(DB::string(task, "workflow_run_id")?)
                    .fetch_one(&mut **tx)
                    .await?;
            let run_status = DB::string(&run, "status")?;
            if super::run_observation_store::terminal(&run_status) {
                let stop_reason = match run_status.as_str() {
                    "cancelled" => "run_cancelled",
                    "terminated" => "run_terminated",
                    "completed" => "run_completed",
                    _ => "run_failed",
                };
                return Err(refused(
                    "Workflow run is already closed.",
                    "run_closed",
                    json!({"stop_reason":stop_reason,"cancel_requested":matches!(run_status.as_str(),"cancelled"|"terminated"),
                        "can_continue":false,"run_status":run_status,
                        "run_closed_reason":DB::optional_string(&run,"closed_reason")?,
                        "run_closed_at":DB::optional_instant(&run,"closed_at")?.map(wire),
                        "task_status":status,"lease_owner":owner,"lease_expires_at":expires.map(wire)}),
                ));
            }
        }
        let (true, Some(owner), Some(expires)) = (status == "leased", owner, expires) else {
            return Err(refused(
                "Workflow task is not currently leased.",
                "task_not_leased",
                json!({"task_status":status}),
            ));
        };
        // An expired lease is claimed again by the next poll.
        if expires <= now() {
            return Err(refused(
                "Workflow task lease has expired and is waiting for recovery.",
                "lease_expired",
                json!({"task_status":"leased","lease_owner":owner,"lease_expires_at":wire(expires)}),
            ));
        }
        if lease_owner != owner {
            return Err(refused(
                "Workflow task lease is owned by another worker.",
                "lease_owner_mismatch",
                json!({"lease_owner":owner}),
            ));
        }
        let current = DB::number(task, "attempt_count")?;
        if current > 0 && attempt.as_i64() != Some(current) {
            return Err(refused(
                "Workflow task lease attempt does not match the current claim.",
                "workflow_task_attempt_mismatch",
                json!({"current_attempt":current}),
            ));
        }
        Self::verify_lease_credential(tx, &DB::string(task, "namespace")?, lease_owner, body).await?;
        // Server #1181: a v2 continuation's carried claim fenced this owner's
        // registration moments ago under the same transition lock.
        if tx.fresh_lease_owner.as_deref() != Some(lease_owner)
            && let Some(reason) = Self::lease_owner_refusal(tx, &DB::string(task, "namespace")?, lease_owner, stale_after_seconds).await?
        {
            return Err(refused(
                "Workflow task lease owner is no longer an active worker.",
                reason,
                json!({"task_status":"leased","lease_owner":lease_owner,"lease_expires_at":wire(expires)}),
            ));
        }
        Ok(())
    }

    /// `WorkflowTaskPoller::recoverUnavailableLeases`, for a workflow probe
    /// that claimed nothing. Native's candidates already lease expired
    /// leases again (`recoverExpiredTaskLease` fences no one), so what remains
    /// is an abandoned lease: unexpired, on the polled queue, held by an
    /// owner whose registration is missing or no longer fresh. Up to the scan
    /// limit (DW_EXPIRED_WORKFLOW_TASK_RECOVERY_SCAN_LIMIT), earliest lease
    /// first, each is recovered as `recoverAbandonedTaskLease` recovers it:
    /// checked again under the transition lock, its owner fenced as
    /// superseded and the task repaired (`expired_workflow_task_lease`), ready
    /// for the next claim. Whether anything was recovered.
    async fn recover_abandoned_workflow_leases(&self, queue: &str) -> Result<bool> {
        // The reads outside the transition lock share one budgeted probe
        // connection, back in the pool before the first recovery
        // transaction, so a held workflow poll's recovery check never
        // occupies the last pool slot (Server #1204). An error drops it,
        // which still frees its slot only once the return finishes.
        let mut reads = self.probe_connection().await?;
        // One read: the queue's lease owners with their registrations; an
        // owner without one joins nulls.
        let owners = Self::query("SELECT DISTINCT t.lease_owner,w.status,w.last_heartbeat_at FROM workflow_tasks t LEFT JOIN workflow_worker_registrations w ON w.namespace=t.namespace AND w.worker_id=t.lease_owner WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type='workflow' AND t.status='leased' AND t.lease_owner IS NOT NULL")
            .bind(self.namespace.as_ref())
            .bind(queue)
            .fetch_all(reads.get())
            .await?;
        let mut stale = Vec::new();
        for row in &owners {
            let owner = DB::string(row, "lease_owner")?;
            if !owner.trim().is_empty() && !super::worker_poll_fence::owner_fresh::<DB>(Some(row), self.worker_stale_after_seconds)? {
                stale.push(owner);
            }
        }
        if stale.is_empty() {
            reads.finish().await;
            return Ok(false);
        }
        let limit = self.workflow_task_recovery_scan_limit.max(1);
        let at = now();
        let mut candidates = Vec::new();
        for owner in &stale {
            let rows = Self::query("SELECT id,lease_owner,attempt_count,lease_expires_at FROM workflow_tasks WHERE namespace=$1 AND queue=$2 AND task_type='workflow' AND status='leased' AND lease_owner=$3 ORDER BY lease_expires_at,id LIMIT $4")
                .bind(self.namespace.as_ref())
                .bind(queue)
                .bind(owner.as_str())
                .bind(limit)
                .fetch_all(reads.get())
                .await?;
            for row in rows {
                if let Some(expires) = DB::optional_instant(&row, "lease_expires_at")?.filter(|expires| *expires > at) {
                    candidates.push((expires, DB::string(&row, "id")?, owner.clone(), DB::number(&row, "attempt_count")?));
                }
            }
        }
        reads.finish().await;
        candidates.sort();
        candidates.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        let mut recovered = false;
        for (_, id, owner, attempt) in candidates {
            let mut tx = self.begin().await?;
            let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND namespace=$2")
                .bind(&id).bind(self.namespace.as_ref()).fetch_optional(&mut *tx).await?
            else {
                tx.rollback().await?;
                continue;
            };
            // The lease attempt is the hand-off boundary: a completion that
            // committed first, a renewal, or an owner that reported again
            // leaves the task alone.
            let unchanged = DB::string(&task, "task_type")? == "workflow"
                && DB::string(&task, "status")? == "leased"
                && DB::optional_string(&task, "lease_owner")?.as_deref() == Some(owner.as_str())
                && DB::number(&task, "attempt_count")? == attempt
                && DB::optional_instant(&task, "lease_expires_at")?.is_some_and(|expires| expires > now());
            if !unchanged || Self::lease_owner_fresh(&mut tx, self.namespace.as_ref(), &owner, self.worker_stale_after_seconds).await? {
                tx.rollback().await?;
                continue;
            }
            Self::query("UPDATE workflow_worker_registrations SET status='superseded' WHERE namespace=$1 AND worker_id=$2")
                .bind(self.namespace.as_ref())
                .bind(owner.as_str())
                .execute(&mut *tx)
                .await?;
            self.repair_abandoned_task(&mut tx, &task, self.repair_codec.clone()).await?;
            tx.commit().await?;
            recovered = true;
        }
        Ok(recovered)
    }

    /// [`Self::fence`], then the lease owner's registration token
    /// (`lease_credentials`).
    pub(super) async fn fence_credentialed(tx: &mut Transaction<'_, DB>, task: &DB::Row, body: &Value) -> Result<()> {
        Self::fence(task, body)?;
        Self::verify_lease_credential(tx, &DB::string(task, "namespace")?, text(body, "lease_owner")?, body).await
    }

    pub(super) fn fence(task: &DB::Row, body: &Value) -> Result<()> {
        if DB::string(task, "status")? != "leased" {
            return Err(refuse(StatusCode::CONFLICT, "task_not_leased"));
        }
        if DB::optional_string(task, "lease_owner")?.as_deref() != Some(text(body, "lease_owner")?)
        {
            return Err(refuse(StatusCode::CONFLICT, "lease_owner_mismatch"));
        }
        if DB::string(task, "task_type")? == "workflow"
            && body["workflow_task_attempt"].as_i64() != Some(DB::number(task, "attempt_count")?)
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_task_attempt_mismatch",
            ));
        }
        if DB::optional_instant(task, "lease_expires_at")?.is_none_or(|expires| expires <= now()) {
            return Err(refuse(StatusCode::CONFLICT, "lease_expired"));
        }
        Ok(())
    }

    /// An activity result for a run that completed or failed while the
    /// activity was open: PHP's `run_closed` outcome, recorded nowhere.
    /// Cancelled and terminated runs keep their own receipts.
    pub(super) async fn closed_run_outcome(
        tx: &mut Transaction<'_, DB>,
        task: &DB::Row,
        body: &Value,
        outcome: &str,
    ) -> Result<()> {
        if DB::string(task, "status")? != "leased"
            || DB::optional_string(task, "lease_owner")?.as_deref() != Some(text(body, "lease_owner")?)
        {
            return Ok(());
        }
        // The whole row: `activity_run` reads it next (Server #1683).
        let status = Self::transition_run_status(tx, &DB::string(task, "workflow_run_id")?, true).await?;
        if !matches!(status.as_str(), "completed" | "failed") {
            return Ok(());
        }
        Err(super::RuntimeError::Protocol {
            status: StatusCode::CONFLICT,
            response: json!({"task_id": DB::string(task, "id")?, "activity_attempt_id": text(body, "activity_attempt_id")?,
                "outcome": outcome, "recorded": false, "reason": "run_closed", "next_task_id": null}),
        })
    }

    pub(super) async fn active_run(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Arc<DB::Row>> {
        let run = Self::run_row(tx, run_id).await?;
        if !matches!(
            DB::string(&run, "status")?.as_str(),
            "pending" | "running" | "waiting"
        ) {
            return Err(refuse(StatusCode::CONFLICT, "run_closed"));
        }
        if DB::optional_string(&run, "cancellation_request_command_id")?.is_some()
            && DB::optional_instant(&run, "cancellation_deadline_at")?
                .is_none_or(|deadline| deadline <= now())
        {
            return Err(refuse(
                StatusCode::CONFLICT,
                "cancellation_deadline_expired",
            ));
        }
        tx.remember_run_tags(run_id,&run);
        Ok(run)
    }

    async fn run_tags(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<RunTags> {
        if let Some(tags) = tx.run_tags.get(run_id) { return Ok(tags.clone()); }
        let row = Self::query("SELECT namespace,priority,fairness_key,fairness_weight,compatibility FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut **tx).await?;
        let tags = RunTags::from_row::<DB>(&row)?;
        tx.run_tags.insert(run_id.to_owned(),tags.clone());
        Ok(tags)
    }

    pub(super) async fn create_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        kind: &str,
        payload: Value,
    ) -> Result<String> {
        Self::create_task_dispatched(tx, run_id, queue, kind, payload, true).await
    }

    /// Select a new run's replay format before publishing its first workflow task.
    /// Retries get their own decision. A continue-as-new successor inherits its
    /// predecessor's format through the continuation transition.
    pub(super) async fn create_initial_workflow_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
    ) -> Result<String> {
        use super::workflow_turns::{ENROLLMENT, Enrollment};

        let enrolled = match tx.workflow_turn_enrollment {
            Enrollment::Disabled => false,
            #[cfg(debug_assertions)]
            Enrollment::Always | Enrollment::ChildInputFixture | Enrollment::GroupedInputFixture => true,
            Enrollment::ReadyCohort { stale_after } => {
                let namespace = Self::run_tags(tx, run_id).await?.namespace;
                let cohort = Self::live_workflow_poller_manifests(tx, &namespace, queue, stale_after).await?;
                !cohort.is_empty() && cohort.iter().all(super::workflow_turns::supported)
            }
        };
        let mut payload = json!({});
        if enrolled {
            payload[ENROLLMENT] = json!(true);
        }
        Self::create_task(tx, run_id, queue, "workflow", payload).await
    }

    /// A signal, update or follow-on predicate evaluation starts with one
    /// clock candidate. Keep it in the task payload so retries copy the
    /// original value and repairs cannot invent a value for a lost task.
    pub(super) async fn create_condition_input_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        mut payload: Value,
    ) -> Result<String> {
        payload[super::condition_resolution_clock::CLOCK] =
            super::condition_resolution_clock::candidate(now());
        Self::create_task(tx, run_id, queue, "workflow", payload).await
    }

    /// The task that delivers a signal: the run's unclaimed update evaluation
    /// when `next_message_task` found one, or a new task.
    ///
    /// Claims and this transition share the transition lock, so the
    /// evaluation is still unclaimed here. If the retarget changes no row
    /// anyway, the signal gets its own task, as it does after a worker has
    /// claimed the evaluation (#1688 would otherwise return).
    pub(super) async fn signal_resume_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        evaluation: Option<&str>,
        payload: Value,
    ) -> Result<String> {
        if let Some(task_id) = evaluation
            && Self::retarget_condition_input_task(tx, run_id, task_id, payload.clone()).await?
        {
            return Ok(task_id.to_owned());
        }
        Self::create_condition_input_task(tx, run_id, queue, payload).await
    }

    /// Server #1688: give a ready task that no worker has claimed a new
    /// resume source. Its row, routing and ready time stay. The payload is
    /// replaced along with its clock candidate, which no claim has offered.
    /// A candidate from before the new input could precede it.
    ///
    /// The caller holds the transition lock that every claim also takes
    /// (`Store::begin`/`begin_on`): the in-process transition queue, then
    /// `BEGIN IMMEDIATE` on SQLite, the transaction advisory lock on
    /// PostgreSQL and the `dw_server_schema` row lock on MySQL. A worker
    /// cannot lease the task between the caller's read and this write. The
    /// guard re-checks it anyway, and this returns whether exactly one
    /// ready, never-leased row changed. The payload always changes (a new
    /// clock), so MySQL's changed-row count agrees with the matched row.
    pub(super) async fn retarget_condition_input_task(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
        mut payload: Value,
    ) -> Result<bool> {
        let at = now();
        payload[super::condition_resolution_clock::CLOCK] = super::condition_resolution_clock::candidate(at);
        let result = Self::query("UPDATE workflow_tasks SET payload=$1,updated_at=$2 WHERE id=$3 AND workflow_run_id=$4 AND task_type='workflow' AND status='ready' AND leased_at IS NULL")
            .bind(DB::document(&payload)).bind(DB::bind_time(at)).bind(task_id).bind(run_id)
            .execute(&mut **tx).await?;
        let retargeted = DB::affected(result) == 1;
        if retargeted {
            tx.summary_changed(run_id);
        }
        Ok(retargeted)
    }

    /// Read the latest checkpoint on the logical activity across its previous
    /// attempts. A liveness-only heartbeat does not replace checkpoint details.
    async fn last_heartbeat(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        activity_id: &str,
    ) -> Result<(Value, Value)> {
        let options = Self::query("SELECT activity_options FROM activity_executions WHERE id=$1")
            .bind(activity_id).fetch_optional(&mut **tx).await?
            .map(|row| DB::optional_document_row(&row, "activity_options")).transpose()?.flatten();
        if let Some(late) = super::activity_attempts::late_heartbeat(options.as_ref()) {
            return Ok(late);
        }
        let event = Self::query(DB::ACTIVITY_HEARTBEAT_CHECKPOINT_SQL)
            .bind(run_id)
            .bind(activity_id)
            .fetch_optional(&mut **tx)
            .await?;
        let Some(event) = event else {
            return Ok((Value::Null, Value::Null));
        };
        let payload = DB::document_row(&event, "payload")?;
        Ok((
            payload["progress"]["details"].clone(),
            payload["heartbeat_at"].clone(),
        ))
    }

    /// A new ready task. As PHP in poll mode, a task it dispatches is stamped
    /// dispatched when created; one it leaves to pollers is not.
    pub(super) async fn create_task_dispatched(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        queue: &str,
        kind: &str,
        payload: Value,
        dispatched: bool,
    ) -> Result<String> {
        tx.summary_changed(run_id);
        let task_id = id();
        // A task carries its run's priority and fairness tags, as in PHP.
        let tags = Self::run_tags(tx,run_id).await?;
        let namespace = &tags.namespace;
        let created = now();
        let dispatched_at = dispatched.then_some(created);
        let fairness_key = tags.fairness_key.as_deref();
        Self::query("INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,payload,queue,available_at,namespace,created_at,updated_at,last_dispatched_at,last_dispatch_attempt_at,priority,fairness_key,fairness_weight,compatibility,ready_origin_at) VALUES ($1,$2,$3,'ready',$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)")
        .bind(&task_id).bind(run_id).bind(kind).bind(DB::document(&payload)).bind(queue).bind(DB::bind_time(created)).bind(namespace)
        .bind(DB::bind_time(created)).bind(DB::bind_time(created)).bind(DB::optional_time(dispatched_at)).bind(DB::optional_time(dispatched_at))
        .bind(tags.priority).bind(fairness_key).bind(tags.fairness_weight)
        .bind(tags.compatibility.as_deref())
        .bind(DB::optional_time(matches!(kind, "workflow" | "activity").then_some(created)))
        .execute(&mut **tx).await?;
        Ok(task_id)
    }

    pub(super) async fn append(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: Value,
        task_id: Option<&str>,
        command_id: Option<&str>,
    ) -> Result<()> {
        Self::append_at(tx, run_id, event_type, payload, task_id, command_id, None).await
    }

    pub(super) async fn append_at(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: Value,
        task_id: Option<&str>,
        command_id: Option<&str>,
        recorded_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        Self::record(tx, run_id, event_type, payload, task_id, command_id, recorded_at, true).await.map(|_| ())
    }

    pub(super) async fn append_turn_application(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
        ordinal: Option<i64>,
        event_type: &str,
        payload: Value,
        command_id: Option<&str>,
    ) -> Result<()> {
        let event = Self::record(tx, run_id, event_type, payload, Some(task_id), command_id, None, true).await?;
        if let Some(ordinal) = ordinal {
            Self::record_workflow_turn_input(tx, run_id, ordinal, task_id, &event).await?;
        }
        Ok(())
    }

    /// Records an event and returns its id. A command id names the command
    /// without copying its snapshot, as PHP does for a bare id string.
    pub(super) async fn append_returning(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: Value,
        task_id: Option<&str>,
        command_id: Option<&str>,
    ) -> Result<String> {
        Self::record(tx, run_id, event_type, payload, task_id, command_id, None, false).await
    }

    /// Records an event linked to a command by id only, as PHP does when it
    /// passes a command id string rather than the command model: the event
    /// carries no command snapshot.
    pub(super) async fn append_by_command_id(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        payload: Value,
        task_id: Option<&str>,
        command_id: &str,
    ) -> Result<()> {
        Self::record(tx, run_id, event_type, payload, task_id, Some(command_id), None, false).await.map(|_| ())
    }

    pub(super) async fn allocate_history_sequences(
        tx: &mut Transaction<'_, DB>, run_id: &str, count: usize,
    ) -> Result<Vec<i64>> {
        let sequences = Self::advance_history_sequences(tx, run_id, count).await?;
        if let Some(last) = sequences.last() {
            tx.remember_history_sequence(run_id, *last);
        }
        Ok(sequences)
    }

    async fn advance_history_sequences(
        tx: &mut Transaction<'_, DB>, run_id: &str, count: usize,
    ) -> Result<Vec<i64>> {
        if count == 0 { return Ok(Vec::new()); }
        let count_i64 = i64::try_from(count)
            .map_err(|_| refuse(StatusCode::CONFLICT, "history_sequence_exhausted"))?;
        if let Some(maximum) = DB::HISTORY_SEQUENCE_MAX.checked_sub(count_i64).filter(|value| *value >= 0) {
            let last = if DB::HISTORY_ADVANCE_RETURNS_ROW {
                Self::query(DB::HISTORY_BATCH_ADVANCE_SQL).bind(count_i64).bind(run_id).bind(maximum)
                    .fetch_optional(&mut **tx).await?
                    .map(|row| DB::number(&row, "last_history_sequence")).transpose()?
            } else {
                let result = Self::query(DB::HISTORY_BATCH_ADVANCE_SQL)
                    .bind(count_i64).bind(run_id).bind(maximum).execute(&mut **tx).await?;
                let last = DB::advanced_history_sequence(&result);
                if DB::affected(result) == 1 {
                    Some(last.filter(|value| *value >= count_i64)
                        .ok_or_else(|| refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_history_sequence"))?)
                } else { None }
            };
            if let Some(last) = last {
                return Ok((last - count_i64 + 1..=last).collect());
            }
        }
        // Retain the single-event path's typed reads and refusals for a
        // missing, noncanonical or exhausted counter. No partial batch commits.
        let mut sequences = Vec::with_capacity(count);
        for _ in 0..count {
            sequences.push(Self::allocate_history_sequence(tx, run_id).await?);
        }
        Ok(sequences)
    }

    pub(super) async fn allocate_history_sequence(
        tx: &mut Transaction<'_, DB>, run_id: &str,
    ) -> Result<i64> {
        let sequence = Self::advance_history_sequence(tx, run_id).await?;
        tx.remember_history_sequence(run_id, sequence);
        Ok(sequence)
    }

    async fn advance_history_sequence(
        tx: &mut Transaction<'_, DB>, run_id: &str,
    ) -> Result<i64> {
        if DB::HISTORY_ADVANCE_RETURNS_ROW {
            if let Some(row) = Self::query(DB::HISTORY_ADVANCE_SQL)
                .bind(run_id).bind(DB::HISTORY_SEQUENCE_MAX).fetch_optional(&mut **tx).await?
            {
                return DB::number(&row, "last_history_sequence");
            }
        } else {
            let result = Self::query(DB::HISTORY_ADVANCE_SQL)
                .bind(run_id).bind(DB::HISTORY_SEQUENCE_MAX).execute(&mut **tx).await?;
            let sequence = DB::advanced_history_sequence(&result);
            if DB::affected(result) == 1 {
                return sequence.filter(|sequence| *sequence > 0).ok_or_else(||
                    refuse(StatusCode::INTERNAL_SERVER_ERROR, "invalid_history_sequence"));
            }
        }
        // Missing, exhausted or noncanonical stored counters take the original
        // typed read/write path, preserving its refusal and overflow behavior.
        Self::allocate_history_sequence_fallback(tx, run_id).await
    }

    pub(super) async fn allocate_history_sequence_fallback(
        tx: &mut Transaction<'_, DB>, run_id: &str,
    ) -> Result<i64> {
        let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id)
            .fetch_one(&mut **tx)
            .await?;
        let sequence = DB::number(&row, "last_history_sequence")?
            .checked_add(1)
            .ok_or_else(|| refuse(StatusCode::CONFLICT, "history_sequence_exhausted"))?;
        Self::query("UPDATE workflow_runs SET last_history_sequence=$1 WHERE id=$2")
            .bind(sequence)
            .bind(run_id)
            .execute(&mut **tx)
            .await?;
        Ok(sequence)
    }

    #[allow(clippy::too_many_arguments)]
    async fn record(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        event_type: &str,
        mut payload: Value,
        task_id: Option<&str>,
        command_id: Option<&str>,
        recorded_at: Option<DateTime<Utc>>,
        command_snapshot: bool,
    ) -> Result<String> {
        if Self::record_activity_step(tx, run_id, event_type, &mut payload, task_id, recorded_at.unwrap_or_else(now)).await? {
            return Ok(id());
        }
        let sequence = Self::allocate_history_sequence(tx, run_id).await?;
        Self::record_allocated(tx, run_id, sequence, event_type, payload, task_id, command_id, recorded_at, command_snapshot).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_allocated(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        sequence: i64,
        event_type: &str,
        payload: Value,
        task_id: Option<&str>,
        command_id: Option<&str>,
        recorded_at: Option<DateTime<Utc>>,
        command_snapshot: bool,
    ) -> Result<String> {
        let recorded_at = recorded_at.unwrap_or_else(now);
        let mut payload = payload;
        // `WorkflowHistoryEvent::record`: an event PHP records with its task
        // model carries that task's snapshot.
        if let Some(task_id) = task_id
            && TASK_SNAPSHOT_EVENTS.contains(&event_type)
            && payload.as_object().is_some_and(|fields| !fields.contains_key("task"))
            && let Some(task) = Self::query("SELECT * FROM workflow_tasks WHERE id=$1 AND workflow_run_id=$2")
                .bind(task_id)
                .bind(run_id)
                .fetch_optional(&mut **tx)
                .await?
        {
            // Only the run's own task: another run's is never copied.
            payload["task"] = Self::task_snapshot(&task)?;
        }
        // An event recorded with a command carries that command's snapshot.
        if let Some(command_id) = command_id.filter(|_| command_snapshot)
            && payload.as_object().is_some_and(|fields| !fields.contains_key("command"))
            && let Some(snapshot) = Self::command_snapshot(tx, command_id).await?
        {
            payload["command"] = snapshot;
        }
        // A metered completion (Workflow #930) charges the event as stored.
        tx.charge_event(event_type, &payload)?;
        if let Some(events) = tx.remembered_events.as_mut() {
            events.push((event_type.to_owned(), payload.clone()));
        }
        let event_id = id();
        Self::query("INSERT INTO workflow_history_events(id,workflow_run_id,sequence,event_type,payload,workflow_task_id,workflow_command_id,recorded_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(&event_id).bind(run_id).bind(sequence).bind(event_type).bind(DB::document(&payload)).bind(task_id).bind(command_id).bind(DB::bind_time(recorded_at)).execute(&mut **tx).await?;
        if matches!(event_type, "ActivityScheduled" | "ChildWorkflowScheduled")
            && payload[super::workflow_turns::GROUP_INPUT_AUTHORING] == true
        {
            Self::record_group_input_requirement(tx, run_id, sequence).await?;
        }
        if event_type == super::sdk_behavior_flags::ACTIVATED {
            Self::record_sdk_behavior_flag_activation(tx, run_id, sequence).await?;
        }
        Self::project_event(tx, run_id, event_type, &payload, recorded_at).await?;
        if let Some(reason) = closed_reason(event_type) {
            Self::settle_closed_wait_timeouts(tx, run_id, recorded_at).await?;
            let task = payload.get("task").cloned();
            Box::pin(Self::reject_received_signals(tx, run_id, reason, task_id, task)).await?;
        }
        tx.summary_changed(run_id);
        Ok(event_id)
    }

    pub(super) async fn project_event(
        tx: &mut Transaction<'_, DB>, run_id: &str, event_type: &str,
        payload: &Value, recorded_at: DateTime<Utc>,
    ) -> Result<()> {
        Self::project_activity_wait_event(tx, run_id, event_type, payload, recorded_at).await?;
        Self::project_timer_wait_event(tx, run_id, event_type, payload, recorded_at).await?;
        Self::project_signal_wait_event(tx, run_id, event_type, payload, recorded_at).await?;
        Self::project_condition_wait_event(tx, run_id, event_type, payload, recorded_at).await?;
        Self::project_child_wait_event(tx, run_id, event_type, payload, recorded_at).await?;
        Self::project_update_wait_event(tx, run_id, event_type, payload, recorded_at).await
    }

    /// `PendingSignalCloser::closeForTerminalEvent`: once a run closes, each
    /// signal it received but never applied is rejected, in arrival order.
    /// The original command keeps its acceptance; `SignalRejected` records
    /// the later disposition. PHP records it with the signal's command id,
    /// so it has no command snapshot, and with the terminal event's task, so
    /// it repeats that event's task snapshot.
    async fn reject_received_signals(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        terminal_reason: &str,
        task_id: Option<&str>,
        task: Option<Value>,
    ) -> Result<()> {
        let signals = Self::query("SELECT id,workflow_command_id,signal_name,signal_wait_id,command_sequence FROM workflow_signal_records WHERE workflow_run_id=$1 AND status='received' ORDER BY CASE WHEN command_sequence IS NULL THEN 1 ELSE 0 END,command_sequence,received_at,id")
            .bind(run_id).fetch_all(&mut **tx).await?;
        for signal in signals {
            let (signal_id, command_id) = (DB::string(&signal, "id")?, DB::string(&signal, "workflow_command_id")?);
            let closed_at = now();
            Self::query("UPDATE workflow_signal_records SET status='rejected',outcome='rejected_not_active',rejection_reason='run_closed_before_signal_applied',rejected_at=$1,closed_at=$2 WHERE id=$3")
                .bind(DB::bind_time(closed_at)).bind(DB::bind_time(closed_at)).bind(&signal_id).execute(&mut **tx).await?;
            let mut payload = json!({"workflow_command_id": command_id, "signal_id": signal_id,
                "signal_name": DB::string(&signal, "signal_name")?,
                "signal_wait_id": DB::optional_string(&signal, "signal_wait_id")?,
                "command_sequence": DB::optional_number(&signal, "command_sequence")?,
                "rejection_reason": "run_closed_before_signal_applied", "terminal_reason": terminal_reason});
            if let Some(task) = &task {
                payload["task"] = task.clone();
            }
            Self::append_by_command_id(tx, run_id, "SignalRejected", payload, task_id, &command_id).await?;
        }
        Ok(())
    }

    /// `WorkerTerminalEventAttribution::record`: the completion or failure a
    /// workflow task recorded names the worker that reported it, in the same
    /// transaction.
    async fn attribute_worker_terminal(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task_id: &str,
        worker: &super::runtime_credentials::Principal,
    ) -> Result<()> {
        let Some(event) = Self::query("SELECT id,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND workflow_task_id=$2 AND event_type IN ('WorkflowCompleted','WorkflowFailed') ORDER BY sequence DESC LIMIT 1")
            .bind(run_id)
            .bind(task_id)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(());
        };
        let mut payload = DB::document_row(&event, "payload")?;
        let recorded = super::history_meter::php_json_len(&payload);
        super::command_context::worker_terminal(&mut payload, &DB::string(&event, "event_type")?, worker);
        // The event was charged as recorded; the attribution's growth is
        // charged before the update (Workflow #930).
        tx.charge_bytes(super::history_meter::php_json_len(&payload).saturating_sub(recorded))?;
        // The only in-place history change: a cached read would miss it.
        tx.scope_history = None;
        Self::query("UPDATE workflow_history_events SET payload=$1 WHERE id=$2")
            .bind(DB::document(&payload))
            .bind(DB::string(&event, "id")?)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// `WorkflowHistoryEvent::commandSnapshot` of a stored command. A
    /// signal's or update's name comes from its record, as PHP reads it from
    /// the command payload.
    pub(super) async fn command_snapshot(tx: &mut Transaction<'_, DB>, command_id: &str) -> Result<Option<Value>> {
        let Some(row) = Self::query("SELECT * FROM workflow_commands WHERE id=$1")
            .bind(command_id)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(None);
        };
        let command_type = DB::optional_string(&row, "command_type")?;
        let target_name = match command_type.as_deref() {
            Some("signal") => Self::query("SELECT signal_name FROM workflow_signal_records WHERE workflow_command_id=$1 AND workflow_instance_id=$2")
                .bind(command_id).bind(DB::string(&row, "workflow_instance_id")?).fetch_optional(&mut **tx).await?
                .map(|record| DB::optional_string(&record, "signal_name")).transpose()?.flatten(),
            Some("update") => Self::query("SELECT update_name FROM workflow_updates WHERE workflow_command_id=$1 AND workflow_instance_id=$2")
                .bind(command_id).bind(DB::string(&row, "workflow_instance_id")?).fetch_optional(&mut **tx).await?
                .map(|record| DB::optional_string(&record, "update_name")).transpose()?.flatten(),
            _ => None,
        };
        let time = |field: &str| -> Result<Option<String>> {
            Ok(DB::optional_instant(&row, field)?.map(|at| at.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()))
        };
        Ok(Some(super::command_context::snapshot(super::command_context::CommandColumns {
            id: command_id.to_owned(),
            sequence: DB::optional_number(&row, "command_sequence")?,
            message_sequence: DB::optional_number(&row, "message_sequence")?,
            command_type,
            target_scope: DB::optional_string(&row, "target_scope")?,
            requested_run_id: DB::optional_string(&row, "requested_workflow_run_id")?,
            resolved_run_id: DB::optional_string(&row, "resolved_workflow_run_id")?,
            target_name,
            payload_codec: DB::optional_string(&row, "payload_codec")?,
            payload: DB::optional_string(&row, "payload")?,
            source: DB::optional_string(&row, "source")?,
            context: DB::optional_document_row(&row, "context")?.unwrap_or(Value::Null),
            request_id: DB::optional_string(&row, "request_id")?,
            status: DB::optional_string(&row, "status")?,
            outcome: DB::optional_string(&row, "outcome")?,
            rejection_reason: DB::optional_string(&row, "rejection_reason")?,
            accepted_at: time("accepted_at")?,
            applied_at: time("applied_at")?,
            rejected_at: time("rejected_at")?,
        })))
    }

    pub(super) fn scheduled_activity_payload(activity: &DB::Row) -> Result<Value> {
        let mut payload = Self::activity_payload(activity)?;
        if let Some(options) = DB::optional_document_row(activity, "activity_options")?
            && let Some(seconds) = options[super::activity_deadlines::NAMESPACE_ATTEMPT_TIMEOUT].as_i64()
        {
            payload["activity"][super::activity_deadlines::NAMESPACE_ATTEMPT_TIMEOUT] = json!(seconds);
        }
        Ok(payload)
    }

    pub(super) fn activity_payload(activity: &DB::Row) -> Result<Value> {
        Self::activity_payload_after(activity, ActivityPayloadState::Stored)
    }

    fn activity_payload_after(
        activity: &DB::Row,
        state: ActivityPayloadState<'_>,
    ) -> Result<Value> {
        let (status, attempt_count, attempt_id) = match state {
            ActivityPayloadState::Started { attempt_id, attempt, .. } =>
                ("running".to_owned(), attempt, Some(attempt_id.to_owned())),
            _ => (
                if matches!(state, ActivityPayloadState::Completed(_)) {
                    "completed".to_owned()
                } else {
                    DB::string(activity, "status")?
                },
                DB::number(activity, "attempt_count")?,
                DB::optional_string(activity, "current_attempt_id")?,
            ),
        };
        let (closed_at, exception) = match state {
            ActivityPayloadState::Completed(at) => (Some(at), None),
            _ => (
                DB::optional_instant(activity, "closed_at")?,
                DB::optional_string(activity, "exception")?.map(|value| wire(&value)),
            ),
        };
        let mut payload = json!({"activity_execution_id": DB::string(activity,"id")?, "activity_type": DB::string(activity,"activity_type")?,
        "activity_class": DB::string(activity,"activity_class")?, "sequence": DB::number(activity,"sequence")?,
        "activity": {"id":DB::string(activity,"id")?,"idempotency_key":DB::string(activity,"id")?,
            "sequence":DB::number(activity,"sequence")?,"type":DB::string(activity,"activity_type")?,
            "class":DB::string(activity,"activity_class")?,"local_activity":false,
            "activity_type": DB::string(activity,"activity_type")?, "arguments": DB::optional_string(activity,"arguments")?.map(|arguments| wire(&arguments)),
            "retry_policy":DB::optional_document_row(activity,"retry_policy")?,
            "status":status, "attempt_count":attempt_count, "closed_at":closed_at,
            "attempt_id":attempt_id, "exception":exception,
            "payload_codec": "avro", "queue": DB::string(activity,"queue")?}});
        let metadata = super::selections::activity_metadata(DB::optional_document_row(
            activity,
            "parallel_group_path",
        )?)?;
        super::selections::merge(&mut payload, &metadata);
        // `ActivitySnapshot::fromExecution` names the options' cancellation
        // policy and scope when set.
        if let Some(options) = DB::optional_document_row(activity, "activity_options")? {
            for field in ["cancellation_policy", "cancellation_scope_id"] {
                if let Some(value) = options[field].as_str() {
                    payload["activity"][field] = json!(value);
                }
            }
            // `ActivitySnapshot::fromExecution` records a session activity's
            // routing, which SDK replay compares with the authored call.
            if options["worker_session"].is_object() {
                payload["activity"]["worker_session"] = options["worker_session"].clone();
            }
            // `ActivitySnapshot::fromExecution`: an abandoned activity names
            // the lifetime it keeps after the run stops waiting.
            if options["cancellation_policy"] == "abandon"
                && let Some(deadline) = DB::optional_instant(activity, "schedule_to_close_deadline_at")?
            {
                payload["activity"]["schedule_to_close_deadline_at"] = json!(deadline.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string());
            }
        }
        // Released history readers retain the first claim and heartbeat across
        // a retry even while the next attempt has not produced new progress.
        if let ActivityPayloadState::Started { started_at, .. } = state {
            payload["activity"]["started_at"] = json!(started_at);
        } else {
            for field in ["started_at", "last_heartbeat_at"] {
                if let Some(value) = DB::optional_instant(activity, field)? {
                    payload["activity"][field] = json!(value);
                }
            }
        }
        if payload["activity"]["arguments"].is_null() {
            payload["activity"].as_object_mut().unwrap().remove("arguments");
        }
        // History names what the code named; the policy in force stands
        // beside it (Server #2106).
        let (named, in_force) = super::activity_attempts::recorded_policy(
            DB::optional_document_row(activity, "retry_policy")?,
            DB::optional_document_row(activity, "activity_options")?.as_ref(),
        );
        payload["activity"]["retry_policy"] = named;
        if let Some(in_force) = in_force {
            payload["activity"][super::activity_attempts::IN_FORCE] = in_force;
        }
        if payload["activity"]["retry_policy"].is_null() {
            // A legacy absent snapshot stays absent in its durable history.
            // The activity claim may still advertise a nullable policy.
            payload["activity"]
                .as_object_mut()
                .unwrap()
                .remove("retry_policy");
        }
        Ok(payload)
    }

    pub(super) fn event(row: DB::Row) -> Result<Value> {
        Self::event_in(row, None)
    }

    /// An event, and with `namespace` the event as a task delivers it: the
    /// member `present_task_history` gives a workflow task's events.
    fn event_in(row: DB::Row, namespace: Option<&str>) -> Result<Value> {
        let event_type = DB::string(&row, "event_type")?;
        let payload =
            super::history_presentation::payload(DB::document_row(&row, "payload")?, &event_type);
        let mut event = json!({"id": DB::string(&row,"id")?, "sequence": DB::number(&row,"sequence")?, "event_type": DB::string(&row,"event_type")?,
        "payload": payload,
        // A Waterline v1 projection may hold untimed events; PHP reads them as null.
        "recorded_at": DB::optional_instant(&row,"recorded_at")?.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
        "workflow_task_id": DB::optional_string(&row,"workflow_task_id")?, "workflow_command_id": DB::optional_string(&row,"workflow_command_id")?});
        if let Some(namespace) = namespace {
            event["namespace"] = json!(namespace);
        }
        Ok(event)
    }

    /// The worker uses each event's namespace to prove retained-claim
    /// history. Initial polls, follow-up pages and tails share that shape.
    pub(super) async fn present_task_history(
        connection: &mut DB::Connection,
        run_id: &str,
        namespace: &str,
        events: &mut [Value],
    ) -> Result<()> {
        Self::present_task_history_at(connection, run_id, namespace, events, None).await
    }

    pub(super) async fn present_task_history_at(
        connection: &mut DB::Connection, run_id: &str, namespace: &str, events: &mut [Value],
        snapshot: Option<super::workflow_turns::HistorySnapshot>,
    ) -> Result<()> {
        for event in events.iter_mut() {
            event["namespace"] = json!(namespace);
        }
        Self::with_signal_sequences_at(connection, run_id, events, snapshot).await
    }

    /// A poll's whole history, read in bounded pages: published PHP sends
    /// every event unless the worker asks for pages.
    /// `WorkflowTaskPoller::historyEventsWithSignalArgumentEnvelopes`: the
    /// history a worker reads shows a consumed signal's workflow sequence on
    /// its `SignalReceived`, from the signal's record. The run's own history
    /// route shows the events as recorded. This late member is the only
    /// difference from the recorded event, and it never changes once present
    /// (docs/contracts/signal-received-late-sequence.md, Server #1878).
    pub(super) async fn with_signal_sequences(connection: &mut DB::Connection, run_id: &str, events: &mut [Value]) -> Result<()> {
        Self::with_signal_sequences_at(connection, run_id, events, None).await
    }

    async fn with_signal_sequences_at(
        connection: &mut DB::Connection, run_id: &str, events: &mut [Value],
        snapshot: Option<super::workflow_turns::HistorySnapshot>,
    ) -> Result<()> {
        if !events.iter().any(|event| event["event_type"] == "SignalReceived") {
            return Ok(());
        }
        // Only this page's signals, as PHP's `whereIn('id', $signalIds)` does:
        // the work stays bounded by the page, not by the run's signal count,
        // and the run fence keeps another run's record out.
        let ids = page_signal_ids(events);
        let mut sequences = std::collections::HashMap::new();
        for id in ids {
            // Later checkpoints can populate the signal's stored sequence.
            // Only expose it once the application belongs to this view.
            let row = if let Some(snapshot) = snapshot {
                Self::query(DB::WORKFLOW_TURN_SIGNAL_SQL).bind(run_id).bind(id.as_str())
                    .bind(snapshot.history_sequence).bind(snapshot.turn_sequence).fetch_optional(&mut *connection).await?
            } else {
                Self::query("SELECT workflow_sequence FROM workflow_signal_records WHERE id=$1 AND workflow_run_id=$2 AND workflow_sequence IS NOT NULL")
                    .bind(id.as_str()).bind(run_id).fetch_optional(&mut *connection).await?
            };
            if let Some(row) = row {
                sequences.insert(id, DB::number(&row, "workflow_sequence")?);
            }
        }
        fill_signal_sequences(events, &sequences);
        Ok(())
    }

    /// Query and update-validation task history: the late member only where
    /// `events`, the whole history the task delivers, hold the signal's
    /// application. A query with a history cutoff therefore never sees a
    /// signal applied after its cutoff (Server #1922). Published PHP's
    /// `WorkflowQueryTaskBroker::historyEventsWithSignalArgumentEnvelopes`
    /// read the record without that gate.
    pub(super) async fn with_applied_signal_sequences(
        connection: &mut DB::Connection, run_id: &str, events: &mut [Value],
    ) -> Result<()> {
        if !events.iter().any(|event| event["event_type"] == "SignalReceived") {
            return Ok(());
        }
        let applications = SignalApplications::read(events);
        let mut sequences = std::collections::HashMap::new();
        for id in page_signal_ids(events) {
            let Some(row) = Self::query(SIGNAL_APPLICATION_SQL).bind(id.as_str()).bind(run_id)
                .fetch_optional(&mut *connection).await?
            else {
                continue;
            };
            let instance = DB::optional_string(&row, "workflow_instance_id")?;
            if applications.holds(&id, &DB::string(&row, "workflow_command_id")?, instance.as_deref(),
                DB::optional_number(&row, "message_sequence")?)
            {
                sequences.insert(id, DB::number(&row, "workflow_sequence")?);
            }
        }
        fill_signal_sequences(events, &sequences);
        Ok(())
    }

    async fn whole_history(connection: &mut DB::Connection, run_id: &str, last: i64) -> Result<Vec<Value>> {
        let mut events = Vec::new();
        let mut after = 0;
        loop {
            let (page, next) = Self::history_page_connection_with_total(
                &mut *connection, run_id, after, 1000, (after == 0).then_some(last),
            ).await?;
            if let Some(last) = page.last() {
                after = last["sequence"].as_i64().unwrap_or(after);
            }
            events.extend(page);
            if next.is_none() {
                return Ok(events);
            }
        }
    }

    pub(super) async fn history_page_connection(
        connection: &mut DB::Connection,
        run_id: &str,
        after_sequence: i64,
        page_size: i64,
    ) -> Result<(Vec<Value>, Option<String>)> {
        Self::history_page_connection_with_total(connection, run_id, after_sequence, page_size, None).await
    }

    pub(super) async fn history_page_connection_with_total(
        connection: &mut DB::Connection,
        run_id: &str,
        after_sequence: i64,
        page_size: i64,
        known_total: Option<i64>,
    ) -> Result<(Vec<Value>, Option<String>)> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        // A workflow claim already read this run under the transition lock.
        // No intervening history write is allowed before its first page.
        let observed_total = if known_total.is_none() || cfg!(debug_assertions) {
            let row = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
                .bind(run_id).fetch_one(&mut *connection).await?;
            Some(DB::number(&row, "last_history_sequence")?)
        } else { None };
        let total = match known_total {
            Some(total) => {
                debug_assert_eq!(observed_total, Some(total), "claimed run history sequence changed before its first page");
                total
            }
            None => observed_total.expect("an unknown history total was read"),
        };
        let (events, next) = Self::history_page_through(connection, run_id, after_sequence, page_size, total).await?;
        Ok((events, next.map(|sequence| STANDARD.encode(sequence.to_string()))))
    }

    pub(super) async fn history_page_through(
        connection: &mut DB::Connection, run_id: &str, after_sequence: i64, page_size: i64, total: i64,
    ) -> Result<(Vec<Value>, Option<i64>)> {
        Self::task_history_page_through(connection, run_id, after_sequence, page_size, total, None).await
    }

    /// `history_page_through`, each event naming `namespace` as a workflow
    /// task's events do. Query and update-validation tasks carry this
    /// history: SDK scope replay checks every event's namespace (Server #1920).
    pub(super) async fn task_history_page_through(
        connection: &mut DB::Connection, run_id: &str, after_sequence: i64, page_size: i64, total: i64,
        namespace: Option<&str>,
    ) -> Result<(Vec<Value>, Option<i64>)> {
        if after_sequence >= total {
            return Ok((Vec::new(), None));
        }
        // Bound serialized history bytes before hydrating JSON. SQLite executes
        // on SQLx's connection worker, outside Tokio request executor threads.
        let rows = Self::query(DB::HISTORY_PAGE)
            .bind(run_id).bind(after_sequence).bind(total).bind(page_size)
            .fetch_all(&mut *connection).await?;
        let last = match rows.last() {
            Some(row) => DB::number(row, "sequence")?,
            None => after_sequence,
        };
        if rows.is_empty() && after_sequence < total {
            // Server #1365: retention deletes a pruned run's events and keeps
            // its `last_history_sequence`. No event remains to page, as
            // published PHP's query finds none, so the page is empty and
            // final. Only a retained event larger than the page budget is
            // refused.
            let pruned = Self::query("SELECT details_pruned_at FROM workflow_runs WHERE id=$1")
                .bind(run_id).fetch_one(&mut *connection).await?;
            if DB::optional_instant(&pruned, "details_pruned_at")?.is_some() {
                return Ok((Vec::new(), None));
            }
            return Err(refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "history_event_exceeds_page_budget",
            ));
        }
        let next = (last < total).then_some(last);
        Ok((
            rows.into_iter().map(|row| Self::event_in(row, namespace)).collect::<Result<_>>()?,
            next,
        ))
    }
}

/// A start's optional `nullable|integer|min:1` timeout. Absent or null means
/// no timeout, as in published PHP.
/// `request` arguments come from a control-plane `input`, which PHP refuses
/// as validation of `input.blob`; stored arguments keep `invalid`.
/// The workflow task failure request PHP accepts: a lease owner, an
/// attempt of at least 1, and a failure with a message and bounded optional
/// fields. Returns the failure.
pub(super) fn workflow_task_failure_shape(body: &Value) -> Result<&serde_json::Map<String, Value>> {
    let invalid = || refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_workflow_task_failure");
    text(body, "lease_owner")?;
    if body["workflow_task_attempt"].as_i64().is_none_or(|attempt| attempt < 1) {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"));
    }
    let failure = body["failure"].as_object().ok_or_else(invalid)?;
    if failure.get("message").and_then(Value::as_str).is_none_or(|message| message.trim().is_empty()) {
        return Err(invalid());
    }
    for (field, limit) in [("type", 512), ("reason", 191), ("stack_trace", usize::MAX)] {
        if failure.get(field).is_some_and(|value| {
            !value.is_null() && value.as_str().is_none_or(|text| text.chars().count() > limit)
        }) {
            return Err(invalid());
        }
    }
    if failure.get("sequence").is_some_and(|value| !value.is_null() && value.as_i64().is_none_or(|sequence| sequence < 1)) {
        return Err(invalid());
    }
    Ok(failure)
}

/// A workflow task failure that acknowledges a wait for history
/// (`WorkflowTaskWaitingForHistory`), by its type or message.
pub(super) fn waiting_acknowledgement(failure: &Value) -> bool {
    let kind = failure["type"]
        .as_str()
        .unwrap_or("")
        .trim_matches(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\0' | '\x0b'));
    let message = failure["message"].as_str().unwrap_or("");
    kind.eq_ignore_ascii_case("WorkflowTaskWaitingForHistory")
        || format!("{kind} {message}")
            .to_ascii_lowercase()
            .contains("workflow task waiting for scheduled history")
}

pub(super) async fn prepare_control_arguments(
    semaphore: Arc<Semaphore>,
    name: String,
    arguments: String,
    invalid: &'static str,
    request: bool,
) -> Result<PreparedControlArguments> {
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
    // A cancelled request cannot release this permit while its synchronous
    // official codec job is still running. Each runtime permits one such job.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let codec = crate::codec::ValueCodec::new()
            .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid))?;
        use crate::codec::OrderedValue as Ordered;
        let unreadable = || refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid);
        // PHP's `resolveToArray`: the blob decodes to a list, or to a
        // non-empty map whose values, in key order, are the arguments. The
        // blobs built here from the caller's arguments keep the caller's map
        // order inside each argument (Server #1794): equal requests still
        // prepare equal bytes, and the order is the writer's.
        let (values, arguments, ordered) = match codec.decode(&arguments) {
            Ok(crate::codec::Value::Array(values)) => {
                let Ok(Ordered::Array(ordered)) = codec.decode_ordered(&arguments) else { return Err(unreadable()) };
                (values, arguments, ordered)
            }
            Ok(crate::codec::Value::Map(entries)) if request && !entries.is_empty() => {
                let Ok(Ordered::Map(mut ordered)) = codec.decode_ordered(&arguments) else { return Err(unreadable()) };
                ordered.sort_by(|left, right| left.0.cmp(&right.0));
                let ordered: Vec<_> = ordered.into_iter().map(|(_, value)| value).collect();
                let encoded = codec
                    .encode_ordered_value(&Ordered::Array(ordered.clone()))
                    .map_err(|_| unreadable())?;
                (entries.into_values().collect(), encoded, ordered)
            }
            Ok(_) if request => return Err(super::input_envelope::not_a_list()),
            Err(error) if request => return Err(super::input_envelope::undecodable(&arguments, &error)),
            _ => return Err(unreadable()),
        };
        // `signalValueFromRecord`: no arguments apply as true, one as itself.
        let value = match ordered.as_slice() {
            [] => Ordered::Boolean(true),
            [value] => value.clone(),
            _ => Ordered::Array(ordered.clone()),
        };
        // The record's own keys in key order, as a `Value` map writes them.
        let command = Ordered::Map(vec![
            ("arguments".into(), Ordered::Array(ordered)),
            ("name".into(), Ordered::String(name)),
            ("validation_errors".into(), Ordered::Array(vec![])),
        ]);
        Ok(PreparedControlArguments {
            arguments,
            values,
            value: codec.encode_ordered_value(&value).map_err(|_| unreadable())?,
            command: codec.encode_ordered_value(&command).map_err(|_| unreadable())?,
        })
    })
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?
}

/// The Avro command payload of a rejected signal or update: its name, the
/// original arguments, the validation errors and any diagnostics.
pub(super) async fn prepare_rejected_command(
    semaphore: Arc<Semaphore>,
    name: String,
    values: Vec<crate::codec::Value>,
    validation_errors: Value,
    diagnostics: Value,
    unavailable: &'static str,
) -> Result<String> {
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, unavailable))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        use crate::codec::Value as Payload;
        // Only small server-authored diagnostics cross this conversion.
        // Original customer arguments remain official decoded Values, so a
        // JSON projection cannot round an int64 or turn bytes into strings.
        // Only an int64, such as a structural limit, is an exact number.
        fn diagnostic(value: Value) -> Option<Payload> {
            Some(match value {
                Value::Null => Payload::Null,
                Value::Bool(value) => Payload::Boolean(value),
                Value::String(value) => Payload::String(value),
                Value::Array(values) => {
                    Payload::Array(values.into_iter().map(diagnostic).collect::<Option<_>>()?)
                }
                Value::Object(values) => Payload::Map(
                    values
                        .into_iter()
                        .map(|(key, value)| Some((key, diagnostic(value)?)))
                        .collect::<Option<_>>()?,
                ),
                Value::Number(number) => Payload::Long(number.as_i64()?),
            })
        }
        let unavailable = || refuse(StatusCode::SERVICE_UNAVAILABLE, unavailable);
        let Some(Payload::Map(mut command)) = diagnostic(diagnostics) else {
            return Err(unavailable());
        };
        command.insert("name".into(), Payload::String(name));
        command.insert("arguments".into(), Payload::Array(values));
        command.insert(
            "validation_errors".into(),
            diagnostic(validation_errors).ok_or_else(unavailable)?,
        );
        crate::codec::ValueCodec::new()
            .and_then(|codec| codec.encode(&Payload::Map(command)))
            .map_err(|_| unavailable())
    })
    .await
    .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, unavailable))?
}

fn signal_argument_errors(contract: &Value, name: &str, values: &[crate::codec::Value]) -> Value {
    let parameters = contract["declared_signal_contracts"]
        .as_array()
        .and_then(|contracts| contracts.iter().find(|contract| contract["name"] == name))
        .and_then(|contract| contract["parameters"].as_array())
        .expect("validated signal contract");
    let mut errors = serde_json::Map::new();
    for (index, parameter) in parameters.iter().enumerate() {
        let label = parameter["name"].as_str().unwrap_or("arguments");
        let Some(value) = values.get(index) else {
            if parameter["required"] == true {
                errors.insert(
                    label.into(),
                    json!([format!("The {label} argument is required.")]),
                );
            }
            continue;
        };
        use crate::codec::Value as Payload;
        let valid = if matches!(value, Payload::Null) {
            parameter["allows_null"]
                .as_bool()
                .unwrap_or(parameter["type"].is_null() || parameter["type"] == "")
        } else {
            match parameter["type"].as_str() {
                None | Some("mixed") => true,
                Some("array") => matches!(value, Payload::Array(_) | Payload::Map(_)),
                Some("int") => matches!(value, Payload::Long(_)),
                Some("float") => matches!(value, Payload::Long(_) | Payload::Double(_)),
                Some("bool") => matches!(value, Payload::Boolean(_)),
                Some("string") => matches!(value, Payload::String(_)),
                _ => false,
            }
        };
        if !valid {
            let kind = parameter["type"].as_str().unwrap_or("mixed");
            errors.insert(
                label.into(),
                json!([format!("The {label} argument must be of type {kind}.")]),
            );
        }
    }
    if errors.is_empty() {
        errors.insert("arguments".into(), json!(["Unexpected signal arguments."]));
    }
    Value::Object(errors)
}

fn validate_signal_arguments(
    contract: &Value,
    name: &str,
    values: &[crate::codec::Value],
) -> Result<()> {
    validate_arguments(
        contract,
        "declared_signal_contracts",
        name,
        values,
        "unsupported_signal_contract",
        "invalid_signal_arguments",
    )
}

pub(super) fn validate_arguments(
    contract: &Value,
    field: &str,
    name: &str,
    values: &[crate::codec::Value],
    unsupported: &'static str,
    invalid: &'static str,
) -> Result<()> {
    let parameters = contract[field]
        .as_array()
        .and_then(|contracts| contracts.iter().find(|contract| contract["name"] == name))
        .and_then(|contract| contract["parameters"].as_array())
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, unsupported))?;
    let variadic = parameters
        .last()
        .is_some_and(|parameter| parameter["variadic"] == true);
    let fixed_count = parameters.len() - usize::from(variadic);
    if parameters.iter().enumerate().any(|(index, parameter)| {
        parameter["default_available"] == true
            || (parameter["variadic"] == true && index + 1 != parameters.len())
            || (variadic && index < fixed_count && parameter["required"] != true)
    }) {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, unsupported));
    }
    if values.len() < fixed_count || (!variadic && parameters.len() != values.len()) {
        return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid));
    }
    for (index, value) in values.iter().enumerate() {
        let parameter = &parameters[index.min(fixed_count)];
        if matches!(value, crate::codec::Value::Null) {
            if parameter["allows_null"]
                .as_bool()
                .unwrap_or(parameter["type"].is_null() || parameter["type"] == "")
            {
                continue;
            }
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid));
        }
        use crate::codec::Value as Payload;
        let valid = match parameter["type"].as_str() {
            None | Some("mixed") => true,
            Some("array") => matches!(value, Payload::Array(_) | Payload::Map(_)),
            Some("int") => matches!(value, Payload::Long(_)),
            Some("float") => matches!(value, Payload::Double(_) | Payload::Long(_)),
            Some("bool") => matches!(value, Payload::Boolean(_)),
            Some("string") => matches!(value, Payload::String(_)),
            _ => {
                return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, unsupported));
            }
        };
        if !valid {
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, invalid));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ActivityPayloadState<'a> {
    Stored,
    Started {
        attempt_id: &'a str,
        attempt: i64,
        started_at: DateTime<Utc>,
    },
    Completed(DateTime<Utc>),
}

/// What a workflow task's non-terminal commands are applied with: the run
/// and task they belong to, the request's attempt, the structural limits,
/// and the batch's prepared external payloads and local activity records.
pub(super) struct Apply<'a, R> {
    pub(super) run: &'a R,
    pub(super) task: &'a R,
    pub(super) task_id: &'a str,
    pub(super) run_id: &'a str,
    pub(super) attempt: &'a Value,
    pub(super) limits: &'a super::memo_limits::StructuralLimits,
    pub(super) external: &'a super::external_resolution::PreparedCommands,
    pub(super) local: &'a std::collections::BTreeMap<usize, super::local_activities::Record>,
    pub(super) exceptions: &'a std::collections::BTreeMap<usize, String>,
    /// Authored group members already present before this completion.
    pub(super) grouped_condition_repeats: &'a std::collections::BTreeSet<String>,
    /// The first child this batch started with `await: "started"`, or its
    /// first signal-external command: the parent's turn (Server #966, #1134).
    pub(super) start_turn: &'a std::sync::Mutex<Option<Value>>,
    /// The transition codec permit, for command payloads decoded while the
    /// transaction is open.
    pub(super) codec: &'a Arc<Semaphore>,
    /// The authenticated worker, whose authority admits a service call
    /// (Server #1746).
    pub(super) worker: Option<&'a super::runtime_credentials::Principal>,
}

impl<R> Clone for Apply<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<R> Copy for Apply<'_, R> {}

/// A workflow task completion's stored receipt: a digest of its request and
/// the tasks it created, so a repeat answers as the original did. Older
/// receipts hold the whole request under `request`; activity receipts are the
/// bare request.
const COMPLETION_RECEIPT: &str = "workflow_task_completion";
/// Server #1234: the receipt keeps the request's SHA-256, not its body. A
/// completion may be up to `limits.max_workflow_task_completion_bytes` (32 MiB
/// by default), above MariaDB's 16 MiB default `max_allowed_packet`, so a
/// receipt that copied it into one row refused admitted completions there.
const COMPLETION_REQUEST_DIGEST: &str = "request_sha256";

/// The exact authored request's digest. Object member order is transport
/// spelling, as it is for `Value` equality; every value and array position
/// counts.
fn completion_request_digest(body: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut canonical = body.clone();
    canonical.sort_all_objects();
    Sha256::digest(canonical.to_string().as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Whether a workflow task completion receipt records exactly `body`.
fn completion_receipt_matches(stored: &Value, body: &Value) -> bool {
    match (stored.get(COMPLETION_REQUEST_DIGEST), stored.get("request")) {
        (Some(digest), _) => digest.as_str() == Some(completion_request_digest(body).as_str()),
        // A receipt written before #1234 holds the whole request.
        (None, Some(request)) => request == body,
        (None, None) => false,
    }
}

/// Why a batch holds a command no worker may write once the run holds a
/// cancellation request (Server #2056). A completion and a checkpoint before
/// the delivery accept the same commands (Server #2085).
///
/// `movable`: the request wasn't delivered yet, so the run may still continue
/// as new and take the request along (Server #2088).
pub(super) fn refused_under_request(commands: &[Value], movable: bool) -> Option<&'static str> {
    let accepted = |command: &Value| {
        movable && command["type"] == "continue_as_new" || matches!(
            command["type"].as_str(),
            Some(
                "schedule_activity" | "start_timer" | "record_local_activity" | "record_side_effect"
                    | "record_version_marker" | "upsert_memo" | "upsert_search_attributes"
                    | "signal_external_workflow" | "complete_workflow" | "fail_workflow"
            )
        )
    };
    if !commands.iter().all(accepted) {
        Some("cancellation_cleanup_command_not_available")
    } else if commands.iter().any(|command| command.get("parallel_group_path").is_some()) {
        Some("development_selection_cancellation_unqualified")
    } else {
        None
    }
}

/// PHP's `TERMINAL_TYPES`: the commands that close the run.
fn is_terminal(command: &Value) -> bool {
    matches!(
        command["type"].as_str(),
        Some("complete_workflow" | "fail_workflow" | "continue_as_new")
    )
}

fn timer_deadline(command: &Value) -> Result<DateTime<Utc>> {
    command["delay_seconds"]
        .as_i64()
        .filter(|delay| *delay >= 0)
        .and_then(chrono::Duration::try_seconds)
        .and_then(|delay| now().checked_add_signed(delay))
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_timer_delay"))
}

fn version_marker_payload(command: &Value) -> Result<Value> {
    // Workflow 2.5.5 freezes the marker projection and discards unknown newer
    // fields, including payload_codec. Its command-scoped options still refuse
    // use on a marker. Validate the entire batch before any durable mutation.
    for field in [
        "retry_policy",
        "start_to_close_timeout",
        "schedule_to_start_timeout",
        "schedule_to_close_timeout",
        "heartbeat_timeout",
        "worker_session",
        "execution_timeout_seconds",
        "run_timeout_seconds",
        "non_retryable",
        "timeout_kind",
        "exception",
        "failed_step_sequence",
        "failed_activity_execution_id",
        "parent_close_policy",
        "cancellation_policy",
        "cancellation_scope_id",
        "cancellation_cleanup",
        "delay_seconds",
        "timeout_seconds",
        "entries",
    ] {
        if command.get(field).is_some_and(|value| !value.is_null()) {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_version_marker_field",
            ));
        }
    }
    let change_id = command["change_id"]
        .as_str()
        .map(super::workflow_turns::trim_change_id)
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_version_marker"))?;
    let integer = |field: &str| {
        command[field]
            .as_i64()
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_version_marker"))
    };
    let version = integer("version")?;
    let min = integer("min_supported")?;
    let max = integer("max_supported")?;
    if change_id.is_empty() {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_version_marker",
        ));
    }
    // PHP's bridge refuses a version outside its supported range with 409
    // `invalid_commands`, recording nothing.
    if min > max || version < min || version > max {
        return Err(refuse(StatusCode::CONFLICT, "invalid_commands"));
    }
    Ok(json!({"change_id":change_id,"version":version,"min_supported":min,"max_supported":max}))
}

pub(super) fn reject_fields(body: &Value, allowed: &[&str]) -> Result<()> {
    if body
        .as_object()
        .is_none_or(|map| map.keys().any(|key| !allowed.contains(&key.as_str())))
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_request_field",
        ));
    }
    Ok(())
}

fn leased_answer(task: Value) -> Value {
    let mut answer = Map::new();
    answer.insert("task".into(), task);
    answer.insert("poll_status".into(), json!("leased"));
    Value::Object(answer)
}

/// A replayed answer as a workflow poll delivers it: a lease takes this
/// request's history encoding.
pub(super) fn replayed_poll(mut replay: Value, encoding: Option<&'static str>) -> Result<Value> {
    if replay["task"].is_object() {
        super::history_pages::compress(&mut replay["task"], encoding)?;
    }
    replay["server_capabilities"] = capabilities_slot();
    Ok(replay)
}

/// The worker capability and server capability for resuming an activity
/// attempt from the execution's last heartbeat details (Server #1139).
pub(super) const HEARTBEAT_RESUME: &str = "activity_heartbeat_resume";

/// What a worker answer's `server_capabilities` holds as its handler builds
/// it: a slot the digest layer writes as these capabilities' cached text, so
/// no answer builds or copies the object (#1916). Read or change
/// [`capabilities`] instead where the object itself is needed.
pub(crate) fn capabilities_slot() -> Value {
    super::capabilities_digest::Advertise::default().slot()
}

pub(crate) fn capabilities() -> Value {
    // Keep the transport's existing configuration lookup and fallback on
    // every call. Only its position, not its configured value, is cached.
    capabilities_with(super::payload_discovery::transport_manifest())
}

/// The worker capabilities with this external payload transport manifest,
/// the only member read from configuration. The rest is fixed for the
/// process, so the digest layer caches their text per manifest (#1877).
pub(super) fn capabilities_with(transport: Value) -> Value {
    static TEMPLATE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let mut value = TEMPLATE.get_or_init(capabilities_template).clone();
    value["selection_child_await"] = json!(true);
    value["runtime_external_payload_transport"] = transport;
    value
}

fn capabilities_template() -> Value {
    // Prepared local activities are served with their cancellation policies;
    // groups are not advertised yet.
    let mut value = json!({"supported_workflow_task_commands": ["schedule_activity", "start_timer", "start_child_workflow", "open_condition_wait", "open_signal_wait", "record_version_marker", "record_side_effect", "record_local_activity", "complete_workflow", "fail_workflow", "continue_as_new", "complete_update", "fail_update", super::selection_cancellation::COMMAND],
        "activity_timer_selection": 1,
        "worker_deregistration_fencing":{"schema":"durable-workflow.v2.worker-deregistration.v1","supported":true,"receipt_retention_seconds":600,"endpoint":"/worker/registrations/{workerId}/deregister"},
        "workflow_memo_updates": false, "cooperative_cancellation": true, "workflow_cancellation_turn_release": true,
        "prepared_local_activities": super::prepared_local::ADVERTISED,
        "prepared_local_activity_groups": super::prepared_local::GROUPS_ADVERTISED,
        "prepared_local_activity_cancellation_policies": if super::prepared_local::ADVERTISED { super::prepared_local_attempts::LOCAL_CANCELLATION_POLICIES } else { &[] },
        "worker_sessions": super::worker_sessions::capability(), "worker_session_verbs": ["create", "heartbeat", "close"],
        "sticky_execution": super::sticky_execution::describe(), "sticky_history_suffix": super::sticky_execution::suffix_capability(), "activity_heartbeat_resume": {"supported": true, "version": 1}, "local_activities": super::local_activities::manifest(), "message_streams": super::message_streams::worker_capability(),
        "update_validation_tasks": true, "synchronous_update_validation": super::update_validation::capability(),
        "workflow_updates": true, "protected_update_tasks_v1": true, "protected_signal_validation_v1": true,
        "query_tasks": true, "query_task_authority":true, "query_task_poll_request_idempotency": true,
        // `workflow_poll_requests`: a workflow poll's request ID replays its answer, as in PHP.
        "workflow_task_poll_request_idempotency": true,
        "claimed_task_ready_age": true, "activity_lease_renewal": true, "activity_cancellation_acknowledgement": true,
        "query_task_slot_reporting": true,
        "child_workflow_start_turn": true, "condition_wait_idempotent_reopen": true,
        "signal_external_workflow": true,
        "condition_wait_occurrence_deadline": true,
        "workflow_task_completion_activity_poll": true, "activity_completion_workflow_poll": true, "workflow_task_completion_workflow_poll": true});
    value[super::children::CAPABILITY_EXPLICIT_ID] = json!(true);
    // Server #1808: the two-member selection pairs, beyond activity/timer.
    value["selection_member_pairs"] = super::selections::capability();
    value[super::activity_deliveries::CAPABILITY] = super::activity_deliveries::capability();
    value[super::wait_timeouts::CONDITION_INPUT_ORDER_FIELD] = json!(super::wait_timeouts::DURABLE_RECEIPT_ORDER);
    value[super::wait_timeouts::UPDATE_CONDITION_SETTLEMENT] = json!(true);
    value["supported_workflow_task_commands"]
        .as_array_mut()
        .expect("commands")
        .push(json!(super::wait_timeouts::RESOLVE_CONDITION_WAIT));
    value[super::continuation::CAPABILITY] = super::continuation::capability();
    value[super::lease_credentials::LEASE_TOKEN_CAPABILITY] = super::lease_credentials::capability();
    value[super::worker_admission::PARALLEL_GROUP_POLICIES] = json!({
        "supported": true, "version": 1, "policies": super::all_groups::ADMITTED_POLICIES,
    });
    // Server #2106: a policy may leave out the number of attempts.
    value[super::activity_attempts::CAPABILITY] = json!(true);
    // Deadline-triggered timeout cleanup, version 1 (Server #1201).
    if let Some(advertised) = super::timeout_cleanup::advertisement() {
        value[super::timeout_cleanup::CAPABILITY] = advertised;
    }
    value["runtime_external_payload_transport"] = Value::Null;
    value["supported_workflow_task_commands"]
        .as_array_mut()
        .expect("commands")
        .push(json!("upsert_search_attributes"));
    value["supported_workflow_task_commands"]
        .as_array_mut()
        .expect("commands")
        .push(json!(super::external_signals::COMMAND));
    // Server #1800: workflow code cancels a scope; delivery reaches its
    // activities, timers and child workflows.
    value["supported_workflow_task_commands"]
        .as_array_mut()
        .expect("commands")
        .push(json!(super::cancellation_scopes::REQUEST_COMMAND));
    value[super::cancellation_scopes::CAPABILITY] = super::cancellation_scopes::capability();
    // Server #1746: workflow code calls a service in another namespace, and
    // a caller's cooperative cancellation reaches the run its call started,
    // as the PHP Server's `WorkerProtocol::serverCapabilities` advertised.
    value["supported_workflow_task_commands"]
        .as_array_mut()
        .expect("commands")
        .push(json!(super::service_calls::authored::COMMAND));
    value[super::service_calls::cancellation::NEXUS_CAPABILITY] = json!(true);
    value[super::service_calls::cancellation::BINDING_KINDS_CAPABILITY] = json!(super::service_calls::cancellation::BINDING_KINDS);
    value["typed_search_attributes"] = json!({"supported":true,
        "minimum_worker_protocol_version":super::search_attribute_upserts::MINIMUM_PROTOCOL_VERSION,
        "worker_capability":super::search_attribute_upserts::CAPABILITY,
        "canonical_types":["string","keyword","keyword_list","int","float","bool","datetime"],
        "command_field":"attribute_types","history_event":"SearchAttributesUpserted",
        "history_field":"attribute_types","legacy_history_rule":"absent_metadata_is_unknown_type_identity"});
    if super::memos::UPDATES_SUPPORTED {
        value["supported_workflow_task_commands"]
            .as_array_mut()
            .expect("commands")
            .push(json!("upsert_memo"));
        value["workflow_memo_updates"] = json!({"supported":true, "type":"upsert_memo",
            "category":"non_terminal_command", "worker_capability":"memo_upserts",
            "minimum_protocol_version":"1.14", "required_fields":["type","entries"],
            "optional_fields":[], "entries":{"shape":"payload-envelope<avro-map<string, Value|null>>",
                "payload_envelope_field":true,"codec":"avro","value_schema":"durable_workflow.protocol.Value",
                "key_pattern":"^(?!-?[0-9]+$)[A-Za-z0-9_.:-]{1,64}$", "null_value":"delete_key",
                "max_keys_per_run":100,"max_value_size_bytes":10240,"max_total_size_bytes":65536,
                "size_measurement":"avro_single_object_bytes",
                "runtime_configured_total_limit":"workflows.v2.structural_limits.memo_size_bytes"}});
    }
    value
}

#[cfg(test)]
#[path = "store_record_tests.rs"]
mod record_tests;

/// What a start records besides its request: the prepared initial memo, the
/// validated search attributes and, for a start the server names itself, the
/// instance id.
pub(super) struct StartMetadata<'a> {
    pub(super) memo: Option<&'a super::memos::PreparedMemo>,
    pub(super) search_attributes: Option<&'a super::search_attribute_upserts::StartSearchAttributes>,
    /// An instance id the server derives (a schedule occurrence's), used
    /// when the request names none. It is bounded by the 191-character
    /// column, not the request's 128-character `workflow_id` rule.
    pub(super) instance_id: Option<&'a str>,
    /// Visibility labels the start records on the run and instance: a
    /// service call's `labels` (Server #1746). The start route sends none.
    pub(super) labels: Option<&'a Value>,
}

#[cfg(test)]
mod completion_receipt_tests {
    use super::*;

    // Server #1234: a receipt keeps the request's digest. Receipts written
    // before it keep the whole request and still replay.
    #[test]
    fn a_receipt_matches_its_exact_request_by_digest_or_legacy_body() {
        let body = json!({"lease_owner":"w","workflow_task_attempt":1,"commands":[{"type":"start_timer","delay_seconds":5}]});
        let reordered: Value = serde_json::from_str(r#"{"commands":[{"delay_seconds":5,"type":"start_timer"}],"workflow_task_attempt":1,"lease_owner":"w"}"#).unwrap();
        let digest = json!({COMPLETION_REQUEST_DIGEST: completion_request_digest(&body), "created_task_ids": []});
        assert!(completion_receipt_matches(&digest, &body));
        assert!(completion_receipt_matches(&digest, &reordered));
        assert_eq!(completion_request_digest(&body).len(), 64);
        for other in [
            json!({"lease_owner":"w","workflow_task_attempt":2,"commands":[{"type":"start_timer","delay_seconds":5}]}),
            json!({"lease_owner":"w","workflow_task_attempt":1,"commands":[{"type":"start_timer","delay_seconds":5.0}]}),
            json!({"lease_owner":"w","workflow_task_attempt":1,"commands":[{"type":"start_timer","delay_seconds":5}],"extra":null}),
        ] {
            assert!(!completion_receipt_matches(&digest, &other), "{other}");
        }
        let legacy = json!({"request": body.clone(), "created_task_ids": []});
        assert!(completion_receipt_matches(&legacy, &reordered));
        assert!(!completion_receipt_matches(&legacy, &json!({})));
        assert!(!completion_receipt_matches(&json!({"created_task_ids": []}), &body));
        assert!(!completion_receipt_matches(&json!({COMPLETION_REQUEST_DIGEST: null}), &body));
    }
}
