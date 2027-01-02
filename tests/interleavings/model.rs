//! The explored world: one run, one worker and the scenario's external
//! events; the actions enabled in each state; and the invariants checked
//! after every step and at quiescence.

use super::*;
use harness::{Server, envelope, short};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

pub(crate) const QUEUE: &str = "explored";
pub(crate) const WORKFLOW_ID: &str = "explored-run";
pub(crate) const WORKER_ID: &str = "explorer-worker";
/// The queue and type of a scenario's child workflow. A worker of its own
/// takes the child's one task, so the explored worker never sees it.
pub(crate) const CHILD_QUEUE: &str = "explored-children";
pub(crate) const CHILD_TYPE: &str = "explore.stopping-child";
/// The parent's history events for the end of a child.
pub(crate) const CHILD_ENDED: [&str; 4] = ["ChildRunCompleted", "ChildRunFailed", "ChildRunCancelled", "ChildRunTerminated"];
/// How close to a deadline a clock step may not end, in milliseconds.
const CLOSE_MS: i64 = 5000;

/// Clock steps that went past a nearby deadline. The order in which the step
/// ends before that deadline isn't explored then.
pub(crate) static STRETCHED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const WAITING: &str = "WorkflowTaskWaitingForHistory";

/// A time in an answer of the Server.
fn at(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok().map(|at| at.with_timezone(&chrono::Utc))
}

const TERMINAL_STATUSES: [&str; 6] = ["completed", "failed", "cancelled", "terminated", "timed_out", "continued"];
const TERMINAL_EVENTS: [&str; 6] =
    ["WorkflowCompleted", "WorkflowFailed", "WorkflowCancelled", "WorkflowTerminated", "WorkflowTimedOut", "WorkflowContinuedAsNew"];

/// The resume context fields the worker protocol puts on every leased
/// workflow task, null when they do not apply.
pub(crate) const RESUME_FIELDS: [&str; 16] = [
    "workflow_wait_kind",
    "open_wait_id",
    "resume_source_kind",
    "resume_source_id",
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

/// Who has the held activity after its worker's ID registers again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Holder {
    /// The same process, back from an outage: it reports with its new token.
    Returned,
    /// An earlier process that is still running: it keeps its first token.
    Overlapping,
    /// Nobody: the process died.
    Dead,
}

/// How a scenario's child workflow ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ChildEnd {
    Completed,
    Failed,
    Cancelled,
}

/// An open workflow task, and whether a worker couldn't replay it.
#[derive(Clone, Debug, PartialEq)]
struct OpenTask {
    id: String,
    blocked: bool,
}

/// One step the explorer can take.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Action {
    /// The worker registers with the scenario's declaration of that index.
    Register(u8),
    /// The scenario's external event of that index arrives.
    Send(u8),
    /// The worker polls for a workflow task.
    PollWorkflow,
    /// The worker takes the leased turn's next step: a claim-bound call, or
    /// the completion that ends the claim.
    TurnStep,
    /// The worker loses its leased turn; the clock passes the lease.
    ExpireLease,
    /// Server #2247: the worker loses its leased turn without renewing since
    /// the cancellation request; the clock passes the Server's current lease.
    ExpireSilentLease,
    PollActivity,
    /// The worker confirms an activity that a poll reserved for it.
    AdmitActivity,
    /// The worker stops, and gives back what it hasn't confirmed.
    ReleaseActivity,
    /// The worker is lost before it confirms; the clock passes the reservation.
    LoseReservation,
    Heartbeat,
    CompleteActivity,
    FailActivity,
    AcknowledgeCancellation,
    /// The clock passes the held activity attempt's nearest deadline.
    TimeoutActivity,
    /// The worker's ID registers again while the worker holds an activity.
    Reregister(Holder),
    /// The clock reaches the next pending timer or the next scheduled
    /// task (a retry's backoff).
    AdvanceClock,
    /// The worker can't replay the history and reports its turn as blocked.
    BlockReplay,
    /// An operator repairs the run while a blocked task of it pauses.
    Repair,
    /// The run's child workflow ends.
    EndChild(ChildEnd),
}

/// An external event; each happens at most once per execution.
#[derive(Clone, Debug)]
pub(crate) enum Event {
    Start,
    Signal { name: &'static str, value: &'static str },
    Update { name: &'static str, value: i64 },
    /// A message of the stream `inbox`.
    Message { value: &'static str },
    Query { name: &'static str },
    /// A cancellation with an hour to clean up.
    Cancel,
    /// A cancellation with this many seconds to clean up. Of several in a
    /// scenario, one happens. A worker that loses its turn there has renewed it
    /// first, so it knows of a cancellation, and then says nothing.
    CancelWithin(i64),
    Terminate,
}

impl Event {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Start => "start".into(),
            Self::Signal { name, value } => format!("signal:{name}={value}"),
            Self::Update { name, value } => format!("update:{name}={value}"),
            Self::Message { value } => format!("message={value}"),
            Self::Query { name } => format!("query:{name}"),
            Self::Cancel => "cancel".into(),
            Self::CancelWithin(seconds) => format!("cancel:{seconds}s"),
            Self::Terminate => "terminate".into(),
        }
    }
}

/// The stream of a scenario's messages, and the signal that brings them.
pub(crate) const INBOX: &str = "inbox";
pub(crate) const STREAM_SIGNAL: &str = "__durable_workflow_message_stream";

/// The key of a condition that any signal or update ends.
pub(crate) const ANY_INPUT: &str = "any-input";

/// What a workflow turn does next.
pub(crate) enum Step {
    /// `POST /api/worker/workflow-tasks/{id}/{route}` with the claim's fence
    /// and these fields.
    Call(&'static str, Value),
    /// Complete with these commands; none ends the turn waiting for history.
    Complete(Vec<Value>),
    /// The same, and the messages of `inbox` up to this position are taken.
    CompleteTaking(Vec<Value>, i64),
    /// The same, and the workflow then waits at this `cancellation_point`.
    CompleteAt(Vec<Value>, Value),
    /// The workflow can't read the signal that was received at this place.
    Unfit(i64),
}

/// The history without the events that a `SignalRejected` withdraws, as a worker replays it.
fn counting(history: &[Value]) -> Vec<Value> {
    let withdrawn: Vec<&Value> = history.iter().filter(|event| event["event_type"] == "SignalRejected")
        .flat_map(|event| event["payload"]["withdrawn_history_sequences"].as_array().into_iter().flatten()).collect();
    history.iter().filter(|event| !withdrawn.contains(&&event["sequence"])).cloned().collect()
}

/// A leased workflow task as the script sees it.
pub(crate) struct Turn {
    pub(crate) task: Value,
    pub(crate) history: Vec<Value>,
    /// The answers to this turn's claim-bound calls, in order.
    pub(crate) calls: Vec<Value>,
}

impl Turn {
    pub(crate) fn of<'a>(&'a self, event_type: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.history.iter().filter(move |event| event["event_type"] == event_type)
    }
    pub(crate) fn has(&self, event_type: &str) -> bool {
        self.of(event_type).next().is_some()
    }
    /// The next authored workflow sequence.
    pub(crate) fn next_sequence(&self) -> i64 {
        self.history
            .iter()
            // An update names the step before which it is seen and takes none.
            .filter(|event| !matches!(event["event_type"].as_str(), Some("StartAccepted" | "WorkflowStarted" | "UpdateApplied" | "UpdateCompleted")))
            .filter_map(|event| event["payload"]["sequence"].as_i64())
            .max()
            .unwrap_or(0)
            + 1
    }
    /// First argument of each applied signal of this name.
    pub(crate) fn delivered(&self, name: &str) -> Vec<String> {
        let applied: BTreeSet<&str> = self.of("SignalApplied").filter_map(|event| event["payload"]["signal_id"].as_str()).collect();
        self.of("SignalReceived")
            .filter(|event| event["payload"]["signal_name"] == name)
            .filter(|event| event["payload"]["signal_id"].as_str().is_some_and(|id| applied.contains(id)))
            .map(|event| match harness::decode(&event["payload"]["arguments"]) {
                Some(Payload::Array(values)) => match values.first() {
                    Some(Payload::String(text)) => text.clone(),
                    other => format!("{other:?}"),
                },
                other => format!("{other:?}"),
            })
            .collect()
    }
    /// The answers to the applied updates that have none yet: each update's
    /// number and one more, so that no caller can get another's answer.
    pub(crate) fn answers(&self) -> Vec<Value> {
        let answered: BTreeSet<&str> = self.of("UpdateCompleted").filter_map(|event| event["payload"]["update_id"].as_str()).collect();
        self.of("UpdateApplied")
            .filter(|event| event["payload"]["update_id"].as_str().is_some_and(|id| !answered.contains(id)))
            .map(|event| json!({"type": "complete_update", "update_id": event["payload"]["update_id"],
                "result": envelope(Payload::Long(update_number(event) + 1))}))
            .collect()
    }
}

/// The number that a caller sent with an update, from its `UpdateApplied`.
fn update_number(event: &Value) -> i64 {
    match harness::decode(&event["payload"]["arguments"]) {
        Some(Payload::Array(values)) => match values.first() {
            Some(Payload::Long(number)) => *number,
            _ => 0,
        },
        _ => 0,
    }
}

/// The openings of the signal waits that a requested cancellation reaches, if
/// it isn't delivered yet and came after `seen`, where the history of the last
/// finished turn ended. A wait that a signal ended before the request is none.
fn leaving(history: &[Value], seen: i64) -> Vec<&Value> {
    let at = |event: &Value| event["sequence"].as_i64().unwrap_or(0);
    let find = |kind: &'static str, field: &'static str, value: &Value| history.iter()
        .find(|event| event["event_type"] == kind && (value.is_null() || event["payload"][field] == *value));
    history.iter().filter(|event| event["event_type"] == "SignalWaitOpened").map(|event| &event["payload"]).filter(|wait| {
        let scope = &wait["cancellation_scope_id"];
        let [requested, delivered] = if scope.is_null() || scope == "root" {
            ["CooperativeCancellationRequested", "CooperativeCancellationDelivered"].map(|kind| find(kind, "", &Value::Null))
        } else {
            ["CancellationScopeRequested", "CancellationScopeDelivered"].map(|kind| find(kind, "scope_id", scope))
        };
        let taken = find("SignalApplied", "signal_wait_id", &wait["signal_wait_id"]);
        requested.is_some_and(|requested| at(requested) > seen && delivered.is_none() && taken.is_none_or(|taken| at(taken) > at(requested)))
    }).collect()
}

/// How the worker may treat a leased activity of one type.
#[derive(Clone, Copy, Default)]
pub(crate) struct ActivityRules {
    /// The explorer may fail an attempt (the scenario's retry policy decides
    /// what follows), at most this many times per execution.
    pub(crate) failures: u8,
    /// The explorer may let one attempt time out.
    pub(crate) timeout: bool,
    /// The worker's ID may register once more while it holds the activity.
    pub(crate) restart: bool,
    /// The activity heartbeats, sees cancellation and acknowledges it.
    pub(crate) cancellable: bool,
    /// At the end of a path, the worker never confirms the stop.
    pub(crate) silent: bool,
    /// How often its worker may go away before it confirms a reservation.
    pub(crate) unconfirmed: u8,
}

pub(crate) struct Scenario {
    pub(crate) name: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) workflow_type: &'static str,
    pub(crate) activity_types: &'static [&'static str],
    /// Registration choices: a label and the workflow's command contract.
    pub(crate) declarations: Vec<(String, Value)>,
    pub(crate) events: Vec<Event>,
    pub(crate) script: fn(&Turn) -> Step,
    pub(crate) activity: fn(&str) -> ActivityRules,
    /// The worker reserves an activity and then confirms it, as an SDK does.
    /// Without it, the poll starts the activity.
    pub(crate) admits: bool,
    /// The explorer may let the leased workflow task's lease expire once.
    pub(crate) lease_expiry: bool,
    /// How many turns the explorer may report as replay blocked. The Server
    /// offers a blocked task again by itself after a pause (Server #2109).
    pub(crate) replay_blocks: u8,
    /// Steps to the state this scenario is about, if the search would reach it
    /// late. The breadth-first search starts there and from nothing.
    pub(crate) opening: &'static str,
    /// Breadth-first state budget per tier: (fast, deep).
    pub(crate) states: (usize, usize),
    /// Random-walk budget per tier: (fast, deep).
    pub(crate) walks: (usize, usize),
}

impl Scenario {
    pub(crate) fn label(&self, action: Action) -> String {
        match action {
            Action::Register(index) => format!("register[{}]", self.declarations[index as usize].0),
            Action::Send(index) => self.events[index as usize].label(),
            Action::PollWorkflow => "poll-workflow".into(),
            Action::TurnStep => "turn-step".into(),
            Action::ExpireLease => "expire-lease".into(),
            Action::ExpireSilentLease => "expire-silent-lease".into(),
            Action::PollActivity => "poll-activity".into(),
            Action::AdmitActivity => "admit-activity".into(),
            Action::ReleaseActivity => "release-activity".into(),
            Action::LoseReservation => "lose-reservation".into(),
            Action::Heartbeat => "heartbeat".into(),
            Action::CompleteActivity => "complete-activity".into(),
            Action::FailActivity => "fail-activity".into(),
            Action::AcknowledgeCancellation => "acknowledge-cancellation".into(),
            Action::TimeoutActivity => "activity-timeout".into(),
            Action::Reregister(Holder::Returned) => "register-again".into(),
            Action::Reregister(Holder::Overlapping) => "overlapping-worker".into(),
            Action::Reregister(Holder::Dead) => "restart-worker".into(),
            Action::AdvanceClock => "advance-clock".into(),
            Action::BlockReplay => "block-replay".into(),
            Action::Repair => "repair".into(),
            Action::EndChild(ChildEnd::Completed) => "complete-child".into(),
            Action::EndChild(ChildEnd::Failed) => "fail-child".into(),
            Action::EndChild(ChildEnd::Cancelled) => "cancel-child".into(),
        }
    }

    pub(crate) fn parse(&self, label: &str) -> Option<Action> {
        let mut all: Vec<Action> = (0..self.declarations.len() as u8).map(Action::Register).collect();
        all.extend((0..self.events.len() as u8).map(Action::Send));
        all.extend([
            Action::PollWorkflow,
            Action::TurnStep,
            Action::ExpireLease,
            Action::ExpireSilentLease,
            Action::PollActivity,
            Action::AdmitActivity,
            Action::ReleaseActivity,
            Action::LoseReservation,
            Action::Heartbeat,
            Action::CompleteActivity,
            Action::FailActivity,
            Action::AcknowledgeCancellation,
            Action::TimeoutActivity,
            Action::Reregister(Holder::Returned),
            Action::Reregister(Holder::Overlapping),
            Action::Reregister(Holder::Dead),
            Action::AdvanceClock,
            Action::BlockReplay,
            Action::Repair,
            Action::EndChild(ChildEnd::Completed),
            Action::EndChild(ChildEnd::Failed),
            Action::EndChild(ChildEnd::Cancelled),
        ]);
        all.into_iter().find(|action| self.label(*action) == label)
    }

    pub(crate) fn trace(&self, actions: &[Action]) -> String {
        actions.iter().map(|action| self.label(*action)).collect::<Vec<_>>().join(",")
    }
}

/// Whether `DW_EXPLORER_SKIP` (comma-separated invariant names) turns
/// this invariant off, to look past one known finding for the next.
pub(crate) fn skipped(invariant: &str) -> bool {
    std::env::var("DW_EXPLORER_SKIP").is_ok_and(|names| names.split(',').any(|name| name.trim() == invariant))
}

/// A broken invariant.
#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub(crate) invariant: &'static str,
    pub(crate) message: String,
}

pub(crate) type Check = Result<(), Failure>;

pub(crate) fn fail(invariant: &'static str, message: impl Into<String>) -> Failure {
    Failure { invariant, message: message.into() }
}

struct HeldActivity {
    task: Value,
    /// Reserved, but not confirmed yet.
    reserved: bool,
    cancel_requested: bool,
    request_id: Option<String>,
    /// The registration token this attempt is reported with.
    token: Option<String>,
}

/// A request sent with an idempotency key, and the fields its answer must
/// repeat when it is sent again.
struct Receipt {
    path: String,
    body: Value,
    /// The status a repeat answers: the first answer's, except for an
    /// activity result, whose repeat gets the stale-attempt receipt (409)
    /// that PHP answers and the worker protocol documents.
    status: StatusCode,
    /// Other statuses a repeat may answer: an update's repeat answers 200
    /// once the update has completed and 422 once it has failed, where the
    /// first answered 202; its ids stay the same.
    or: &'static [StatusCode],
    keys: Vec<(&'static str, Value)>,
}

/// The registration of a worker with every capability the scenarios need.
pub(crate) fn registration(worker: &str, queue: &str, workflow_type: &str, activity_types: &[&str]) -> Value {
    json!({
        "worker_id": worker,
        "task_queue": queue,
        "runtime": "external",
        "sdk_version": "interleavings",
        "supported_workflow_types": [workflow_type],
        "supported_activity_types": activity_types,
        "capabilities": ["cooperative_cancellation", "activity_cancellation_acknowledgement",
            "update_validation_tasks", "workflow_updates", "query_tasks", "parallel_group_policies", "message_streams"],
        "capability_manifest": {
            "parallel_group_policies": {"supported": true, "version": 1, "policies": ["cancel_remaining", "settle"]},
            "local_activities": {"supported": false},
            "worker_sessions": {"supported": false},
            "sticky_execution": {"supported": false},
        },
    })
}

pub(crate) struct World {
    pub(crate) scenario: &'static Scenario,
    pub(crate) server: Server,
    token: Option<String>,
    declaration: Option<u8>,
    sent: Vec<bool>,
    /// How many times each event was refused with `retryable: true`; the
    /// client sends it again, as a caller would, up to twice.
    refusals: Vec<u8>,
    /// Outcome of each sent event: the answer's status and body.
    answers: BTreeMap<u8, (StatusCode, Value)>,
    run_id: Option<String>,
    turn: Option<Turn>,
    activity: Option<HeldActivity>,
    failures_used: u8,
    timeouts_used: u8,
    expiries_used: u8,
    restarts_used: u8,
    unconfirmed_used: u8,
    reservations_lost: u8,
    blocks_used: u8,
    /// A turn of the workflow has seen the run's cancellation. From then on
    /// the Server holds the run's updates and closes them with the run
    /// (docs/contracts/terminal-update-closure.md).
    updates_held: bool,
    pub(crate) history: Vec<Value>,
    pub(crate) status: String,
    pub(crate) debug: Value,
    /// The last history sequence a finished turn saw.
    seen_through: i64,
    /// Workflow tasks that were ready while another task was leased: a
    /// turn may have consumed what they resume.
    overtaken: BTreeSet<String>,
    /// The source each workflow task named when it was last leased.
    sources: BTreeMap<String, [Value; 2]>,
    /// Whether any turn has finished.
    turned: bool,
    /// Whether the run has a bound command contract: the worker registered
    /// before the start, or a turn completed.
    bound: bool,
    receipts: Vec<Receipt>,
    pub(crate) trace: Vec<Action>,
    /// Invariant checks run; off while a branch replays a prefix that an
    /// earlier execution already checked.
    pub(crate) checking: bool,
    polls: u64,
    /// The first broken invariant, kept when an action cannot return it.
    pending: Option<Failure>,
    /// Each step performed, and whether it did anything.
    pub(crate) effects: Vec<(Action, bool)>,
    /// The step being performed found nothing to do.
    idle: bool,
}

impl World {
    pub(crate) async fn open(scenario: &'static Scenario, check_specs: bool) -> Self {
        Self {
            scenario,
            server: Server::open(check_specs).await,
            token: None,
            declaration: None,
            sent: vec![false; scenario.events.len()],
            refusals: vec![0; scenario.events.len()],
            answers: BTreeMap::new(),
            run_id: None,
            turn: None,
            activity: None,
            failures_used: 0,
            timeouts_used: 0,
            expiries_used: 0,
            restarts_used: 0,
            unconfirmed_used: 0,
            reservations_lost: 0,
            blocks_used: 0,
            updates_held: false,
            history: Vec::new(),
            status: "none".into(),
            debug: Value::Null,
            seen_through: 0,
            overtaken: BTreeSet::new(),
            sources: BTreeMap::new(),
            turned: false,
            bound: false,
            receipts: Vec::new(),
            trace: Vec::new(),
            checking: true,
            polls: 0,
            pending: None,
            effects: Vec::new(),
            idle: false,
        }
    }

    pub(crate) async fn close(self) {
        self.server.close().await;
    }

    fn started(&self) -> bool {
        self.run_id.is_some()
    }

    pub(crate) fn closed(&self) -> bool {
        TERMINAL_STATUSES.contains(&self.status.as_str())
    }

    /// Whether the run has closed by now, read from the Server rather
    /// than the last observation.
    async fn closed_now(&mut self) -> bool {
        let (_, debug) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/debug"), Value::Null).await;
        debug["execution"]["status"].as_str().is_some_and(|status| TERMINAL_STATUSES.contains(&status))
    }

    fn all_sent(&self) -> bool {
        self.sent.iter().all(|sent| *sent)
    }

    // ------------------------------------------------------------ enabling

    /// The actions enabled in the current state, in exploration order.
    /// Uses the last observation, so call [`Self::observe`] first.
    pub(crate) fn enabled(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.token.is_none() {
            actions.extend((0..self.scenario.declarations.len() as u8).map(Action::Register));
        }
        for (index, event) in self.scenario.events.iter().enumerate() {
            if self.sent[index] {
                continue;
            }
            let ready = match event {
                Event::Start => true,
                // A query waits for a worker to answer it: one with no
                // worker registered only times out.
                Event::Query { .. } => self.started() && self.token.is_some(),
                _ => self.started(),
            };
            if ready {
                actions.push(Action::Send(index as u8));
            }
        }
        if self.token.is_some() {
            if self.turn.is_some() {
                actions.push(Action::TurnStep);
            } else if self.task_ready("workflow") {
                actions.push(Action::PollWorkflow);
            }
            match &self.activity {
                None if self.activity_ready() => actions.push(Action::PollActivity),
                None => {}
                Some(held) if held.reserved => {
                    actions.push(Action::AdmitActivity);
                    let rules = (self.scenario.activity)(held.task["activity_type"].as_str().unwrap_or_default());
                    if self.unconfirmed_used < rules.unconfirmed && !self.closed() {
                        actions.extend([Action::ReleaseActivity, Action::LoseReservation]);
                    }
                }
                Some(held) => {
                    let rules = (self.scenario.activity)(held.task["activity_type"].as_str().unwrap_or_default());
                    actions.push(Action::CompleteActivity);
                    if self.failures_used < rules.failures {
                        actions.push(Action::FailActivity);
                    }
                    if rules.cancellable {
                        actions.push(Action::Heartbeat);
                        if held.cancel_requested {
                            actions.push(Action::AcknowledgeCancellation);
                        }
                    }
                    if rules.timeout && self.timeouts_used == 0 && !self.closed() {
                        actions.push(Action::TimeoutActivity);
                    }
                    if rules.restart && self.restarts_used == 0 {
                        actions.extend([Holder::Returned, Holder::Overlapping, Holder::Dead].map(Action::Reregister));
                    }
                }
            }
        }
        if !self.closed() && self.next_wake().is_some() {
            actions.push(Action::AdvanceClock);
        }
        if self.turn.is_some() && self.scenario.lease_expiry && self.expiries_used == 0 {
            actions.push(Action::ExpireLease);
            if self.scenario.events.iter().any(|event| matches!(event, Event::CancelWithin(_))) {
                actions.push(Action::ExpireSilentLease);
            }
        }
        if self.turn.is_some() && self.blocks_used < self.scenario.replay_blocks {
            actions.push(Action::BlockReplay);
        }
        if self.paused().is_some() && !self.closed() {
            actions.push(Action::Repair);
        }
        if self.open_child().is_some() {
            actions.extend([ChildEnd::Completed, ChildEnd::Failed, ChildEnd::Cancelled].map(Action::EndChild));
        }
        actions
    }

    /// The workflow and run ID of the child that the open run waits for.
    fn open_child(&self) -> Option<(String, String)> {
        if self.closed() || self.history.iter().any(|event| CHILD_ENDED.contains(&event["event_type"].as_str().unwrap_or_default())) {
            return None;
        }
        let started = self.history.iter().find(|event| event["event_type"] == "ChildRunStarted")?;
        let id = |field: &str| started["payload"][field].as_str().map(str::to_owned);
        Some((id("child_workflow_instance_id")?, id("child_workflow_run_id")?))
    }

    /// Whether the last observation shows a ready task of this kind for the run.
    fn task_ready(&self, kind: &str) -> bool {
        self.debug["pending_workflow_tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(|task| task["task_type"] == kind && task["status"] == "ready"))
    }

    fn activity_ready(&self) -> bool {
        self.debug["pending_activities"].as_array().is_some_and(|activities| {
            activities.iter().any(|activity| activity["status"] != "running" || activity["current_attempt"].is_null())
        })
    }

    /// The next instant something is due: a pending timer, or a task the
    /// Server scheduled for later (a retry after its backoff).
    fn next_wake(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let parse = |at: &str| chrono::DateTime::parse_from_rfc3339(at).ok().map(|at| at.with_timezone(&chrono::Utc));
        let scheduled =
            self.debug["execution"]["next_scheduled_event"]["available_at"].as_str().and_then(parse).filter(|at| *at > self.server.now())
                .filter(|at| Some(*at) != self.cleanup_ends());
        [self.next_timer(), scheduled, self.paused(), self.stop_wait_ends(), self.child_wait().filter(|at| *at > self.server.now())].into_iter().flatten().min()
    }

    /// When the Server ends its wait for a cancelled step, as the run's
    /// description says.
    fn stop_wait_ends(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let execution = &self.debug["execution"];
        let (_, until) = execution["liveness_reason"].as_str().filter(|_| execution["liveness_state"] == "waiting_for_cancellation")?
            .rsplit_once("at the latest until ")?;
        at(&json!(until.trim_end_matches('.'))).filter(|at| *at > self.server.now())
    }

    /// The same for a child in a scope of a cancelled run: the description
    /// names the child then, without a time. It's a third of the cleanup time.
    fn child_wait(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let last = self.history.iter().rfind(|event| event["event_type"].as_str().is_some_and(|kind| kind.starts_with("CancellationScopeDeliver")))?;
        let waits = last["event_type"] == "CancellationScopeDeliveryPrepared" && self.open_child().is_some();
        let request = self.history.iter().find(|event| event["event_type"] == "CooperativeCancellationRequested")?;
        let (from, ends) = (at(&last["timestamp"])?, at(&request["payload"]["cancellation"]["cleanup_deadline_at"])?);
        waits.then(|| from + (ends - from) / 3)
    }

    /// When the Server offers a blocked task of the run again.
    fn paused(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.debug["pending_workflow_tasks"].as_array().into_iter().flatten()
            .filter(|task| task["replay_blocked"] == true && task["status"] == "ready")
            .filter_map(|task| chrono::DateTime::parse_from_rfc3339(task["available_at"].as_str()?).ok())
            .map(|at| at.with_timezone(&chrono::Utc)).filter(|at| *at > self.server.now()).min()
    }

    /// The earliest pending timer's `fire_at`.
    fn next_timer(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.pending_timers().map(|(_, at)| at).min()
    }

    /// Each pending timer's id and `fire_at`.
    fn pending_timers(&self) -> impl Iterator<Item = (&str, chrono::DateTime<chrono::Utc>)> {
        let closed: BTreeSet<&str> = self
            .history
            .iter()
            .filter(|event| matches!(event["event_type"].as_str(), Some("TimerFired" | "TimerCancelled")))
            .filter_map(|event| event["payload"]["timer_id"].as_str())
            .collect();
        self.history
            .iter()
            .filter(|event| event["event_type"] == "TimerScheduled")
            .filter_map(|event| {
                let id = event["payload"]["timer_id"].as_str()?;
                let at = chrono::DateTime::parse_from_rfc3339(event["payload"]["fire_at"].as_str()?).ok()?;
                Some((id, at.with_timezone(&chrono::Utc)))
            })
            .filter(move |(id, _)| !closed.contains(id))
    }

    // ------------------------------------------------------------ fingerprint

    /// The abstract state plus the Server's normalized state, without ids
    /// or times: two executions with the same fingerprint behave the same
    /// from here on.
    pub(crate) fn fingerprint(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.state().hash(&mut hasher);
        hasher.finish()
    }

    /// What the fingerprint covers, one readable part each, so that two
    /// states can be compared.
    pub(crate) fn state(&self) -> Vec<String> {
        let mut state = vec![format!("declaration {:?}", self.declaration), format!("sent {:?}", self.sent)];
        for (index, (status, body)) in &self.answers {
            state.push(format!("answer {index}: {} {}", status.as_u16(), body["outcome"]));
        }
        state.push(format!("turn {:?}", self.turn.as_ref().map(|turn| (turn.calls.len(), turn.task["resume_source_kind"].to_string()))));
        state.push(format!("activity {:?}", self.activity.as_ref().map(|held| {
            (held.task["activity_type"].to_string(), held.task["attempt_number"].to_string(), held.cancel_requested, held.token == self.token, held.reserved)
        })));
        state.push(format!("used {:?}", (self.failures_used, self.timeouts_used, self.expiries_used, (self.restarts_used, self.unconfirmed_used, self.reservations_lost), self.turned,
            self.blocks_used, self.paused().is_some(), self.updates_held)));
        state.push(format!("run {}", self.status));
        for event in &self.history {
            let payload = &event["payload"];
            state.push(format!("event {} {} {} {} {}", event["event_type"], payload["sequence"], payload["signal_name"],
                payload["update_name"], payload["activity_type"]));
        }
        let rows = |list: &str, fields: [&str; 3]| {
            let mut rows: Vec<String> = self.debug[list].as_array().into_iter().flatten()
                .map(|row| format!("{list} {}/{}/{}", row[fields[0]], row[fields[1]], row[fields[2]]))
                .collect();
            rows.sort();
            rows
        };
        state.extend(rows("pending_workflow_tasks", ["status", "workflow_resume_source_kind", "workflow_wait_kind"]));
        state.extend(rows("pending_activities", ["activity_type", "status", "attempt_count"]));
        state
    }

    // ------------------------------------------------------------ observation

    /// Reads the run's history, status and diagnostics and checks the
    /// history invariants against the previous observation.
    pub(crate) async fn observe(&mut self) -> Check {
        let Some(run_id) = self.run_id.clone() else {
            return Ok(());
        };
        let mut events = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut path = format!("/api/workflows/{WORKFLOW_ID}/runs/{run_id}/history");
            if let Some(token) = &token {
                path.push_str(&format!("?page_token={token}"));
            }
            let (status, body) = self.server.call("GET", &path, Value::Null).await;
            if status != StatusCode::OK {
                return Err(fail("history-readable", format!("GET {path} -> {status}: {}", short(&body, 300))));
            }
            events.extend(body["events"].as_array().cloned().unwrap_or_default());
            match body["next_page_token"].as_str() {
                Some(next) if !next.is_empty() => token = Some(next.to_owned()),
                _ => break,
            }
        }
        let (_, debug) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/debug"), Value::Null).await;
        let previous = std::mem::replace(&mut self.history, events);
        self.status = debug["execution"]["status"].as_str().unwrap_or("unknown").to_owned();
        self.debug = debug;
        if let Some(error) = self.server.server_error.clone() {
            return Err(fail("server-error", error));
        }
        if !self.checking {
            return Ok(());
        }
        let sequences: Vec<i64> = self.history.iter().map(|event| event["sequence"].as_i64().unwrap_or(-1)).collect();
        let contiguous: Vec<i64> = (1..=sequences.len() as i64).collect();
        if sequences != contiguous {
            return Err(fail("history-sequence", format!("history sequences are not 1..n: {sequences:?}")));
        }
        for (index, before) in previous.iter().enumerate() {
            let after = self.history.get(index);
            if after.is_none_or(|after| after["event_type"] != before["event_type"] || after["id"] != before["id"]) {
                return Err(fail(
                    "history-append-only",
                    format!(
                        "event {} {} was rewritten or removed; now {}",
                        before["sequence"],
                        before["event_type"],
                        after.map(|after| after["event_type"].to_string()).unwrap_or_else(|| "absent".into())
                    ),
                ));
            }
        }
        let terminal: Vec<&Value> =
            self.history.iter().filter(|event| TERMINAL_EVENTS.contains(&event["event_type"].as_str().unwrap_or_default())).collect();
        if terminal.len() > 1 {
            return Err(fail(
                "one-terminal-event",
                format!("several terminal events: {:?}", terminal.iter().map(|event| &event["event_type"]).collect::<Vec<_>>()),
            ));
        }
        if let Some(last) = terminal.first()
            && last["sequence"] != self.history.last().unwrap()["sequence"]
        {
            // The close resolves accepted updates in its own transaction,
            // after the terminal event: a failed UpdateCompleted naming the
            // terminal reason and the cursor past it, as PHP records them
            // (tests/execution/terminal_updates.rs). An update sent to the
            // closed run leaves UpdateRejected (tests/execution/rejected_updates.rs).
            // A signal the workflow never read is rejected in the same way
            // (tests/execution/signal_rejection.rs).
            let late: Vec<&Value> = self.history.iter().skip(last["sequence"].as_u64().unwrap_or(0) as usize).collect();
            let resolution = |event: &&Value| {
                (event["event_type"] == "UpdateCompleted" && event["payload"]["terminal_reason"].is_string())
                    || event["event_type"] == "MessageCursorAdvanced"
                    || event["event_type"] == "UpdateRejected"
                    || (event["event_type"] == "SignalRejected" && event["payload"]["rejection_reason"] == "run_closed_before_signal_applied")
            };
            if !late.iter().all(resolution) {
                let names: Vec<&Value> = late.iter().map(|event| &event["event_type"]).collect();
                return Err(fail("one-terminal-event", format!("events after {}: {names:?}", last["event_type"])));
            }
        }
        if terminal.is_empty() == self.closed() {
            return Err(fail(
                "status-matches-history",
                format!(
                    "run status {} but terminal events {:?}",
                    self.status,
                    terminal.iter().map(|e| &e["event_type"]).collect::<Vec<_>>()
                ),
            ));
        }
        self.check_time_limit()?;
        self.check_conditions()?;
        self.check_messages()?;
        self.check_released()?;
        self.check_waiting().await
    }

    /// A condition wait opens once and ends once, and a race has one winner.
    /// The end that a worker names keeps the history and the time it had.
    fn check_conditions(&self) -> Check {
        let of = |kind: &'static str| self.history.iter().filter(move |event| event["event_type"] == kind);
        let mut opened = BTreeSet::new();
        for wait in of("ConditionWaitOpened") {
            if !opened.insert(wait["payload"]["condition_key"].to_string()) {
                return Err(fail("condition-opens-once", format!("a wait opened again: {}", short(wait, 400))));
            }
            let id = &wait["payload"]["condition_wait_id"];
            let ends: Vec<_> = self.history.iter().filter(|event| event["payload"]["condition_wait_id"] == *id
                && matches!(event["event_type"].as_str(), Some("ConditionWaitSatisfied" | "ConditionWaitCancelled" | "TimerFired"))).collect();
            if ends.len() > 1 {
                return Err(fail("condition-ends-once", format!("a wait ended {} times: {}", ends.len(), short(&json!(ends), 900))));
            }
        }
        for end in of("ConditionWaitSatisfied") {
            let at = |value: &Value| value.as_str().and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
            let (Some(seen), Some(resolved)) = (end["payload"]["history_sequence"].as_i64(), at(&end["payload"]["resolved_at"])) else {
                return Err(fail("condition-end-replays", format!("an end without the history or the time it was decided with: {}", short(end, 400))));
            };
            let last = self.history.iter().find(|event| event["sequence"] == seen);
            if last.is_none_or(|last| at(&last["timestamp"]).is_none_or(|last| last > resolved)) || end["sequence"].as_i64() <= Some(seen) {
                return Err(fail("condition-end-replays", format!("an end decided at {resolved} with the history up to {seen}: {}", short(end, 400))));
            }
        }
        let mut races = BTreeSet::new();
        for won in of("SelectionResolved") {
            if !races.insert(won["payload"]["selection_group_id"].to_string()) {
                return Err(fail("one-winner", format!("a race has two winners: {}", short(won, 400))));
            }
        }
        Ok(())
    }

    /// A worker that names an open condition may only be refused when the wait
    /// ended after the history it was given.
    fn check_condition_refusal(&self, snapshot: i64, answer: &Value) -> Check {
        let overtaken = self.history.iter().any(|event| event["sequence"].as_i64() > Some(snapshot)
            && matches!(event["event_type"].as_str(), Some("SelectionResolved" | "TimerFired" | "CooperativeCancellationDelivered")));
        if answer["reason"] == "condition_wait_not_open" || answer["reason"] == "condition_wait_ended" && !overtaken {
            return Err(fail("condition-ends-when-true", format!("the Server refuses the end of a condition: {}", short(answer, 400))));
        }
        Ok(())
    }

    /// A time limit comes after an input that arrived before it, and before
    /// one that arrived after it (Server #2109). Only for a wait that any
    /// input ends. An update stops counting once a cancellation is requested,
    /// because the run then holds its updates.
    fn check_time_limit(&self) -> Check {
        let at = |value: &Value| value.as_str().and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
        let of = |kind: &'static str| self.history.iter().filter(move |event| event["event_type"] == kind);
        for wait in of("ConditionWaitOpened").filter(|event| event["payload"]["condition_key"] == ANY_INPUT) {
            let of_wait = |event: &&Value| event["payload"]["condition_wait_id"] == wait["payload"]["condition_wait_id"];
            let Some(limit) = of("TimerScheduled").find(of_wait).and_then(|event| at(&event["payload"]["fire_at"])) else { continue };
            let fired = of("TimerFired").find(of_wait).and_then(|event| event["sequence"].as_i64());
            let cancelled = of("CooperativeCancellationRequested").next().is_some();
            for input in of("SignalReceived").chain(of("UpdateAccepted").filter(|_| !cancelled)) {
                let (Some(arrived), Some(sequence)) = (at(&input["timestamp"]), input["sequence"].as_i64()) else {
                    return Err(fail("time-limit-order", format!("an input without a time: {}", short(input, 300))));
                };
                if arrived < limit && fired.is_some() {
                    return Err(fail("time-limit-order", format!("{} {sequence} arrived at {arrived}, before the limit at {limit}, but the limit ended the wait", input["event_type"])));
                }
                if arrived > limit && fired.is_some_and(|fired| fired > sequence) {
                    return Err(fail("time-limit-order", format!("{} {sequence} arrived at {arrived}, after the limit at {limit}, but before TimerFired", input["event_type"])));
                }
            }
        }
        Ok(())
    }

    /// After every step: an open run whose events have all arrived, with no
    /// task, activity, timer or held work to wake it, is stuck; and an
    /// accepted signal or update the contract declares must have a task to
    /// deliver it.
    async fn check_waiting(&mut self) -> Check {
        if !self.started() || self.closed() || self.turn.is_some() || self.token.is_none() {
            return Ok(());
        }
        let tasks = self.debug["pending_workflow_tasks"].as_array().map(Vec::as_slice).unwrap_or_default();
        let blocked = tasks.iter().any(|task| task["replay_blocked"] == true);
        if blocked != (self.debug["execution"]["liveness_state"] == "workflow_replay_blocked") {
            return Err(fail("blocked-run-shows", format!("liveness_state {} with the tasks {}", self.debug["execution"]["liveness_state"],
                short(&self.debug["pending_workflow_tasks"], 600))));
        }
        if !tasks.is_empty() {
            return Ok(());
        }
        let undelivered = self.undelivered_signals();
        if !undelivered.is_empty() {
            return Err(fail(
                "signal-delivered",
                format!(
                    "accepted signal(s) {undelivered:?} that the contract declares have no workflow task to deliver them \
                     (liveness_state {}, {})",
                    self.debug["execution"]["liveness_state"], self.debug["execution"]["liveness_reason"]
                ),
            ));
        }
        let open = self.deliverable_updates();
        if !open.is_empty() {
            return Err(fail(
                "update-closes",
                format!(
                    "accepted update(s) {open:?} are open with no workflow task to deliver them (liveness_state {})",
                    self.debug["execution"]["liveness_state"]
                ),
            ));
        }
        let activities = self.debug["pending_activities"].as_array().map(Vec::len).unwrap_or(0);
        if self.all_sent() && activities == 0 && self.activity.is_none() && self.next_timer().is_none() && self.open_child().is_none()
            && self.stop_wait_ends().is_none()
        {
            return Err(fail(
                "liveness",
                format!(
                    "the run is {} with nothing able to wake it: no workflow task, activity, timer or end of a wait (liveness_state {}, {})",
                    self.status, self.debug["execution"]["liveness_state"], self.debug["execution"]["liveness_reason"]
                ),
            ));
        }
        Ok(())
    }

    fn declared_signals(&self) -> Vec<String> {
        let Some(index) = self.declaration else { return Vec::new() };
        let contract = &self.scenario.declarations[index as usize].1;
        contract["signals"].as_array().into_iter().flatten().filter_map(|name| name.as_str().map(str::to_owned)).collect()
    }

    fn undelivered_signals(&self) -> Vec<String> {
        let declared = self.declared_signals();
        let history = counting(&self.history);
        let applied: BTreeSet<&str> =
            history.iter().filter(|e| e["event_type"] == "SignalApplied").filter_map(|e| e["payload"]["signal_id"].as_str()).collect();
        history
            .iter()
            .filter(|e| e["event_type"] == "SignalReceived")
            .filter(|e| e["payload"]["signal_name"].as_str().is_some_and(|name| declared.iter().any(|d| d == name)))
            .filter_map(|e| e["payload"]["signal_id"].as_str())
            .filter(|id| !applied.contains(id))
            .map(str::to_owned)
            .collect()
    }

    /// The open updates that still need a workflow task.
    fn deliverable_updates(&self) -> Vec<String> {
        if self.updates_held { Vec::new() } else { self.open_updates() }
    }

    fn open_updates(&self) -> Vec<String> {
        let closed: BTreeSet<&str> = self
            .history
            .iter()
            .filter(|e| matches!(e["event_type"].as_str(), Some("UpdateCompleted" | "UpdateFailed" | "UpdateRejected")))
            .filter_map(|e| e["payload"]["update_id"].as_str())
            .collect();
        self.history
            .iter()
            .filter(|e| e["event_type"] == "UpdateAccepted")
            .filter_map(|e| e["payload"]["update_id"].as_str())
            .filter(|id| !closed.contains(id))
            .map(str::to_owned)
            .collect()
    }

    // ------------------------------------------------------------ actions

    /// Performs one step. A step that finds nothing to do says so in
    /// `effects`, so that the coverage report counts it.
    pub(crate) async fn perform(&mut self, action: Action) -> Check {
        self.trace.push(action);
        self.idle = false;
        let result = match action {
            Action::Register(index) => self.register(index).await,
            Action::Send(index) => self.send(index).await,
            Action::PollWorkflow => self.poll_workflow().await.map(|leased| self.idle = !leased),
            Action::TurnStep => self.turn_step().await,
            Action::ExpireLease => self.expire_lease(true).await,
            Action::ExpireSilentLease => self.expire_lease(false).await,
            Action::PollActivity => self.poll_activity().await.map(|leased| self.idle = !leased),
            Action::AdmitActivity => self.admit_activity().await,
            Action::ReleaseActivity => self.leave_reservation(true).await,
            Action::LoseReservation => self.leave_reservation(false).await,
            Action::Heartbeat => self.heartbeat().await,
            Action::CompleteActivity => self.complete_activity().await,
            Action::FailActivity => self.fail_activity().await,
            Action::AcknowledgeCancellation => self.acknowledge().await,
            Action::TimeoutActivity => self.timeout_activity().await,
            Action::Reregister(holder) => self.reregister(holder).await,
            Action::AdvanceClock => self.advance_clock().await,
            Action::BlockReplay => self.block_replay().await,
            Action::Repair => self.repair().await,
            Action::EndChild(end) => self.end_child(end).await,
        };
        self.effects.push((action, !self.idle));
        result?;
        if let Some(failure) = self.pending.take() {
            return Err(failure);
        }
        if let Some(error) = self.server.server_error.clone() {
            return Err(fail("server-error", error));
        }
        Ok(())
    }

    async fn register(&mut self, index: u8) -> Check {
        let (_, contract) = &self.scenario.declarations[index as usize];
        let mut body = registration(WORKER_ID, QUEUE, self.scenario.workflow_type, self.scenario.activity_types);
        // Without a contract, every signal is accepted and only a wait takes it.
        body["workflow_command_contracts"] = if contract.is_null() { json!({}) } else { json!({ self.scenario.workflow_type: contract }) };
        if self.scenario.admits {
            body["capabilities"].as_array_mut().unwrap().push(json!("activity_delivery_release_v1"));
        }
        let (status, answer) = self.server.call("POST", "/api/worker/register", body).await;
        if status != StatusCode::CREATED {
            return Err(fail("worker-registers", format!("register -> {status}: {}", short(&answer, 400))));
        }
        self.token = answer["registration_token"].as_str().map(str::to_owned);
        self.server.heartbeat = Some(json!({"worker_id": WORKER_ID, "registration_token": self.token}));
        self.declaration = Some(index);
        if !self.started() {
            self.bound = true;
        }
        Ok(())
    }

    async fn send(&mut self, index: u8) -> Check {
        self.sent[index as usize] = true;
        let event = self.scenario.events[index as usize].clone();
        let control = format!("/api/workflows/{WORKFLOW_ID}");
        let (path, body, keys): (String, Value, &[&'static str]) = match &event {
            Event::Start => {
                let body = json!({"workflow_id": WORKFLOW_ID, "workflow_type": self.scenario.workflow_type,
                    "task_queue": QUEUE, "input": envelope(Payload::Array(vec![]))});
                let (status, answer) = self.server.call("POST", "/api/workflows", body).await;
                if status != StatusCode::CREATED {
                    return Err(fail("start-accepted", format!("start -> {status}: {}", short(&answer, 400))));
                }
                self.run_id = answer["run_id"].as_str().map(str::to_owned);
                self.answers.insert(index, (status, answer));
                return Ok(());
            }
            Event::Signal { name, value } => (
                format!("{control}/signal/{name}"),
                json!({"input": envelope(Payload::Array(vec![Payload::String((*value).into())])), "request_id": format!("signal-{index}")}),
                &["command_id", "outcome", "signal_name", "run_id"],
            ),
            Event::Update { name, value } => (
                format!("{control}/update/{name}"),
                json!({"input": envelope(Payload::Array(vec![Payload::Long(*value)])), "request_id": format!("update-{index}"),
                    "wait_for": "accepted"}),
                &["update_id", "command_id", "update_name", "run_id"],
            ),
            Event::Message { value } => {
                // Sent again, it keeps its position and isn't delivered again.
                let path = format!("{control}/message-streams/{INBOX}/messages");
                let body = json!({"message_id": format!("message-{index}"), "input": [value]});
                let (status, answer) = self.server.call("POST", &path, body.clone()).await;
                if status == StatusCode::ACCEPTED {
                    let keys = vec![("position", answer["position"].clone())];
                    self.retry_now(&Receipt { path, body, status: StatusCode::OK, or: &[], keys }).await?;
                } else if !self.closed_now().await {
                    return Err(fail("message-accepted", format!("message -> {status}: {}", short(&answer, 400))));
                }
                self.answers.insert(index, (status, answer));
                return Ok(());
            }
            Event::Query { name } => return self.query(index, name).await,
            Event::Cancel | Event::CancelWithin(_) => {
                let seconds = if let Event::CancelWithin(seconds) = &event { *seconds } else { 3600 };
                for (other, sent) in self.scenario.events.iter().zip(&mut self.sent) {
                    *sent |= matches!(other, Event::CancelWithin(_));
                }
                let body = json!({"reason": "explorer cancel", "cleanup_timeout_seconds": seconds});
                let (status, answer) = self.server.call("POST", &format!("{control}/cancel"), body).await;
                if status.is_server_error() {
                    return Err(fail("cancellation-requested", format!("cancel -> {status}: {}", short(&answer, 400))));
                }
                self.answers.insert(index, (status, answer));
                return Ok(());
            }
            Event::Terminate => (format!("{control}/terminate"), json!({"reason": "explorer terminate"}), &["run_id"]),
        };
        let (status, answer) = self.server.call("POST", &path, body.clone()).await;
        if self.checking {
            self.check_admission(&event, status, &answer).await?;
        }
        if status == StatusCode::CONFLICT && answer["retryable"] == true {
            // Refused for now (the run has not bound its contract yet),
            // recording nothing: the caller sends it again later, and no
            // repeat of this answer is owed.
            self.refusals[index as usize] += 1;
            self.sent[index as usize] = self.refusals[index as usize] > 2;
            self.answers.insert(index, (status, answer));
            return Ok(());
        }
        let mut keys: Vec<(&'static str, Value)> = keys.iter().map(|key| (*key, answer[*key].clone())).collect();
        if matches!(event, Event::Signal { .. }) && answer["command_status"] == "rejected" {
            // Only an accepted command reserves its key (Server #934, the
            // receipt model in formal/DurableWorkflow/Receipts/Model.lean,
            // docs/server-reference.md): a refused signal's retry is evaluated
            // again and records its own refusal. It must answer the same
            // refusal and add no history, but its command is a new one.
            keys.retain(|(key, _)| *key != "command_id");
            keys.push(("reason", answer["reason"].clone()));
        }
        let (status_again, or) = match &event {
            // Terminate carries no idempotency key: a repeat finds the run
            // closed and is refused without a new event.
            Event::Terminate => {
                keys.push(("outcome", json!("rejected_not_active")));
                (StatusCode::CONFLICT, &[][..])
            }
            Event::Update { .. } if status == StatusCode::ACCEPTED => (status, &[StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY][..]),
            _ => (status, &[][..]),
        };
        let closes = matches!(event, Event::Terminate) && status.is_success();
        self.answers.insert(index, (status, answer));
        let receipt = Receipt { path, body, status: status_again, or, keys };
        if closes && !self.closed_now().await {
            // A cancel the run has not acted on yet: its repeat is checked
            // once the run has closed.
            self.receipts.push(receipt);
            return Ok(());
        }
        self.retry_now(&receipt).await?;
        self.receipts.push(receipt);
        Ok(())
    }

    /// A signal or update the run's bound contract declares is accepted
    /// while the run is open.
    async fn check_admission(&mut self, event: &Event, status: StatusCode, answer: &Value) -> Check {
        let (member, name) = match event {
            Event::Signal { name, .. } => ("signals", *name),
            Event::Update { name, .. } => ("updates", *name),
            _ => return Ok(()),
        };
        if status == StatusCode::ACCEPTED || status == StatusCode::OK || !self.bound {
            return Ok(());
        }
        let Some(index) = self.declaration else { return Ok(()) };
        let declared = self.scenario.declarations[index as usize].1[member]
            .as_array()
            .is_some_and(|names| names.iter().any(|declared| declared == name));
        if !declared {
            return Ok(());
        }
        let (_, described) = self
            .server
            .call("GET", &format!("/api/workflows/{WORKFLOW_ID}/runs/{}", self.run_id.clone().unwrap_or_default()), Value::Null)
            .await;
        let open = described["status"].as_str().is_some_and(|status| !TERMINAL_STATUSES.contains(&status));
        if !open {
            return Ok(());
        }
        Err(fail(
            "admission",
            format!(
                "{name} is declared in the run's bound contract and the run is open, yet it was refused {status}: {} {}",
                answer["reason"], answer["message"]
            ),
        ))
    }

    /// A query: the control-plane call waits for a query task, which the
    /// worker answers.
    async fn query(&mut self, index: u8, name: &str) -> Check {
        let path = format!("/api/workflows/{WORKFLOW_ID}/query/{name}");
        let body = json!({"input": envelope(Payload::Array(vec![]))});
        let pending = tokio::spawn(self.server.detached("POST", &path, body.clone()));
        let mut task = Value::Null;
        if self.turn.is_some() && self.token.is_some() {
            task = self.query_enqueued(&pending).await?;
        }
        // A query waits behind a leased workflow task (its history cutoff
        // is fixed then; src/runtime/queries.rs): the worker finishes the
        // turn it holds before it can take the query.
        for _ in 0..8 {
            if self.turn.is_none() {
                break;
            }
            self.turn_step().await?;
        }
        if self.token.is_some() {
            // The query is enqueued by the spawned request: poll until its
            // task appears or the request has answered.
            let poll = json!({"worker_id": WORKER_ID, "task_queue": QUEUE, "timeout_seconds": 0,
                "registration_token": self.token});
            for _ in 0..60 {
                if task.is_object() {
                    break;
                }
                let (_, polled) = self.server.call("POST", "/api/worker/query-tasks/poll", poll.clone()).await;
                task = polled["task"].clone();
                if task.is_object() || pending.is_finished() {
                    break;
                }
                if polled["poll_status"] == "workflow_task_pending" {
                    // A ready workflow task holds the query: the worker
                    // takes that turn first (`performPoll`).
                    if self.poll_workflow().await? {
                        for _ in 0..8 {
                            if self.turn.is_none() {
                                break;
                            }
                            self.turn_step().await?;
                        }
                    }
                    continue;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if task.is_object() {
                // The delivered task's `server_time` is the Server's clock,
                // the simulated one in a debug build (Server #1989).
                let server_time = task["server_time"].as_str().and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
                if server_time.is_none_or(|at| (at.with_timezone(&chrono::Utc) - self.server.now()).num_seconds().abs() > 60) {
                    return Err(fail(
                        "query-clock",
                        format!("query task server_time {} is not the server clock {}", task["server_time"], self.server.now()),
                    ));
                }
                let id = task["query_task_id"].as_str().unwrap_or_default().to_owned();
                let answer = envelope(Payload::String("answered".into()));
                let body = json!({"lease_owner": task["lease_owner"], "registration_token": self.token,
                    "query_task_attempt": task["query_task_attempt"], "result_envelope": answer});
                self.server.call("POST", &format!("/api/worker/query-tasks/{id}/complete"), body).await;
            }
        }
        let abort = pending.abort_handle();
        let wait = std::env::var("DW_EXPLORER_QUERY_WAIT").ok().and_then(|seconds| seconds.parse().ok()).unwrap_or(5);
        let (status, answer) = match tokio::time::timeout(std::time::Duration::from_secs(wait), pending).await {
            Ok(Ok(answer)) => answer,
            _ => {
                abort.abort();
                return Err(fail("query-answers", format!("{path} did not return within {wait}s")));
            }
        };
        self.server.record("POST", &path, &body, status, &answer);
        if status == StatusCode::OK {
            let value = harness::decode(&answer["result_envelope"]).or_else(|| harness::decode(&answer["result"]));
            if value != Some(Payload::String("answered".into())) {
                return Err(fail("query-answers", format!("query answered {status} with {}", short(&answer, 300))));
            }
        }
        self.answers.insert(index, (status, answer));
        Ok(())
    }

    /// Waits until the Server has the query, held behind the worker's turn,
    /// and returns its task if that turn's lease no longer holds it. The request runs beside the worker's own calls, and one that
    /// arrives after the turn has finished reads a later history and waits
    /// for the next ready task: another ordering, which `turn-step` before
    /// the query explores.
    async fn query_enqueued(&mut self, pending: &tokio::task::JoinHandle<(StatusCode, Value)>) -> Result<Value, Failure> {
        let poll = json!({"worker_id": WORKER_ID, "task_queue": QUEUE, "timeout_seconds": 0, "registration_token": self.token});
        for _ in 0..200 {
            let (_, polled) = self.server.call("POST", "/api/worker/query-tasks/poll", poll.clone()).await;
            if polled["poll_status"] != "empty" || pending.is_finished() {
                return Ok(polled["task"].clone());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err(fail("query-answers", "a query sent during a turn did not reach the queue"))
    }

    /// Sends an idempotent request again and checks the answer repeats
    /// the first one and adds no history.
    async fn retry_now(&mut self, receipt: &Receipt) -> Check {
        if !self.checking {
            return Ok(());
        }
        let before = self.history_length().await;
        self.retry(receipt).await?;
        let after = self.history_length().await;
        if after != before {
            return Err(fail("idempotent-retry", format!("repeating POST {} added history: {before} -> {after} events", receipt.path)));
        }
        Ok(())
    }

    async fn retry(&mut self, receipt: &Receipt) -> Check {
        let (status, answer) = self.server.call("POST", &receipt.path, receipt.body.clone()).await;
        if status != receipt.status && !receipt.or.contains(&status) {
            return Err(fail(
                "idempotent-retry",
                format!("repeating POST {} answered {status}, expected {}: {}", receipt.path, receipt.status, short(&answer, 300)),
            ));
        }
        for (key, value) in &receipt.keys {
            if answer[*key] != *value {
                return Err(fail(
                    "idempotent-retry",
                    format!("repeating POST {} answered {key}={}, expected {}", receipt.path, answer[*key], value),
                ));
            }
        }
        Ok(())
    }

    async fn history_length(&mut self) -> usize {
        let Some(run_id) = self.run_id.clone() else { return 0 };
        let (_, body) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/runs/{run_id}/history"), Value::Null).await;
        body["events"].as_array().map(Vec::len).unwrap_or(0)
    }

    fn fence(&self, task: &Value) -> Value {
        json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
            "registration_token": self.token})
    }

    /// Leases a workflow task, if one is ready. Returns whether it did.
    async fn poll_workflow(&mut self) -> Result<bool, Failure> {
        self.polls += 1;
        let body = json!({"worker_id": WORKER_ID, "task_queue": QUEUE, "timeout_seconds": 0,
            "registration_token": self.token, "poll_request_id": format!("workflow-poll-{}", self.polls)});
        let (status, answer) = self.server.call("POST", "/api/worker/workflow-tasks/poll", body.clone()).await;
        if status != StatusCode::OK {
            return Err(fail("worker-polls", format!("workflow poll -> {status}: {}", short(&answer, 300))));
        }
        let task = answer["task"].clone();
        if !task.is_object() {
            return Ok(false);
        }
        let id = task["task_id"].as_str().unwrap_or_default().to_owned();
        // The server records a task for each wake, beside a ready one
        // (src/runtime/selections.rs coalesces only parallel groups), so a
        // task still ready now may resume what this turn consumes.
        let (_, debug) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/debug"), Value::Null).await;
        for other in debug["pending_workflow_tasks"].as_array().into_iter().flatten() {
            if let Some(other) = other["task_id"].as_str().filter(|other| *other != id) {
                self.overtaken.insert(other.to_owned());
            }
        }
        let receipt = Receipt {
            path: "/api/worker/workflow-tasks/poll".into(),
            body,
            status,
            or: &[],
            keys: vec![("poll_status", answer["poll_status"].clone())],
        };
        if self.checking {
            let (_, again) = self.server.call("POST", &receipt.path, receipt.body.clone()).await;
            if again["task"]["task_id"] != task["task_id"] || again["task"]["workflow_task_attempt"] != task["workflow_task_attempt"] {
                return Err(fail("idempotent-retry", format!("repeating a workflow poll leased {} after {id}", again["task"]["task_id"])));
            }
        }
        let mut history = task["history_events"].as_array().cloned().unwrap_or_default();
        if let Some(page) = task["next_history_page_token"].as_str() {
            history.extend(self.history_pages(&task, page.to_owned()).await?);
        }
        let history = counting(&history);
        if self.checking {
            self.check_arrivals(&history)?;
        }
        if task["cancellation_request"].is_object() {
            self.updates_held = true;
        }
        let named = [task["resume_source_kind"].clone(), task["resume_source_id"].clone()];
        let before = self.sources.insert(id.clone(), named.clone());
        let again = before.is_some();
        let turn = Turn { task, history, calls: Vec::new() };
        if self.checking {
            if let Some(before) = before.filter(|before| *before != named && !skipped("resume-context")) {
                return Err(fail("resume-context", format!("task {id} named {before:?} when it was leased before and names {named:?} now")));
            }
            self.check_resume(&turn, again)?;
        }
        self.turn = Some(turn);
        Ok(true)
    }

    /// The history that a task is handed out with applies every message that
    /// arrived before, in the order in which they arrived (Server #2166). Four
    /// stay for a later task: a signal nothing takes, a signal for a wait that a
    /// requested cancellation is about to end, an update that this worker has no
    /// handler for, and what came after a time limit that waits.
    fn check_arrivals(&self, history: &[Value]) -> Check {
        if skipped("arrivals") {
            return Ok(());
        }
        let at = |value: &Value| value.as_str().and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok());
        let of = |kind: &'static str| history.iter().filter(move |event| event["event_type"] == kind);
        let message = |event: &Value| event["payload"][if event["payload"]["signal_id"].is_string() { "signal_id" } else { "update_id" }].clone();
        let applied: Vec<Value> = history.iter().filter(|event| matches!(event["event_type"].as_str(), Some("SignalApplied" | "UpdateApplied"))).map(message).collect();
        let answered: Vec<Value> = of("UpdateCompleted").map(message).collect();
        let ended: Vec<&Value> = of("TimerFired").chain(of("TimerCancelled")).map(|event| &event["payload"]["timer_id"]).collect();
        let limits: Vec<_> = of("TimerScheduled").filter(|event| !ended.contains(&&event["payload"]["timer_id"]))
            .filter_map(|event| at(&event["payload"]["fire_at"])).collect();
        let declares = |member: &str, name: &Value| self.declaration.is_some_and(|index|
            self.scenario.declarations[index as usize].1[member].as_array().is_some_and(|names| names.contains(name)));
        // The first worker that knows of a cancellation gets it at a wait
        // without a signal: a signal applied to that wait would be lost with it.
        let leaving = leaving(history, self.seen_through);
        for event in of("SignalApplied") {
            let sequence = event["sequence"].as_i64().unwrap_or(0);
            if sequence > self.seen_through && leaving.iter().any(|wait| wait["signal_wait_id"] == event["payload"]["signal_wait_id"]) {
                return Err(fail("signal-kept", format!("a signal went to a wait that a cancellation is about to end: {}", short(event, 300))));
            }
        }
        let mut arrived = Vec::new();
        for event in history.iter().filter(|event| matches!(event["event_type"].as_str(), Some("SignalReceived" | "UpdateAccepted"))) {
            let id = message(event);
            if applied.contains(&id) {
                arrived.push(id);
                continue;
            }
            let signal = event["event_type"] == "SignalReceived";
            if at(&event["recorded_at"]).is_some_and(|time| limits.iter().any(|limit| *limit <= time)) {
                break;
            }
            let held = signal && leaving.iter().any(|wait| wait["signal_name"] == event["payload"]["signal_name"]);
            if held || signal && !declares("signals", &event["payload"]["signal_name"]) || !signal && (self.updates_held || answered.contains(&id)) {
                continue;
            }
            if !signal && !declares("updates", &event["payload"]["update_name"]) {
                break;
            }
            return Err(fail("arrivals", format!("a task was handed out without applying {}", short(event, 300))));
        }
        // What this hand-out applied is the end of the history, after what a
        // worker has seen: a message that nothing took then can be taken now.
        let last: Vec<&Value> = history.iter().rev().take_while(|event| event["sequence"].as_i64().unwrap_or(0) > self.seen_through
            && !matches!(event["event_type"].as_str(), Some("SignalReceived" | "UpdateAccepted"))).filter(|event| matches!(event["event_type"].as_str(), Some("SignalApplied" | "UpdateApplied"))).collect();
        let places: Vec<_> = last.iter().rev().map(|event| arrived.iter().position(|id| *id == message(event))).collect();
        if !places.is_sorted() {
            return Err(fail("arrivals", format!("messages were applied in another order than they arrived: {}", short(&json!(last), 900))));
        }
        Ok(())
    }

    /// Each message is applied once, and each caller gets one answer, its own.
    fn check_messages(&self) -> Check {
        let history = counting(&self.history);
        let of = |kind: &'static str| history.iter().filter(move |event| event["event_type"] == kind);
        for (kind, id) in [("SignalApplied", "signal_id"), ("UpdateApplied", "update_id"), ("UpdateCompleted", "update_id")] {
            let mut seen = BTreeSet::new();
            for event in of(kind) {
                if !seen.insert(event["payload"][id].to_string()) {
                    return Err(fail("message-once", format!("a second {kind}: {}", short(event, 300))));
                }
            }
        }
        let mut taken = BTreeSet::new();
        for cursor in of("MessageCursorAdvanced").filter(|event| event["payload"]["stream_key"] == INBOX) {
            if !taken.insert(cursor["payload"]["new_position"].to_string()) {
                return Err(fail("message-once", format!("a message was taken twice: {}", short(cursor, 300))));
            }
        }
        // Signals of one name are applied in the order in which they arrived.
        let mut last = std::collections::BTreeMap::new();
        for event in of("SignalApplied") {
            let received = of("SignalReceived").position(|receipt| receipt["payload"]["signal_id"] == event["payload"]["signal_id"]);
            if last.insert(event["payload"]["signal_name"].to_string(), received).is_some_and(|before| before > received) {
                return Err(fail("signal-order", format!("a signal was applied after a later one: {}", short(event, 300))));
            }
        }
        for answer in of("UpdateCompleted").filter(|event| event["payload"]["result"].is_object()) {
            let applied = of("UpdateApplied").find(|event| event["payload"]["update_id"] == answer["payload"]["update_id"]);
            let Some(applied) = applied else {
                return Err(fail("message-once", format!("an answer to an update that no task applied: {}", short(answer, 300))));
            };
            if harness::decode(&answer["payload"]["result"]) != Some(Payload::Long(update_number(applied) + 1)) {
                return Err(fail("message-once", format!("an update got another one's answer: {}", short(answer, 300))));
            }
        }
        Ok(())
    }

    /// The task names what woke it. One leased `again` that never named a
    /// source is the run's first, repaired after a later task took its turn:
    /// what arrived since then has tasks of its own, right behind it. A task
    /// that applies messages may name no source.
    fn check_resume(&self, turn: &Turn, again: bool) -> Check {
        if skipped("resume-context") {
            return Ok(());
        }
        let task = &turn.task;
        let missing: Vec<&str> = RESUME_FIELDS.iter().copied().filter(|field| task.get(*field).is_none()).collect();
        if !missing.is_empty() {
            return Err(fail("resume-context", format!("leased workflow task lacks resume fields {missing:?}")));
        }
        // Wake sources: what was recorded since the last finished turn's
        // snapshot.
        let since = |event: &&Value| event["sequence"].as_i64().unwrap_or(0) > self.seen_through;
        let applies = turn.history.iter().filter(since).any(|event| matches!(event["event_type"].as_str(), Some("SignalApplied" | "UpdateApplied")));
        let wakes: Vec<(&str, &str, &Value)> = turn
            .history
            .iter()
            .filter(since)
            .filter_map(|event| {
                let payload = &event["payload"];
                let (kind, id) = match event["event_type"].as_str()? {
                    "ActivityCompleted" | "ActivityFailed" | "ActivityTimedOut" | "ActivityCancelled" => {
                        ("activity_execution", payload["activity_execution_id"].as_str()?)
                    }
                    "TimerFired" => ("timer", payload["timer_id"].as_str()?),
                    "ActivityCancellationAcknowledged" => ("activity_cancellation_acknowledged", ""),
                    _ => return None,
                };
                Some((kind, id, event))
            })
            .collect();
        let kind = task["resume_source_kind"].as_str();
        let source = task["resume_source_id"].as_str();
        let Some(kind) = kind else {
            // The first task resumes nothing; later ones resume what arrived.
            if self.turned && !again && !applies && !wakes.is_empty() {
                let named: Vec<String> = wakes.iter().map(|(_, _, e)| format!("{} {}", e["sequence"], e["event_type"])).collect();
                return Err(fail(
                    "resume-context",
                    format!(
                        "a workflow task leased after {named:?} carries no resume_source_kind (attempt {})",
                        task["workflow_task_attempt"]
                    ),
                ));
            }
            return Ok(());
        };
        let known = wakes.iter().any(|(wake, _, _)| *wake == kind);
        if !known {
            return Ok(());
        }
        let Some((_, _, event)) = wakes.iter().find(|(wake, id, _)| *wake == kind && (id.is_empty() || Some(*id) == source)) else {
            if task["task_id"].as_str().is_some_and(|id| self.overtaken.contains(id)) && self.recorded_source(turn, kind, source) {
                return Ok(());
            }
            return Err(fail(
                "resume-context",
                format!("resume_source_kind {kind} names {source:?}, which no {kind} event since the last turn has"),
            ));
        };
        let payload = &event["payload"];
        let expect: Vec<(&str, Value)> = match kind {
            "activity_execution" => vec![
                ("activity_execution_id", payload["activity_execution_id"].clone()),
                ("activity_type", payload["activity_type"].clone()),
                ("workflow_sequence", payload["sequence"].clone()),
                ("workflow_event_type", event["event_type"].clone()),
            ],
            "timer" => vec![("timer_id", payload["timer_id"].clone())],
            _ => Vec::new(),
        };
        for (field, value) in expect {
            if task[field] != value {
                return Err(fail(
                    "resume-context",
                    format!(
                        "a task resumed by {} {} has {field}={}, history says {value}",
                        event["sequence"], event["event_type"], task[field]
                    ),
                ));
            }
        }
        Ok(())
    }

    fn nothing_to_do(&mut self) -> Check {
        self.idle = true;
        Ok(())
    }

    async fn turn_step(&mut self) -> Check {
        let Some(turn) = self.turn.as_ref() else { return self.nothing_to_do() };
        let step = (self.scenario.script)(turn);
        let id = turn.task["task_id"].as_str().unwrap_or_default().to_owned();
        let fence = self.fence(&turn.task);
        let turn_task = turn.task.clone();
        let snapshot = turn.history.last().and_then(|event| event["sequence"].as_i64()).unwrap_or(0);
        match step {
            Step::Unfit(sequence) => {
                self.turn = None;
                let mut body = fence;
                body["failure"] = json!({"type": "InvalidSignalArguments", "message": "the signal doesn't fit",
                    "reason": "invalid_signal_arguments", "sequence": sequence});
                let (status, answer) = self.server.call("POST", &format!("/api/worker/workflow-tasks/{id}/fail"), body).await;
                if status == StatusCode::CONFLICT || status == StatusCode::GONE {
                    return Ok(());
                }
                let open = self.open_workflow_tasks().await;
                if status != StatusCode::OK || !open.iter().any(|task| answer["next_task_id"] == *task.id && !task.blocked) {
                    return Err(fail("unfit-signal", format!("fail -> {status}: {}; then {open:?}", short(&answer, 400))));
                }
                Ok(())
            }
            Step::Call(route, fields) => {
                let mut body = fence;
                for (key, value) in fields.as_object().into_iter().flatten() {
                    body[key] = value.clone();
                }
                let (status, mut answer) = self.server.call("POST", &format!("/api/worker/workflow-tasks/{id}/{route}"), body).await;
                answer["http_status"] = json!(status.as_u16());
                // Once the lease has passed, the Server names the lost claim.
                let lost = matches!(answer["reason"].as_str(), Some("lease_owner_mismatch" | "workflow_task_attempt_mismatch" | "task_not_leased"
                    | "workflow_claim_mismatch" | "workflow_claim_expired"));
                let released = lost || answer["claim_released"] != false;
                // An SDK reads its history again after it opened a scope or
                // saved a prefix: the scope may have taken a request at once.
                if (answer["opened"] == true || answer["checkpointed"] == true)
                    && let Some(token) = answer["history_refresh_page_token"].as_str()
                {
                    let history = self.history_pages(&turn_task, token.to_owned()).await?;
                    if let Some(turn) = self.turn.as_mut() {
                        turn.history = history;
                    }
                }
                if let Some(turn) = self.turn.as_mut() {
                    turn.calls.push(answer);
                }
                if (status == StatusCode::CONFLICT || status == StatusCode::GONE) && released {
                    // The claim ended under the worker (closed run or lost
                    // lease). A refusal that keeps the claim (`claim_released:
                    // false`) leaves the turn to the script.
                    self.turn = None;
                }
                Ok(())
            }
            step @ (Step::Complete(_) | Step::CompleteTaking(..) | Step::CompleteAt(..)) => {
                let (steps, taken, point) = match step {
                    Step::CompleteTaking(steps, through) => (steps, Some(through), None),
                    Step::CompleteAt(steps, point) => (steps, None, Some(point)),
                    Step::Complete(steps) => (steps, None, None),
                    Step::Call(..) | Step::Unfit(_) => unreachable!(),
                };
                // The worker answers the updates that this task applied, and
                // the workflow goes on in the same turn.
                let mut commands = turn.answers();
                commands.extend(steps);
                let mut fence = fence;
                if let Some(point) = point {
                    fence["cancellation_point"] = point;
                }
                let (route, body) = if commands.is_empty() {
                    let mut body = fence;
                    body["failure"] = json!({"message": "turn ends without a new command", "type": WAITING});
                    ("fail", body)
                } else {
                    let mut body = fence;
                    body["commands"] = Value::Array(commands);
                    if let Some(through) = taken {
                        body["message_stream_cursors"] = json!([{"stream_name": INBOX, "through_position": through}]);
                    }
                    ("complete", body)
                };
                let path = format!("/api/worker/workflow-tasks/{id}/{route}");
                let (status, answer) = self.server.call("POST", &path, body.clone()).await;
                if status == StatusCode::OK {
                    self.finish_turn(snapshot);
                } else {
                    // Nothing was recorded, for example because the lease had
                    // ended: what woke this turn wakes the next one again.
                    self.turn = None;
                }
                if status == StatusCode::CONFLICT && self.checking {
                    self.observe().await?;
                    self.check_condition_refusal(snapshot, &answer)?;
                    if matches!(answer["reason"].as_str(), Some("invalid_commands" | "update_not_answered")) {
                        return Err(fail("turn-accepted", format!("{route} -> 409: {}", short(&answer, 400))));
                    }
                }
                if status == StatusCode::UNPROCESSABLE_ENTITY {
                    return Err(fail("turn-accepted", format!("{route} -> 422: {}", short(&answer, 400))));
                }
                if status == StatusCode::OK && route == "complete" {
                    self.bound = true;
                    let receipt = Receipt {
                        path,
                        body,
                        status,
                        or: &[],
                        keys: vec![("outcome", answer["outcome"].clone()), ("created_task_ids", answer["created_task_ids"].clone())],
                    };
                    self.retry_now(&receipt).await?;
                }
                Ok(())
            }
        }
    }

    /// Whether the turn's history records the wake a task names.
    fn recorded_source(&self, turn: &Turn, kind: &str, source: Option<&str>) -> bool {
        let field = match kind {
            "activity_execution" => "activity_execution_id",
            "timer" => "timer_id",
            _ => return false,
        };
        source.is_some() && turn.history.iter().any(|event| event["payload"][field].as_str() == source)
    }

    /// A leased task's history from a page token on.
    async fn history_pages(&mut self, task: &Value, first: String) -> Result<Vec<Value>, Failure> {
        let id = task["task_id"].as_str().unwrap_or_default();
        let mut history = Vec::new();
        let mut token = Some(first);
        while let Some(page) = token {
            let mut body = self.fence(task);
            body["next_history_page_token"] = json!(page);
            let (status, answer) = self.server.call("POST", &format!("/api/worker/workflow-tasks/{id}/history"), body).await;
            if status != StatusCode::OK {
                return Err(fail("worker-polls", format!("task history page -> {status}: {}", short(&answer, 300))));
            }
            history.extend(answer["history_events"].as_array().cloned().unwrap_or_default());
            token = answer["next_history_page_token"].as_str().filter(|token| !token.is_empty()).map(str::to_owned);
        }
        Ok(history)
    }

    fn finish_turn(&mut self, snapshot: i64) {
        self.turn = None;
        self.turned = true;
        self.seen_through = self.seen_through.max(snapshot);
    }

    /// Moves the clock. The time that the steps themselves took, a few
    /// milliseconds each, is part of it,
    /// so a jump that ends within moments of another deadline passes it in one
    /// execution and not in the next. It then goes on until clearly after it.
    async fn move_clock(&mut self, seconds: i64) {
        self.move_clock_past(seconds * 1000, 2000).await;
    }

    /// `past`: how far the step goes past each deadline close to its end, in milliseconds.
    async fn move_clock_past(&mut self, ms: i64, past: i64) {
        // A replayed prefix observes nothing between its steps.
        let _ = self.observe_quietly().await;
        let rows = |list: &str| self.debug[list].as_array().cloned().unwrap_or_default();
        let mut deadlines: Vec<Value> = rows("pending_workflow_tasks").iter().map(|task| task["lease_expires_at"].clone()).collect();
        for activity in rows("pending_activities") {
            deadlines.extend([activity["current_attempt"]["lease_expires_at"].clone(), activity["close_deadline_at"].clone(),
                activity["schedule_deadline_at"].clone(), activity["heartbeat_deadline_at"].clone()]);
        }
        let mut deadlines: Vec<_> = deadlines.iter().filter_map(Value::as_str)
            .filter_map(|at| chrono::DateTime::parse_from_rfc3339(at).ok()).map(|at| at.with_timezone(&chrono::Utc))
            .chain(self.next_wake()).collect();
        deadlines.sort();
        let from = self.server.now();
        let mut to = from + chrono::Duration::milliseconds(ms);
        let aimed = to;
        for at in deadlines {
            if (at - to).num_milliseconds().abs() <= CLOSE_MS {
                to = to.max(at + chrono::Duration::milliseconds(past));
            }
        }
        // The deadline a step aims at is up to two seconds before its end.
        if (to - aimed).num_milliseconds() > 1000 {
            STRETCHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // The Server's own maintenance loop runs beside the steps. A tick that
        // is under way when the clock jumps has looked for ended activities
        // at the old time and looks for due timers at the new one, so a timer
        // could fire before an activity limit that ended long before it. The
        // timers wait until a whole tick has run at the new time.
        let seconds = ((to - from).num_milliseconds() + 999) / 1000;
        let end = from + chrono::Duration::seconds(seconds + 1) + chrono::Duration::milliseconds(harness::clocks_apart_ms());
        let due: Vec<_> = self.pending_timers().filter(|(_, at)| *at <= end)
            .map(|(id, _)| durable_workflow_server::runtime::timer_holds::hold_timer(id)).collect();
        self.server.advance(seconds).await;
        if !due.is_empty() {
            drop(due);
            self.server.tick().await;
        }
    }

    async fn expire_lease(&mut self, renew_when_timed: bool) -> Check {
        let Some(turn) = self.turn.take() else { return self.nothing_to_do() };
        self.expiries_used += 1;
        let task_id = turn.task["task_id"].as_str().unwrap_or_default();
        let mut lease = turn.task["lease_expires_at"].clone();
        if self.scenario.events.iter().any(|event| matches!(event, Event::CancelWithin(_))) {
            if renew_when_timed {
                let path = format!("/api/worker/workflow-tasks/{task_id}/heartbeat");
                let (status, renewed) = self.server.call("POST", &path, self.fence(&turn.task)).await;
                if status != StatusCode::OK {
                    return Err(fail("claim-renews", format!("heartbeat -> {status}: {}", short(&renewed, 400))));
                }
                lease = renewed["lease_expires_at"].clone();
            } else {
                // Server #2247: the worker died without renewing since the
                // cancellation request; advance past the Server's stored lease.
                let (_, debug) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/debug"), Value::Null).await;
                if let Some(current) = debug["pending_workflow_tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|task| task["task_id"] == task_id)
                    .and_then(|task| task.get("lease_expires_at"))
                    .filter(|value| value.is_string())
                {
                    lease = current.clone();
                }
            }
        }
        let expires = lease
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&chrono::Utc));
        let seconds = expires.map(|at| (at - self.server.now()).num_seconds() + 2).unwrap_or(120).max(1);
        self.move_clock(seconds).await;
        Ok(())
    }

    async fn advance_clock(&mut self) -> Check {
        // A breadth-first prefix is replayed without observing each step, so
        // read which timers are due now rather than trusting an old reading.
        self.observe_quietly().await?;
        let Some(at) = self.next_wake() else { return self.nothing_to_do() };
        // At least 2: a timer that is due already gives less, and a blocked
        // task is offered again after 1 second. With a step of 1 second, the
        // speed of the machine decided whether that had passed.
        let left = (at - self.server.now()).num_milliseconds();
        let apart = harness::clocks_apart_ms();
        if left > apart && apart > 0 {
            // First to the time at which it's due for the one Server and not for the other.
            self.move_clock_past(left - apart * 2 / 3, -apart * 2 / 3).await;
        } else {
            self.move_clock((left / 1000 + 2).max(2)).await;
        }
        Ok(())
    }

    /// The run's ready and leased workflow tasks.
    async fn open_workflow_tasks(&mut self) -> Vec<OpenTask> {
        let (_, debug) = self.server.call("GET", &format!("/api/workflows/{WORKFLOW_ID}/debug"), Value::Null).await;
        let open = |task: &&Value| matches!(task["status"].as_str(), Some("ready" | "leased"));
        debug["pending_workflow_tasks"].as_array().into_iter().flatten().filter(open)
            .filter_map(|task| Some(OpenTask {
                id: task["task_id"].as_str()?.to_owned(),
                blocked: task["replay_blocked"] == true,
            })).collect()
    }

    async fn block_replay(&mut self) -> Check {
        let Some(turn) = self.turn.take() else { return Ok(()) };
        self.blocks_used += 1;
        let id = turn.task["task_id"].as_str().unwrap_or_default().to_owned();
        let mut body = self.fence(&turn.task);
        body["failure"] = json!({"type": "NonDeterministicReplayError", "message": "the explorer can't replay this history",
            "reason": "condition_wait_key_mismatch", "sequence": 1});
        let (status, answer) = self.server.call("POST", &format!("/api/worker/workflow-tasks/{id}/fail"), body).await;
        if status == StatusCode::CONFLICT || status == StatusCode::GONE {
            return Ok(());
        }
        if status != StatusCode::OK || answer["recorded"] != true {
            return Err(fail("replay-blocks", format!("fail -> {status}: {}", short(&answer, 400))));
        }
        // The same task is offered again, unless another turn is open already.
        let open = self.open_workflow_tasks().await;
        if answer["next_task_id"] != Value::Null && answer["next_task_id"] != *id || !open.iter().any(|task| task.blocked) {
            return Err(fail("replay-blocks", format!("fail -> {}; then {open:?}", short(&answer, 400))));
        }
        Ok(())
    }

    /// Server #2109: a repair offers the blocked task now. It neither adds nor
    /// takes away a task of the run.
    async fn repair(&mut self) -> Check {
        let open = self.open_workflow_tasks().await;
        let (status, answer) = self.server.call("POST", &format!("/api/workflows/{WORKFLOW_ID}/repair"), json!({})).await;
        if status != StatusCode::OK || answer["outcome"] != "repair_dispatched" {
            return Err(fail("repair-tries-now", format!("repair -> {status}: {}", short(&answer, 400))));
        }
        self.observe().await?;
        let after = self.open_workflow_tasks().await;
        if after != open || self.paused().is_some() {
            return Err(fail("repair-tries-now", format!("open workflow tasks before the repair: {open:?}, after it: {after:?}")));
        }
        Ok(())
    }

    /// Ends the run's child: its worker takes the child's task and completes or
    /// fails it, or an operator cancels the child.
    async fn end_child(&mut self, end: ChildEnd) -> Check {
        self.observe_quietly().await?;
        let Some((workflow, run)) = self.open_child() else { return self.nothing_to_do() };
        let (path, body) = if end == ChildEnd::Cancelled {
            (format!("/api/workflows/{workflow}/runs/{run}/cancel"), json!({"reason": "explorer cancels the child"}))
        } else {
            let worker = registration("explorer-child-worker", CHILD_QUEUE, CHILD_TYPE, &[]);
            let (status, answer) = self.server.call("POST", "/api/worker/register", worker).await;
            if status != StatusCode::CREATED && status != StatusCode::OK {
                return Err(fail("worker-registers", format!("the child's worker: {status} {}", short(&answer, 400))));
            }
            let token = answer["registration_token"].clone();
            let poll = json!({"worker_id": "explorer-child-worker", "task_queue": CHILD_QUEUE, "timeout_seconds": 0, "registration_token": token});
            let (status, answer) = self.server.call("POST", "/api/worker/workflow-tasks/poll", poll).await;
            let task = &answer["task"];
            if !task.is_object() {
                return Err(fail("child-ends", format!("the open child has no task: {status} {}", short(&answer, 300))));
            }
            let command = match end {
                ChildEnd::Failed => json!({"type": "fail_workflow", "message": "explorer fails the child"}),
                _ => json!({"type": "complete_workflow", "result": envelope(Payload::Null)}),
            };
            (format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap_or_default()),
                json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "registration_token": token,
                    "commands": [command]}))
        };
        let (status, answer) = self.server.call("POST", &path, body).await;
        if status != StatusCode::OK {
            return Err(fail("child-ends", format!("POST {path} -> {status}: {}", short(&answer, 400))));
        }
        Ok(())
    }

    async fn poll_activity(&mut self) -> Result<bool, Failure> {
        self.polls += 1;
        let body = json!({"worker_id": WORKER_ID, "task_queue": QUEUE, "timeout_seconds": 0,
            "registration_token": self.token, "poll_request_id": format!("activity-poll-{}", self.polls)});
        let (status, answer) = self.server.call("POST", "/api/worker/activity-tasks/poll", body.clone()).await;
        if status != StatusCode::OK {
            return Err(fail("worker-polls", format!("activity poll -> {status}: {}", short(&answer, 300))));
        }
        let task = answer["task"].clone();
        if !task.is_object() {
            return Ok(false);
        }
        if self.checking {
            let (_, again) = self.server.call("POST", "/api/worker/activity-tasks/poll", body).await;
            if again["task"]["activity_attempt_id"] != task["activity_attempt_id"] {
                return Err(fail(
                    "idempotent-retry",
                    format!(
                        "repeating an activity poll leased attempt {} after {}",
                        again["task"]["activity_attempt_id"], task["activity_attempt_id"]
                    ),
                ));
            }
        }
        // Without a limit the policy says `max_attempts: null`
        // (src/runtime/activity_attempts.rs).
        let allowed = match task["retry_policy"].get("max_attempts") {
            Some(Value::Null) => i64::MAX,
            limit => limit.and_then(Value::as_i64).unwrap_or(1),
        };
        if self.checking && task["attempt_number"].as_i64().is_none_or(|attempt| attempt > allowed) {
            return Err(fail(
                "attempts-within-policy",
                format!("attempt {} of {} was delivered, but its retry policy allows {allowed}", task["attempt_number"], task["activity_type"]),
            ));
        }
        let reserved = task["admission_required"] == true;
        if self.scenario.admits && !reserved {
            return Err(fail("starts-when-confirmed", format!("the poll started {} at once: {}", task["activity_type"], short(&task, 300))));
        }
        self.activity = Some(HeldActivity { task, reserved, cancel_requested: false, request_id: None, token: self.token.clone() });
        Ok(true)
    }

    fn activity_fence(held: &HeldActivity) -> Value {
        json!({"lease_owner": held.task["lease_owner"], "activity_attempt_id": held.task["activity_attempt_id"],
            "registration_token": held.token})
    }

    async fn activity_call(&mut self, route: &str, extra: Value) -> (StatusCode, Value, String) {
        let held = self.activity.as_ref().expect("a held activity");
        let id = held.task["task_id"].as_str().unwrap_or_default().to_owned();
        let mut body = Self::activity_fence(held);
        for (key, value) in extra.as_object().into_iter().flatten() {
            body[key] = value.clone();
        }
        let path = format!("/api/worker/activity-tasks/{id}/{route}");
        let (status, answer) = self.server.call("POST", &path, body.clone()).await;
        if self.checking && status == StatusCode::OK && matches!(route, "complete" | "fail") {
            let receipt = Receipt {
                path: path.clone(),
                body,
                status: StatusCode::CONFLICT,
                or: &[],
                keys: vec![("outcome", answer["outcome"].clone()), ("recorded", json!(false)), ("reason", json!("stale_attempt"))],
            };
            if let Err(failure) = self.retry_now(&receipt).await {
                self.pending.get_or_insert(failure);
            }
        }
        (status, answer, path)
    }

    /// The worker goes away without confirming its reservation. The activity is
    /// free again, and the worker can't start it any more.
    async fn leave_reservation(&mut self, says_so: bool) -> Check {
        let Some(held) = self.activity.as_ref().filter(|held| held.reserved) else { return self.nothing_to_do() };
        self.unconfirmed_used += 1;
        if says_so {
            let (status, answer, _) = self.activity_call("release", json!({})).await;
            if status != StatusCode::OK {
                return Err(fail("unconfirmed-is-free", format!("release -> {status}: {}", short(&answer, 300))));
            }
        } else {
            self.reservations_lost += 1;
            let left = at(&held.task["lease_expires_at"]).map_or(120, |at| (at - self.server.now()).num_seconds() + 1);
            self.move_clock(left.max(1)).await;
        }
        let (status, answer, _) = self.activity_call("admit", json!({})).await;
        if status != StatusCode::CONFLICT {
            return Err(fail("unconfirmed-is-free", format!("a worker started what it no longer had: {status} {}", short(&answer, 300))));
        }
        self.activity = None;
        Ok(())
    }

    /// Confirms the reserved activity. A shield keeps the cancellation from it,
    /// and a refusal leaves nothing reserved.
    async fn admit_activity(&mut self) -> Check {
        let (status, answer, _) = self.activity_call("admit", json!({})).await;
        if status == StatusCode::OK {
            if let Some(held) = self.activity.as_mut() {
                held.reserved = false;
            }
            return Ok(());
        }
        let Some(held) = self.activity.take() else { return Ok(()) };
        self.observe_quietly().await?;
        let task = &held.task["task_id"];
        if self.debug["pending_workflow_tasks"].as_array().into_iter().flatten().any(|open| open["id"] == *task && open["status"] == "leased") {
            return Err(fail("refused-delivery-is-free", format!("the reservation outlives its refusal: {}", short(&answer, 300))));
        }
        let scheduled = self.history.iter().find(|event| event["event_type"] == "ActivityScheduled"
            && event["payload"]["activity_execution_id"] == held.task["activity_execution_id"]);
        let scope = scheduled.and_then(|event| event["payload"]["activity"]["cancellation_scope_id"].as_str());
        let reached = |scope: &str| self.history.iter()
            .any(|event| event["event_type"] == "CancellationScopeRequested" && event["payload"]["scope_id"] == scope);
        if !self.closed() && scope.is_some_and(|scope| !reached(scope)) {
            return Err(fail("shield-holds", format!("an activity in a shield may not start: {}", short(&answer, 300))));
        }
        Ok(())
    }

    /// The end of the cleanup time. A waiting activity that the cancellation
    /// may end is out of its queue until then, or until the workflow answers.
    fn cleanup_ends(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        let request = self.history.iter().find(|event| event["event_type"] == "CooperativeCancellationRequested")?;
        at(&request["payload"]["cancellation"]["cleanup_deadline_at"])
    }

    /// Once the workflow has answered its cancellation, no activity that it
    /// left open is still out of its queue.
    fn check_released(&self) -> Check {
        let Some(until) = self.cleanup_ends().filter(|_| !self.closed()) else { return Ok(()) };
        let tasks = self.debug["pending_workflow_tasks"].as_array().map(Vec::as_slice).unwrap_or_default();
        let answered = self.history.iter().any(|event| event["event_type"] == "CooperativeCancellationDelivered")
            || !tasks.iter().any(|task| task["task_type"] == "workflow");
        let held = |task: &&Value| task["task_type"] == "activity" && task["status"] == "ready" && at(&task["available_at"]) == Some(until);
        match tasks.iter().find(held) {
            Some(task) if answered => Err(fail("answered-is-released", format!("an activity is still held: {}", short(task, 600)))),
            _ => Ok(()),
        }
    }

    /// An activity from before the request that the cancellation ended never
    /// started after the request.
    fn check_ended_steps(&self) -> Check {
        let find = |kind: &str, id: &Value| self.history.iter().position(|event| event["event_type"] == kind
            && (id.is_null() || event["payload"]["activity_execution_id"] == *id));
        let Some(requested) = find("CooperativeCancellationRequested", &Value::Null) else { return Ok(()) };
        for event in self.history.iter().filter(|event| event["event_type"] == "ActivityCancelled") {
            let id = &event["payload"]["activity_execution_id"];
            if find("ActivityScheduled", id).is_some_and(|at| at < requested) && find("ActivityStarted", id).is_some_and(|at| at > requested) {
                return Err(fail("cancelled-step-stays-unstarted", format!("activity {id} started after the request and was then cancelled")));
            }
        }
        Ok(())
    }

    async fn complete_activity(&mut self) -> Check {
        let value = envelope(Payload::String("done".into()));
        self.activity_call("complete", json!({"result": value})).await;
        self.activity = None;
        Ok(())
    }

    async fn fail_activity(&mut self) -> Check {
        self.failures_used += 1;
        let failure = json!({"message": "explorer fails this attempt", "type": "ExplorerFailure", "non_retryable": false});
        self.activity_call("fail", json!({"failure": failure})).await;
        self.activity = None;
        Ok(())
    }

    async fn heartbeat(&mut self) -> Check {
        let (status, answer, _) = self.activity_call("heartbeat", json!({})).await;
        if status == StatusCode::OK && answer["cancel_requested"] == true {
            let mut request = answer["cancellation_request_id"]
                .as_str()
                .or_else(|| answer["cancellation"]["request_id"].as_str())
                .map(str::to_owned);
            if request.is_none() {
                self.observe_quietly().await?;
                request = self.scope_request_id();
            }
            if let Some(held) = self.activity.as_mut() {
                held.cancel_requested = true;
                held.request_id = request;
            }
        }
        if !status.is_success() {
            // The attempt is over (closed run, timed out or cancelled).
            self.activity = None;
        }
        Ok(())
    }

    fn scope_request_id(&self) -> Option<String> {
        self.history
            .iter()
            .rev()
            .find(|event| matches!(event["event_type"].as_str(), Some("ScopeCancellationRequested" | "CancellationScopeRequested" | "CooperativeCancellationRequested")))
            .and_then(|event| event["payload"]["request_id"].as_str().or_else(|| event["payload"]["workflow_command_id"].as_str()))
            .map(str::to_owned)
    }

    async fn acknowledge(&mut self) -> Check {
        let mut request = self.activity.as_ref().and_then(|held| held.request_id.clone());
        if request.is_none() {
            self.observe_quietly().await?;
            request = self.scope_request_id();
        }
        if request.is_none() {
            return self.nothing_to_do();
        }
        self.activity_call("acknowledge-cancellation", json!({"request_id": request})).await;
        self.activity = None;
        Ok(())
    }

    async fn timeout_activity(&mut self) -> Check {
        let Some(held) = self.activity.as_ref() else { return self.nothing_to_do() };
        self.timeouts_used += 1;
        let deadlines = &held.task["deadlines"];
        let nearest = ["heartbeat", "start_to_close", "schedule_to_close"]
            .iter()
            .filter_map(|key| deadlines[*key].as_str())
            .filter_map(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&chrono::Utc))
            .min();
        let seconds = nearest.map(|at| (at - self.server.now()).num_seconds() + 2).unwrap_or(301).max(1);
        // The worker keeps the attempt; its late calls must be refused.
        self.move_clock(seconds).await;
        Ok(())
    }

    /// Registers the worker's ID again while it holds an activity. The
    /// attempt goes on for both tokens as it did before, and registering
    /// records nothing.
    async fn reregister(&mut self, holder: Holder) -> Check {
        let Some(mut held) = self.activity.take() else { return self.nothing_to_do() };
        self.restarts_used += 1;
        self.turn = None;
        let starting = held.token.clone();
        let before = self.attempt_continues(&held).await;
        self.register(self.declaration.unwrap_or_default()).await?;
        if self.checking {
            let events = self.history.len();
            self.observe_quietly().await?;
            for token in [starting.clone(), self.token.clone()] {
                held.token = token;
                let after = self.attempt_continues(&held).await;
                if after != before || self.history.len() != events {
                    return Err(fail(
                        "attempt-survives-registration",
                        format!("registering again: can_continue {before:?} -> {after:?}, history {events} -> {}", self.history.len()),
                    ));
                }
            }
        }
        held.token = if holder == Holder::Overlapping { starting } else { self.token.clone() };
        if holder != Holder::Dead {
            self.activity = Some(held);
        }
        Ok(())
    }

    /// Whether the Server lets the held attempt's token renew its lease.
    async fn attempt_continues(&mut self, held: &HeldActivity) -> (StatusCode, Value) {
        let id = held.task["task_id"].as_str().unwrap_or_default();
        let (status, answer) =
            self.server.call("POST", &format!("/api/worker/activity-tasks/{id}/renew-lease"), Self::activity_fence(held)).await;
        (status, answer["can_continue"].clone())
    }

    /// Reads the history without checking the invariants of a finished step.
    async fn observe_quietly(&mut self) -> Check {
        let checking = std::mem::replace(&mut self.checking, false);
        let read = self.observe().await;
        self.checking = checking;
        read
    }

    // ------------------------------------------------------------ quiescence

    /// Sends the events not sent yet, then drains: the worker takes every
    /// task it can without moving the clock, then the clock moves to the
    /// next timer or deadline, until the run closes or nothing changes.
    /// Checks liveness, delivery and late idempotent retries at the end.
    pub(crate) async fn drain(&mut self) -> Check {
        self.checking = true;
        if self.token.is_none() {
            self.perform(Action::Register(0)).await?;
        }
        for index in 0..self.scenario.events.len() as u8 {
            if !self.sent[index as usize] {
                self.perform(Action::Send(index)).await?;
                self.observe().await?;
            }
        }
        for _round in 0..12 {
            self.settle().await?;
            if self.closed() {
                break;
            }
            // Nothing more happens without the clock.
            let undelivered = self.undelivered_signals();
            let pausing = self.paused().is_some();
            if !undelivered.is_empty() && !pausing {
                return Err(fail(
                    "signal-delivered",
                    format!(
                        "the worker drained every task, yet accepted signal(s) {undelivered:?} that the contract declares \
                         are undelivered (liveness_state {}, {})",
                        self.debug["execution"]["liveness_state"], self.debug["execution"]["liveness_reason"]
                    ),
                ));
            }
            let open = self.deliverable_updates();
            if !open.is_empty() && !pausing {
                return Err(fail("update-closes", format!("the worker drained every task, yet update(s) {open:?} are open")));
            }
            if !self.advance_to_next_deadline().await {
                break;
            }
            self.observe().await?;
        }
        if !self.closed() {
            return Err(fail(
                "liveness",
                format!(
                    "after every event and every task, the run is still {} (liveness_state {}, {}; pending tasks {})",
                    self.status,
                    self.debug["execution"]["liveness_state"],
                    self.debug["execution"]["liveness_reason"],
                    short(&self.debug["pending_workflow_tasks"], 400)
                ),
            ));
        }
        self.check_closed().await
    }

    /// Takes every task without moving the clock, until nothing is left.
    async fn settle(&mut self) -> Check {
        for _ in 0..120 {
            if self.bound && self.turn.is_none() {
                // A caller sends again what was refused as retryable.
                for index in 0..self.scenario.events.len() as u8 {
                    if !self.sent[index as usize] && self.refusals[index as usize] > 0 {
                        self.perform(Action::Send(index)).await?;
                        self.observe().await?;
                    }
                }
            }
            if self.turn.is_some() {
                self.perform(Action::TurnStep).await?;
                self.observe().await?;
                continue;
            }
            self.trace.push(Action::PollWorkflow);
            if self.poll_workflow().await? {
                self.observe().await?;
                continue;
            }
            self.trace.pop();
            if let Some(held) = self.activity.as_ref() {
                let rules = (self.scenario.activity)(held.task["activity_type"].as_str().unwrap_or_default());
                if rules.silent && self.history.iter().any(|event| event["event_type"] == "ActivityCancelled") {
                    // Another worker takes what comes next.
                    self.activity = None;
                    continue;
                }
                let action = if held.reserved {
                    Action::AdmitActivity
                } else if held.cancel_requested {
                    Action::AcknowledgeCancellation
                } else if rules.cancellable {
                    Action::Heartbeat
                } else {
                    Action::CompleteActivity
                };
                self.perform(action).await?;
                self.observe().await?;
                if action == Action::Heartbeat && self.activity.as_ref().is_some_and(|held| !held.cancel_requested) {
                    // Not cancelled: the attempt finishes its work.
                    self.perform(Action::CompleteActivity).await?;
                    self.observe().await?;
                }
                continue;
            }
            self.trace.push(Action::PollActivity);
            if self.poll_activity().await? {
                self.observe().await?;
                continue;
            }
            self.trace.pop();
            // A cancelled scope goes on without its child once the wait is over.
            if self.open_child().is_some() && self.child_wait().is_none() {
                self.perform(Action::EndChild(ChildEnd::Completed)).await?;
                self.observe().await?;
                continue;
            }
            return Ok(());
        }
        Err(fail("liveness", "the worker took 120 tasks without the run settling"))
    }

    /// Moves the clock to the next timer, or past the next activity deadline
    /// or lease. Returns whether anything was due.
    async fn advance_to_next_deadline(&mut self) -> bool {
        if self.next_wake().is_some() {
            self.trace.push(Action::AdvanceClock);
            let _ = self.advance_clock().await;
            return true;
        }
        let pending = self.debug["pending_activities"].as_array().cloned().unwrap_or_default();
        let deadline = pending
            .iter()
            .flat_map(|activity| {
                [
                    activity["close_deadline_at"].as_str(),
                    activity["current_attempt"]["lease_expires_at"].as_str(),
                    activity["schedule_deadline_at"].as_str(),
                ]
            })
            .flatten()
            .filter_map(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&chrono::Utc))
            .min();
        if let Some(at) = deadline {
            let seconds = ((at - self.server.now()).num_seconds() + 2).max(1);
            self.move_clock(seconds).await;
            return true;
        }
        if !pending.is_empty() {
            // An activity waiting out its retry backoff: the debug view
            // names no time for it when the run summary leaves the
            // combination unprojected (src/runtime/active_summary.rs).
            self.move_clock(300).await;
            return true;
        }
        let leased =
            self.debug["pending_workflow_tasks"].as_array().is_some_and(|tasks| tasks.iter().any(|task| task["status"] == "leased"));
        if leased {
            self.move_clock(120).await;
            return true;
        }
        false
    }

    /// A closed run: every signal a completed run received was applied,
    /// every update it accepted closed, and late retries repeat their
    /// first answers.
    async fn check_closed(&mut self) -> Check {
        if self.status == "completed" {
            let undelivered = self.undelivered_signals();
            if !undelivered.is_empty() {
                return Err(fail("signal-delivered", format!("the run completed without applying signal(s) {undelivered:?}")));
            }
            let open = self.open_updates();
            if !open.is_empty() {
                return Err(fail("update-closes", format!("the run completed with update(s) {open:?} still open")));
            }
        }
        // The worker takes every task here, so a run closed by the end of its
        // cleanup time means that a wake-up was lost. With two clocks, a step of
        // the clock can also go past that end.
        let timed_out = self.history.iter().any(|event| event["event_type"] == "WorkflowCancelled" && event["payload"]["cancellation_cleanup"]["outcome"] == "deadline_expired");
        let late = timed_out && harness::clocks_apart_ms() != 0;
        if timed_out && !late {
            return Err(fail("cleanup-runs", "the cleanup time ended although the worker took every task"));
        }
        if self.scenario.admits {
            self.check_ended_steps()?;
        }
        // What the workflow has done counts: its run is cancelled only if it
        // was given the cancellation, and otherwise says that it came too late
        // (Server #2233).
        let has = |kind: &str| self.history.iter().any(|event| event["event_type"] == kind);
        let given = has("CooperativeCancellationDelivered") || has("CancellationScopeDelivered");
        if has("CooperativeCancellationRequested") && !given && !late && !skipped("own-end-counts") {
            // An update that comes after the end is recorded behind it.
            let end = self.history.iter().find(|event| matches!(event["event_type"].as_str(),
                Some("WorkflowCompleted" | "WorkflowFailed" | "WorkflowCancelled"))).unwrap_or(&Value::Null);
            if end["event_type"] == "WorkflowCancelled" || !end["payload"]["cancellation_too_late"].is_object() {
                return Err(fail("own-end-counts", format!("a cancellation that the workflow never got decided its end: {}", short(end, 300))));
            }
        }
        let expected = self.expected_status();
        if !expected.contains(&self.status.as_str()) {
            return Err(fail("expected-outcome", format!("the run closed {}, expected one of {expected:?}", self.status)));
        }
        let receipts = std::mem::take(&mut self.receipts);
        let mut result = Ok(());
        for index in 0..receipts.len() {
            if let Err(failure) = self.retry(&receipts[index]).await {
                result = Err(fail("idempotent-retry", format!("after the run closed: {}", failure.message)));
                break;
            }
        }
        self.receipts = receipts;
        result
    }

    /// The statuses the events allow. No scenario has a cancel and a terminate.
    fn expected_status(&self) -> Vec<&'static str> {
        for (index, (status, _)) in &self.answers {
            let accepted = *status == StatusCode::OK || *status == StatusCode::ACCEPTED;
            match self.scenario.events[*index as usize] {
                // A turn leased before the request arrived may still
                // complete the run.
                Event::Cancel | Event::CancelWithin(_) if accepted => return vec!["cancelled", "completed"],
                Event::Terminate if accepted => return vec!["terminated"],
                _ => {}
            }
        }
        vec!["completed"]
    }

    /// The last exchanges and the run's state, for a failure report.
    pub(crate) fn diagnosis(&self) -> String {
        let tail: Vec<String> = self
            .history
            .iter()
            .rev()
            .take(16)
            .rev()
            .map(|event| format!("{} {}", event["sequence"], event["event_type"].as_str().unwrap_or("?")))
            .collect();
        let exchanges: Vec<String> =
            self.server.exchanges.iter().rev().take(10).rev().map(|exchange| format!("    {}", exchange.line)).collect();
        let verbose = if std::env::var_os("DW_EXPLORER_REPLAY").is_some() {
            format!("\n  debug execution: {}\n  pending activities: {}", self.debug["execution"], self.debug["pending_activities"])
        } else {
            String::new()
        };
        format!(
            "  run status: {} (clock moved {}s, now {})\n  liveness: {} ({})\n  pending workflow tasks: {}\n  history tail: {}\n  slowest exchange: {:.1}s, {}\n  last exchanges:\n{}",
            self.status,
            self.server.advanced_seconds,
            self.server.now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            self.debug["execution"]["liveness_state"],
            self.debug["execution"]["liveness_reason"],
            short(&self.debug["pending_workflow_tasks"], if std::env::var_os("DW_EXPLORER_REPLAY").is_some() { 4000 } else { 500 }),
            tail.join(", "),
            self.server.slowest.0.as_secs_f64(),
            self.server.slowest.1,
            exchanges.join("\n")
        ) + &verbose
    }
}
