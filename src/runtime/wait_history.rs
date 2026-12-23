//! A run's signal and condition waits, derived from its history as Core
//! 2.15.1 derives them (`SignalWaits::forRun`, `ConditionWaits::forRun`).
//! Every decision about open waits, pending identities and resumption reads
//! this one view, so none can disagree with another. Like Core, it reads
//! the run's wait-related history on each use: one query through the
//! `workflow_run_id` index, limited to those event types and columns. The
//! fold indexes waits by id, so it is linear in that history.
use super::{Result, backend::Backend, store::Store, transaction::Transaction};
use serde_json::{Map, Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{HashMap, HashSet};

const WAIT_EVENTS_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('SignalWaitOpened','SignalReceived','SignalApplied','SignalWaitCancelled','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','ConditionWaitCancelled','SelectionOperationCancelled','TimerScheduled','TimerFired','TimerCancelled','CooperativeCancellationDelivered') ORDER BY sequence";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SignalStatus {
    Open,
    /// A `SignalReceived` holds the wait until its signal is applied.
    Received,
    Applied,
    TimedOut,
    Cancelled,
}

/// Which signal waits a received signal already holds still take that
/// signal when the run's next message is chosen
/// (`includeReceivedProjectedSignalWait`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeldWaits {
    /// None: an open wait only.
    Excluded,
    /// Only a wait opened in a cancellation scope (Server #1882). A scope's
    /// fence keeps a received signal as its wait's outcome
    /// (`ScopedWaitCancellation`), and the signal must still be applied on
    /// its own task. When it arrived while another task was open, nothing
    /// offered it that task.
    Scoped,
    /// Every held wait.
    Included,
}

#[derive(Debug)]
pub(super) struct SignalWait {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) sequence: Option<i64>,
    pub(super) status: SignalStatus,
    /// Its opening named a cancellation scope other than the root.
    scoped: bool,
}

/// The first `SignalWaitOpened` / `ConditionWaitOpened` that named a wait's
/// id explicitly, as `recordAppliedSignalForSignalResume` and
/// `recordSatisfiedConditionWaitForSignalResume` find it.
#[derive(Debug)]
pub(super) struct Opening {
    pub(super) history_sequence: i64,
    /// Its `sequence` when that is an integer (Core's `is_int`).
    pub(super) sequence: Option<i64>,
    pub(super) payload: Value,
}

impl Opening {
    pub(super) fn all_group_root(&self) -> Option<&str> {
        let path = self.payload["parallel_group_path"].as_array()?;
        if path.iter().any(super::selections::is_selection) {
            return None;
        }
        path.first()?["parallel_group_id"].as_str()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConditionStatus {
    Open,
    Resolved,
    Cancelled,
}

#[derive(Debug)]
pub(super) struct ConditionWait {
    pub(super) id: String,
    pub(super) sequence: Option<i64>,
    status: ConditionStatus,
    /// The history sequence of its fired timeout. Over the worker protocol
    /// Core records no `ConditionWaitTimedOut`: the wait stays open with
    /// `source_status: timeout_fired`, and no signal can satisfy it.
    pub(super) fired_at: Option<i64>,
    timer_id: Option<String>,
    timeout_seconds: Option<i64>,
    key: Option<String>,
    fingerprint: Option<String>,
    occurrence: Option<String>,
    /// The opening's `deadline_policy` and original authored budget
    /// (`condition_wait_timeout_budget_seconds`), Server #269.
    policy: Option<String>,
    budget: Option<i64>,
    /// The history sequence of its opening.
    opened_at: i64,
    /// Its opening named a cancellation scope other than the root.
    scoped: bool,
    /// The history sequence of the `ConditionWaitCancelled` its scope's
    /// fence recorded while it was open.
    fenced_at: Option<i64>,
    /// The history sequence of the run's cancellation delivery that covered
    /// it while it could still be satisfied (Server #2053). The delivery is
    /// its outcome, so no `ConditionWaitCancelled` is recorded.
    delivered_at: Option<i64>,
}

impl ConditionWait {
    pub(super) fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    pub(super) fn fingerprint(&self) -> Option<&str> {
        self.fingerprint.as_deref()
    }

    pub(super) fn timer_id(&self) -> Option<&str> {
        self.timer_id.as_deref()
    }

    pub(super) fn policy(&self) -> Option<&str> {
        self.policy.as_deref()
    }

    pub(super) fn budget(&self) -> Option<i64> {
        self.budget
    }

    /// The authored timeout its opening recorded, if any.
    pub(super) fn timeout_seconds(&self) -> Option<i64> {
        self.timeout_seconds
    }

    pub(super) fn is_open(&self) -> bool {
        self.status == ConditionStatus::Open
    }

    /// `hasAdvanceableConditionWait` / `latestOpenConditionWait`.
    pub(super) fn advanceable(&self) -> bool {
        self.is_open() && self.fired_at.is_none()
    }

    pub(super) fn completed_successfully(&self) -> bool {
        self.fired_at.is_some() || self.status == ConditionStatus::Resolved
    }

    pub(super) fn occurrence(&self) -> Option<&str> {
        self.occurrence.as_deref()
    }

    /// `recordSatisfiedConditionWaitForSignalResume`: the satisfaction
    /// event's payload, from the wait, its opening's parallel group and the
    /// resuming signal task.
    pub(super) fn satisfied(&self, opening: Option<&Opening>, task: &Value) -> Value {
        let mut payload = Map::new();
        let mut put = |key: &str, value: Option<Value>| {
            if let Some(value) = value.filter(|value| !value.is_null()) {
                payload.insert(key.to_owned(), value);
            }
        };
        put("condition_wait_id", Some(json!(self.id)));
        put("condition_wait_occurrence_id", self.occurrence.clone().map(Value::from));
        put("condition_key", self.key.clone().map(Value::from));
        put("condition_definition_fingerprint", self.fingerprint.clone().map(Value::from));
        put("sequence", self.sequence.map(Value::from));
        put("timer_id", self.timer_id.clone().map(Value::from));
        put("timeout_seconds", self.timeout_seconds.map(Value::from));
        for key in ["workflow_signal_id", "signal_name", "signal_wait_id"] {
            put(key, string(&task[key]).map(Value::from));
        }
        if let Some(opening) = opening {
            payload.extend(super::activity_metadata::payload_for_path(&opening.payload));
        }
        Value::Object(payload)
    }
}

#[derive(Debug, Default)]
pub(super) struct Waits {
    signals: Vec<SignalWait>,
    signal_index: HashMap<String, usize>,
    pub(super) conditions: Vec<ConditionWait>,
    condition_index: HashMap<String, usize>,
    /// Signal openings by signal name and explicit id.
    signal_openings: HashMap<(String, String), Opening>,
    /// Condition openings by explicit id.
    condition_openings: HashMap<String, Opening>,
    /// Ids a `SignalWaitCancelled`, or a scope's `ConditionWaitCancelled`,
    /// names (`ScopedWaitCancellation::cancelled`).
    scope_cancelled: HashSet<String>,
    /// The history sequence of each signal's `SignalReceived`.
    received: HashMap<String, i64>,
}

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

/// `intValue`: an integer, or a numeric string.
/// A JSON float is not an integer (`is_int`); a numeric string is cast as
/// PHP's `(int)` casts it, so `"1.0"` and `"1e0"` read as 1.
fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str().and_then(super::php_value::int_cast))
}

/// Whether a cancelled selection's member range holds a sequence.
fn covers(selection: &Value, sequence: Option<i64>) -> bool {
    match (int(&selection["member_base_sequence"]), int(&selection["member_size"]), sequence) {
        (Some(base), Some(size), Some(sequence)) if size >= 1 => sequence >= base && sequence < base + size,
        _ => false,
    }
}

/// `ConditionWaits::waitIdForEvent`.
fn condition_id(payload: &Value) -> Option<String> {
    string(&payload["condition_wait_id"]).or_else(|| int(&payload["sequence"]).map(|sequence| format!("condition:{sequence}")))
}

fn opening(at: i64, payload: &Value) -> Opening {
    Opening { history_sequence: at, sequence: payload["sequence"].as_i64(), payload: payload.clone() }
}

impl Waits {
    /// Folds a run's wait-related history, in recorded order.
    pub(super) fn fold(events: impl IntoIterator<Item = (i64, String, Value)>) -> Self {
        let mut waits = Self::default();
        // `openWaitIdsByName`: each name's still-open signal waits in
        // opening order.
        let mut open: HashMap<String, Vec<String>> = HashMap::new();
        for (at, event, payload) in events {
            waits.signal_event(&mut open, at, &event, &payload);
            waits.condition_event(at, &event, &payload);
        }
        waits
    }

    /// `SignalWaits::consumeOpenWaitId`: the named wait, else the oldest
    /// still-open wait of the name.
    fn consume(open: &mut HashMap<String, Vec<String>>, name: &str, explicit: Option<String>) -> Option<String> {
        let list = open.entry(name.to_owned()).or_default();
        match explicit {
            Some(id) => {
                list.retain(|open| *open != id);
                Some(id)
            }
            None => (!list.is_empty()).then(|| list.remove(0)),
        }
    }

    fn signal(&self, id: &str) -> Option<&SignalWait> {
        self.signal_index.get(id).map(|index| &self.signals[*index])
    }

    fn signal_mut(&mut self, id: &str) -> Option<&mut SignalWait> {
        self.signal_index.get(id).map(|index| &mut self.signals[*index])
    }

    fn signal_event(&mut self, open: &mut HashMap<String, Vec<String>>, at: i64, event: &str, payload: &Value) {
        let name = string(&payload["signal_name"]);
        match event {
            "SignalWaitOpened" => {
                let Some(name) = name else { return };
                let explicit = string(&payload["signal_wait_id"]);
                let sequence = int(&payload["sequence"]);
                let Some(id) = explicit.clone().or_else(|| sequence.map(|sequence| format!("signal:{sequence}:{name}"))) else { return };
                if explicit.is_some() {
                    self.signal_openings.entry((name.clone(), id.clone())).or_insert_with(|| opening(at, payload));
                }
                let scoped = string(&payload["cancellation_scope_id"]).is_some_and(|scope| scope != super::cancellation_scopes::ROOT);
                let wait = SignalWait { id: id.clone(), name: name.clone(), sequence, status: SignalStatus::Open, scoped };
                match self.signal_index.get(&id) {
                    Some(index) => self.signals[*index] = wait,
                    None => {
                        self.signal_index.insert(id.clone(), self.signals.len());
                        self.signals.push(wait);
                    }
                }
                open.entry(name).or_default().push(id);
            }
            "TimerFired" | "TimerCancelled" if payload["timer_kind"] == "signal_timeout" => {
                let Some(name) = name else { return };
                let Some(id) = Self::consume(open, &name, string(&payload["signal_wait_id"])) else { return };
                if let Some(wait) = self.signal_mut(&id).filter(|wait| wait.status == SignalStatus::Open) {
                    wait.status = if event == "TimerFired" { SignalStatus::TimedOut } else { SignalStatus::Cancelled };
                }
            }
            "SignalWaitCancelled" => {
                // Core resolves a wait cancellation only by its id.
                let Some(id) = string(&payload["signal_wait_id"]) else { return };
                self.scope_cancelled.insert(id.clone());
                if let Some(wait) = self.signal_mut(&id).filter(|wait| wait.status == SignalStatus::Open) {
                    wait.status = SignalStatus::Cancelled;
                    let name = wait.name.clone();
                    Self::consume(open, &name, Some(id));
                }
            }
            "SelectionOperationCancelled" => {
                for wait in &mut self.signals {
                    if wait.status == SignalStatus::Open && covers(payload, wait.sequence) {
                        wait.status = SignalStatus::Cancelled;
                        if let Some(list) = open.get_mut(&wait.name) {
                            list.retain(|open| *open != wait.id);
                        }
                    }
                }
            }
            "SignalReceived" | "SignalApplied" => {
                if event == "SignalReceived"
                    && let Some(signal) = string(&payload["signal_id"])
                {
                    self.received.entry(signal).or_insert(at);
                }
                let Some(name) = name else { return };
                let Some(id) = Self::consume(open, &name, string(&payload["signal_wait_id"])) else { return };
                let Some(wait) = self.signal_mut(&id) else { return };
                wait.status = match (wait.status, event) {
                    (SignalStatus::Open, "SignalReceived") => SignalStatus::Received,
                    (SignalStatus::Open | SignalStatus::Received, "SignalApplied") => SignalStatus::Applied,
                    (status, _) => status,
                };
            }
            _ => {}
        }
    }

    fn condition_event(&mut self, at: i64, event: &str, payload: &Value) {
        let timer = payload["timer_kind"] == "condition_timeout";
        match event {
            "ConditionWaitOpened" => {
                let Some(id) = condition_id(payload) else { return };
                if let Some(explicit) = string(&payload["condition_wait_id"]) {
                    self.condition_openings.entry(explicit).or_insert_with(|| opening(at, payload));
                }
                let wait = Self::condition(id.clone(), payload, at);
                match self.condition_index.get(&id) {
                    Some(index) => self.conditions[*index] = wait,
                    None => {
                        self.condition_index.insert(id, self.conditions.len());
                        self.conditions.push(wait);
                    }
                }
            }
            "TimerScheduled" | "TimerFired" if timer => {
                let Some(id) = condition_id(payload) else { return };
                let wait = self.condition_or_new(id, payload, at);
                if event == "TimerFired" && wait.status == ConditionStatus::Cancelled {
                    return;
                }
                wait.fill(payload);
                if event == "TimerFired" {
                    wait.fired_at = Some(at);
                }
            }
            "ConditionWaitCancelled" => {
                let Some(id) = condition_id(payload) else { return };
                // A scope's cancellation closes the occurrence (Server #1808).
                let fenced = payload.get("cancellation_scope").is_some();
                if fenced {
                    self.scope_cancelled.insert(id.clone());
                }
                if let Some(wait) = self.condition_index.get(&id).map(|index| &mut self.conditions[*index]).filter(|wait| wait.is_open()) {
                    wait.status = ConditionStatus::Cancelled;
                    if fenced {
                        wait.fenced_at = Some(at);
                    }
                }
            }
            "ConditionWaitSatisfied" | "ConditionWaitTimedOut" => {
                let Some(id) = condition_id(payload) else { return };
                let wait = self.condition_or_new(id, payload, at);
                if wait.status != ConditionStatus::Cancelled {
                    wait.status = ConditionStatus::Resolved;
                    wait.fill(payload);
                }
            }
            "SelectionOperationCancelled" => {
                for wait in &mut self.conditions {
                    if wait.is_open() && covers(payload, wait.sequence) {
                        wait.status = ConditionStatus::Cancelled;
                    }
                }
            }
            "CooperativeCancellationDelivered" => self.cancellation_delivered(at, payload),
            _ => {}
        }
    }

    /// Server #2053: the workflow raised the run's cancellation at this
    /// boundary, so no later signal or update can satisfy the condition
    /// waits it covers. A wait that opened again after a false evaluation
    /// has a later sequence and keeps its occurrence id.
    fn cancellation_delivered(&mut self, at: i64, payload: &Value) {
        let within = |sequence: i64, base: &str, span: &str| {
            int(&payload[base]).is_some_and(|base| sequence >= base && sequence - base < int(&payload[span]).unwrap_or(1).max(1))
        };
        let covered = |wait: &ConditionWait| wait.sequence.is_some_and(|sequence| {
            within(sequence, "sequence", "sequence_span") || within(sequence, "operation_sequence", "operation_sequence_span")
        });
        let occurrences: HashSet<String> = self.conditions.iter()
            .filter(|wait| covered(wait)).filter_map(|wait| wait.occurrence.clone()).collect();
        for wait in &mut self.conditions {
            if wait.advanceable() && (covered(wait) || wait.occurrence.as_ref().is_some_and(|id| occurrences.contains(id))) {
                wait.status = ConditionStatus::Cancelled;
                wait.delivered_at = Some(at);
            }
        }
    }

    /// `ConditionWaits::openWait` / `wait`.
    fn condition(id: String, payload: &Value, at: i64) -> ConditionWait {
        ConditionWait {
            id,
            sequence: int(&payload["sequence"]),
            status: ConditionStatus::Open,
            fired_at: None,
            timer_id: string(&payload["timer_id"]),
            timeout_seconds: int(&payload["timeout_seconds"]).or_else(|| int(&payload["delay_seconds"])),
            key: string(&payload["condition_key"]),
            fingerprint: string(&payload["condition_definition_fingerprint"]),
            occurrence: string(&payload["condition_wait_occurrence_id"]),
            policy: string(&payload["deadline_policy"]),
            budget: int(&payload["condition_wait_timeout_budget_seconds"]),
            opened_at: at,
            scoped: string(&payload["cancellation_scope_id"]).is_some_and(|scope| scope != super::cancellation_scopes::ROOT),
            fenced_at: None,
            delivered_at: None,
        }
    }

    fn condition_or_new(&mut self, id: String, payload: &Value, at: i64) -> &mut ConditionWait {
        let index = match self.condition_index.get(&id) {
            Some(index) => *index,
            None => {
                self.condition_index.insert(id.clone(), self.conditions.len());
                self.conditions.push(Self::condition(id, payload, at));
                self.conditions.len() - 1
            }
        };
        &mut self.conditions[index]
    }

    /// `advanceableSignalWaitsById`: whether a signal wait of this name
    /// under this id can take a signal; one a received signal holds counts
    /// as `held` says.
    pub(super) fn signal_advanceable(&self, name: &str, id: &str, held: HeldWaits) -> bool {
        self.signal(id).is_some_and(|wait| {
            wait.name == name
                && match wait.status {
                    SignalStatus::Open => true,
                    SignalStatus::Received => match held {
                        HeldWaits::Excluded => false,
                        HeldWaits::Scoped => wait.scoped,
                        HeldWaits::Included => true,
                    },
                    _ => false,
                }
        })
    }

    /// `SignalWaits::openWaitIdForName`: the latest wait of the name still
    /// open (not held by a received signal).
    pub(super) fn latest_open_signal(&self, name: &str) -> Option<&SignalWait> {
        self.signals.iter().enumerate()
            .filter(|(_, wait)| wait.status == SignalStatus::Open && wait.name == name)
            .max_by_key(|(index, wait)| (wait.sequence.unwrap_or(i64::MIN), *index))
            .map(|(_, wait)| wait)
    }

    /// The `SignalWaitOpened` that named this id for this signal name
    /// (`recordAppliedSignalForSignalResume`'s `$opened`), whatever has
    /// happened to that wait since.
    pub(super) fn signal_opening(&self, name: &str, id: &str) -> Option<&Opening> {
        self.signal_openings.get(&(name.to_owned(), id.to_owned()))
    }

    /// The first `ConditionWaitOpened` naming this id.
    pub(super) fn condition_opening(&self, id: &str) -> Option<&Opening> {
        self.condition_openings.get(id)
    }

    /// `pendingSignalWaitIdForOpenSignalWait`: whether a wait of this name
    /// was already opened under this id.
    pub(super) fn taken(&self, name: &str, id: &str) -> bool {
        self.signal_opening(name, id).is_some()
    }

    pub(super) fn scope_cancelled(&self, id: &str) -> bool {
        self.scope_cancelled.contains(id)
    }

    /// Whether a signal wait the run has had carries this id.
    pub(super) fn knows(&self, id: &str) -> bool {
        self.signal_index.contains_key(id)
    }

    pub(super) fn received_at(&self, signal: &str) -> Option<i64> {
        self.received.get(signal).copied()
    }

    /// `hasAdvanceableConditionWait`.
    pub(super) fn advanceable_condition(&self) -> bool {
        self.conditions.iter().any(ConditionWait::advanceable)
    }

    /// An ordered condition can still consume a signal received before its
    /// timer, even after the timer has fired. Later signals use normal routing.
    pub(super) fn ordered_condition_can_consume(&self, signal_id: &str) -> bool {
        let Some(receipt) = self.received_at(signal_id) else { return false; };
        self.conditions.iter().any(|wait| {
            wait.is_open() && wait.fired_at.is_none_or(|fire| receipt < fire)
                && self.condition_opening(&wait.id).is_some_and(|opening| {
                    super::condition_inputs::uses_condition_input_order(&opening.payload)
                })
        })
    }

    /// Server #1895: a condition wait opened in a cancellation scope could
    /// take this signal when it was received (open, its timeout unfired),
    /// and the scope's fence then cancelled it while the signal stayed
    /// received. The signal arrived while another workflow task was open,
    /// so it had no task of its own, and the scope-request task took the
    /// next turn. The workflow's replay may have run its handler there, so
    /// the signal keeps the turn that wait gave it: it still advances the
    /// run, and a close waits for it, as one a recorded contract declares.
    /// A signal received after the fence is buffered as usual. A run's
    /// cancellation delivered at the wait closes it the same way.
    pub(super) fn fenced_condition_input(&self, signal_id: &str) -> bool {
        let Some(receipt) = self.received_at(signal_id) else { return false };
        self.conditions.iter().any(|wait| {
            wait.opened_at < receipt
                && wait.fenced_at.filter(|_| wait.scoped).or(wait.delivered_at).is_some_and(|fenced| receipt < fenced)
                && wait.fired_at.is_none_or(|fired| receipt < fired)
        })
    }

    /// Whether the run's cancellation was delivered at a condition wait that
    /// this signal could otherwise have satisfied. An earlier Server gave
    /// such a signal a task even after the delivery.
    pub(super) fn delivered_condition_input(&self, signal_id: &str) -> bool {
        self.received_at(signal_id).is_some_and(|receipt| {
            self.conditions.iter().any(|wait| wait.delivered_at.is_some() && wait.opened_at < receipt)
        })
    }

    /// `latestOpenConditionWait`: the open condition wait with the highest
    /// sequence whose timeout has not fired.
    pub(super) fn latest_open_condition(&self) -> Option<&ConditionWait> {
        self.conditions.iter().enumerate()
            .filter(|(_, wait)| wait.advanceable())
            .max_by_key(|(index, wait)| (wait.sequence.unwrap_or(0), *index))
            .map(|(_, wait)| wait)
    }

    /// The open waits that an input could end in place of a timer: the
    /// timer's own wait and the ones in its selection. An ordered condition
    /// decides over its inputs by itself.
    pub(super) fn takers(&self, signal: Option<&str>, condition: Option<&str>, selection: Option<&str>) -> Takers<'_> {
        let selected = |opening: Option<&Opening>| selection.is_some() && opening
            .and_then(|opening| super::selections::selection(&opening.payload))
            .and_then(|entry| entry["parallel_group_id"].as_str()) == selection;
        Takers {
            condition: self.conditions.iter().any(|wait| {
                let opening = self.condition_opening(&wait.id);
                wait.advanceable() && (condition == Some(wait.id.as_str()) || selected(opening))
                    && !opening.is_some_and(|opening| super::condition_inputs::uses_condition_input_order(&opening.payload))
            }),
            signals: self.signals.iter().filter(|wait| {
                matches!(wait.status, SignalStatus::Open | SignalStatus::Received)
                    && (signal == Some(wait.id.as_str()) || selected(self.signal_opening(&wait.name, &wait.id)))
            }).collect(),
        }
    }

    /// The one rule for which open condition wait an input can end. Where the
    /// wait stands, alone, in a race, in a group or in a cancellation scope,
    /// and which waits opened after it, make no difference (Server #2153,
    /// #2133, #2141, #2158). Its fold already closed a wait that a
    /// cancellation, its scope or an earlier input ended.
    pub(super) fn ended_by(&self, wait_id: &str, input: &ConditionInput) -> Option<(&ConditionWait, &Opening)> {
        let wait = self.conditions.iter().find(|wait| wait.id == wait_id && wait.advanceable())?;
        let opening = self.condition_opening(wait_id)?;
        input.reached(opening.history_sequence).then_some((wait, opening))
    }

    /// Whether the run holds any open signal or condition wait.
    pub(super) fn any_current(&self) -> bool {
        self.signals.iter().any(|wait| matches!(wait.status, SignalStatus::Open | SignalStatus::Received))
            || self.conditions.iter().any(ConditionWait::is_open)
    }
}

/// A signal or update that a worker names as what made a condition true.
pub(super) struct ConditionInput {
    pub(super) command_id: Option<String>,
    pub(super) update: bool,
    /// The history sequence of its application.
    pub(super) applied: Option<i64>,
}

impl ConditionInput {
    /// Whether the workflow evaluated a wait opened at `opened` with this
    /// input. Only an update records in history that it wasn't applied. A
    /// signal that no worker declares never has an application there.
    fn reached(&self, opened: i64) -> bool {
        self.applied.map_or(!self.update, |applied| applied > opened)
    }
}

/// Which inputs can still end a timer's wait ([`Waits::takers`]).
pub(super) struct Takers<'a> {
    /// A condition takes every signal and update.
    pub(super) condition: bool,
    signals: Vec<&'a SignalWait>,
}

impl Takers<'_> {
    /// A signal wait takes the signal that holds it, or one that arrived
    /// before the wait opened.
    pub(super) fn signal(&self, name: &str, wait_id: Option<&str>) -> bool {
        self.condition || self.signals.iter().any(|wait| {
            wait_id == Some(wait.id.as_str())
                || wait.name == name && wait_id.is_some_and(|id| id.starts_with("signal-command:"))
        })
    }
}

impl ConditionWait {
    /// The timeout timer's and later events' fields, where the wait has none.
    fn fill(&mut self, payload: &Value) {
        self.sequence = self.sequence.or_else(|| int(&payload["sequence"]));
        self.key = self.key.take().or_else(|| string(&payload["condition_key"]));
        self.fingerprint = self.fingerprint.take().or_else(|| string(&payload["condition_definition_fingerprint"]));
        self.occurrence = self.occurrence.take().or_else(|| string(&payload["condition_wait_occurrence_id"]));
        self.timeout_seconds = self.timeout_seconds.or_else(|| int(&payload["delay_seconds"]));
        if let Some(timer) = string(&payload["timer_id"]) {
            self.timer_id = Some(timer);
        }
    }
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
    /// The run's waits, derived from its history.
    pub(super) async fn waits(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Waits> {
        let rows = Self::query(WAIT_EVENTS_SQL).bind(run_id).fetch_all(&mut **tx).await?;
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            events.push((
                DB::number(&row, "sequence")?,
                DB::string(&row, "event_type")?,
                DB::optional_document_row(&row, "payload")?.unwrap_or(Value::Null),
            ));
        }
        Ok(Waits::fold(events))
    }

    /// Prove that repeated group members refer to live waits at their
    /// original authored positions before the completion consumes a signal.
    pub(super) async fn checked_grouped_condition_repeats(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        commands: &[Value],
        partial_occurrences: &std::collections::BTreeSet<String>,
    ) -> Result<std::collections::BTreeSet<String>> {
        let grouped = || commands.iter().filter(|command| {
            command["type"] == "open_condition_wait" && command.get("parallel_group_path").is_some()
        });
        let mut repeats = std::collections::BTreeSet::new();
        if grouped().next().is_none() {
            return Ok(repeats);
        }
        let waits = Self::waits(tx, run_id).await?;
        for command in grouped() {
            let Some(occurrence) = command["condition_wait_occurrence_id"].as_str() else { continue };
            let Some(wait) = waits.conditions.iter().rev().find(|wait| wait.occurrence() == Some(occurrence)) else {
                continue;
            };
            let opening = waits.condition_opening(&wait.id).ok_or_else(super::all_groups::invalid)?;
            let group = super::selections::metadata(command, "condition")?;
            let recorded_group = super::selections::metadata(&opening.payload, "condition")?;
            let key = |name: &str| command[name].as_str().map(str::trim).filter(|value| !value.is_empty());
            if !wait.advanceable()
                || recorded_group != group
                || wait.key() != key("condition_key")
                || wait.fingerprint() != key("condition_definition_fingerprint")
                || (wait.policy().is_none() && wait.timeout_seconds() != command["timeout_seconds"].as_i64())
                || !repeats.insert(occurrence.to_owned())
            {
                return Err(super::all_groups::invalid());
            }
        }
        if !partial_occurrences.is_subset(&repeats) {
            return Err(super::all_groups::invalid());
        }
        Ok(repeats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(events: &[(&str, Value)]) -> Waits {
        Waits::fold(events.iter().enumerate().map(|(index, (event, payload))| (index as i64 + 1, (*event).to_owned(), payload.clone())))
    }

    fn status(waits: &Waits, id: &str) -> SignalStatus {
        waits.signals.iter().find(|wait| wait.id == id).unwrap().status
    }

    #[test]
    fn waits_recorded_without_ids_take_core_s_derived_ids() {
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","sequence":1})),
            ("ConditionWaitOpened", json!({"sequence":2})),
        ]);
        assert_eq!(waits.signals[0].id, "signal:1:go");
        assert_eq!(waits.conditions[0].id, "condition:2");
        assert!(!waits.taken("go", "signal:1:go"), "only an explicit id is taken");
    }

    // `consumeOpenWaitId`: an id-less receipt holds the oldest open wait of
    // its name; an id-less application then takes the next open one, as
    // Core's fold does, and the held wait stays held.
    #[test]
    fn id_less_receipt_and_application_consume_open_waits_in_order() {
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"a","sequence":1})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"b","sequence":2})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"s1"})),
            ("SignalApplied", json!({"signal_name":"go","signal_id":"s1"})),
        ]);
        assert_eq!((status(&waits, "a"), status(&waits, "b")), (SignalStatus::Received, SignalStatus::Applied));
        // With no other open wait, the id-less application consumes none.
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"a","sequence":1})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"s1"})),
            ("SignalApplied", json!({"signal_name":"go","signal_id":"s1"})),
        ]);
        assert_eq!(status(&waits, "a"), SignalStatus::Received);
        // An application naming the held wait applies it.
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"a","sequence":1})),
            ("SignalReceived", json!({"signal_name":"go","signal_wait_id":"a"})),
            ("SignalApplied", json!({"signal_name":"go","signal_wait_id":"a"})),
        ]);
        assert_eq!(status(&waits, "a"), SignalStatus::Applied);
    }

    #[test]
    fn cancellations_close_only_waits_still_open() {
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"a","signal_wait_id":"a","sequence":1})),
            ("SignalWaitOpened", json!({"signal_name":"b","signal_wait_id":"b","sequence":2})),
            ("SignalReceived", json!({"signal_name":"a","signal_wait_id":"a"})),
            ("SelectionOperationCancelled", json!({"member_base_sequence":1,"member_size":3})),
            ("SignalWaitOpened", json!({"signal_name":"c","signal_wait_id":"c","sequence":3})),
            ("SignalWaitCancelled", json!({"signal_name":"c"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"k","sequence":4})),
            ("ConditionWaitCancelled", json!({"sequence":4})),
        ]);
        assert_eq!(status(&waits, "a"), SignalStatus::Received, "a received wait is not cancelled");
        assert_eq!(status(&waits, "b"), SignalStatus::Cancelled);
        assert_eq!(status(&waits, "c"), SignalStatus::Open, "opened after the selection; an id-less wait cancellation names none");
        assert!(waits.conditions[0].is_open(), "`condition:4` names no wait opened as `k`");
        let waits = fold(&[
            ("ConditionWaitOpened", json!({"sequence":4})),
            ("ConditionWaitCancelled", json!({"sequence":4})),
            ("ConditionWaitOpened", json!({"sequence":5})),
            ("ConditionWaitTimedOut", json!({"sequence":5})),
        ]);
        assert!(waits.conditions.iter().all(|wait| !wait.is_open()), "id-less closings resolve `condition:{{sequence}}`");
    }

    #[test]
    fn a_wait_that_took_a_buffered_identity_is_open_as_in_core() {
        let waits = fold(&[
            ("SignalReceived", json!({"signal_name":"dup","signal_wait_id":"signal-command:x","signal_id":"s"})),
            ("SignalWaitOpened", json!({"signal_name":"dup","signal_wait_id":"signal-command:x","sequence":1})),
        ]);
        assert_eq!(status(&waits, "signal-command:x"), SignalStatus::Open);
        assert!(waits.taken("dup", "signal-command:x"));
        assert_eq!(waits.received_at("s"), Some(1));
    }

    #[test]
    fn a_fired_condition_timeout_leaves_its_wait_open_but_unable_to_advance() {
        let waits = fold(&[
            ("ConditionWaitOpened", json!({"condition_wait_id":"early","sequence":1,"timeout_seconds":600})),
            ("TimerScheduled", json!({"timer_kind":"condition_timeout","condition_wait_id":"early","timer_id":"t1","sequence":1,"delay_seconds":600})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"late","sequence":2,"timeout_seconds":1})),
            ("TimerScheduled", json!({"timer_kind":"condition_timeout","condition_wait_id":"late","timer_id":"t2","sequence":2,"delay_seconds":1})),
            ("TimerFired", json!({"timer_kind":"condition_timeout","condition_wait_id":"late","timer_id":"t2","sequence":2})),
        ]);
        assert!(waits.conditions[1].is_open() && !waits.conditions[1].advanceable());
        assert_eq!(waits.conditions[1].fired_at, Some(5));
        let latest = waits.latest_open_condition().unwrap();
        assert_eq!(latest.id, "early");
        let task = json!({"workflow_signal_id":"s","signal_name":"x","signal_wait_id":"signal-command:c","open_wait_id":"o"});
        assert_eq!(latest.satisfied(waits.condition_opening(&latest.id), &task), json!({"condition_wait_id":"early","sequence":1,"timer_id":"t1","timeout_seconds":600,
            "workflow_signal_id":"s","signal_name":"x","signal_wait_id":"signal-command:c"}));
    }

    #[test]
    fn satisfaction_carries_the_opening_s_parallel_group_and_no_opening_only_fields() {
        let member = json!({"parallel_group_id":"g","parallel_group_kind":"selection","parallel_group_mode":"select",
            "parallel_group_base_sequence":1,"parallel_group_size":2,"parallel_group_index":0,"selection_member_key":"k"});
        let mut opened = member.clone();
        opened["condition_wait_id"] = json!("w");
        opened["sequence"] = json!(1);
        opened["task"] = json!({"id":"opening-task"});
        opened["parallel_group_path"] = json!([member]);
        let waits = fold(&[("ConditionWaitOpened", opened)]);
        let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w"), &json!({}));
        let mut expected = member.clone();
        expected["condition_wait_id"] = json!("w");
        expected["sequence"] = json!(1);
        expected["parallel_group_path"] = json!([member]);
        assert_eq!(satisfied, expected);
    }

    // Core's `singleMetadataFromPayload`: an all-mode group drops its mode,
    // a kind missing from the payload comes from the group id's prefix, and
    // an entry with an invalid size or selection key is no group at all.
    #[test]
    fn satisfaction_metadata_follows_core_s_normalization() {
        let all = json!({"parallel_group_id":"parallel-timers:1:2","parallel_group_mode":"all",
            "parallel_group_base_sequence":1,"parallel_group_size":2,"parallel_group_index":0});
        let mut opened = all.clone();
        opened["condition_wait_id"] = json!("w");
        opened["sequence"] = json!(1);
        let waits = fold(&[("ConditionWaitOpened", opened)]);
        let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w"), &json!({}));
        let entry = json!({"parallel_group_id":"parallel-timers:1:2","parallel_group_kind":"timer",
            "parallel_group_base_sequence":1,"parallel_group_size":2,"parallel_group_index":0});
        let mut expected = entry.clone();
        expected["condition_wait_id"] = json!("w");
        expected["sequence"] = json!(1);
        expected["parallel_group_path"] = json!([entry]);
        assert_eq!(satisfied, expected);
        for invalid in [json!({"parallel_group_size":0}), json!({"parallel_group_mode":"select","selection_member_key":""})] {
            let mut opened = all.clone();
            opened.as_object_mut().unwrap().extend(invalid.as_object().unwrap().clone());
            opened["condition_wait_id"] = json!("w");
            let waits = fold(&[("ConditionWaitOpened", opened)]);
            let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w"), &json!({}));
            assert!(satisfied.get("parallel_group_id").is_none(), "{satisfied}");
        }
    }

    // `SignalWaits::intValue` and `ConditionWaits::intValue`: an integer, or
    // any `is_numeric` string cast to one; a float or other text is none.
    #[test]
    fn int_values_follow_php_numeric_strings() {
        for (value, expected) in [
            (json!(3), Some(3)), (json!("3"), Some(3)), (json!(" 3 "), Some(3)), (json!("+3"), Some(3)),
            (json!("1.0"), Some(1)), (json!("1e0"), Some(1)), (json!("2.9"), Some(2)), (json!("-1.5"), Some(-1)),
            (json!(1.0), None), (json!("1x"), None), (json!("0x1A"), None), (json!(""), None), (json!(null), None),
            (json!(true), None), (json!("1e30"), Some(i64::MAX)), (json!("9200000000000000000.0"), Some(9_200_000_000_000_000_000)),
        ] {
            assert_eq!(int(&value), expected, "{value}");
        }
    }

    // The opening Core reads is the first one naming the wait's id, and its
    // sequence counts only as an integer (`is_int`). A timer creates a
    // condition wait but is no opening.
    #[test]
    fn openings_are_the_first_explicit_ones_with_integer_sequences() {
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"a","sequence":"1"})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"a","sequence":2})),
            ("TimerScheduled", json!({"timer_kind":"condition_timeout","condition_wait_id":"k","sequence":3,"parallel_group_id":"parallel-timers:3:1",
                "parallel_group_base_sequence":3,"parallel_group_size":1,"parallel_group_index":0})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"c","sequence":4,"condition_key":"first"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"c","sequence":5,"condition_key":"second"})),
        ]);
        let opening = waits.signal_opening("go", "a").unwrap();
        assert_eq!(opening.sequence, None, "a numeric string is not an integer sequence");
        assert_eq!(waits.signal("a").unwrap().sequence, Some(2), "the fold keeps the latest opening's state");
        assert!(waits.condition_opening("k").is_none());
        assert_eq!(waits.condition_opening("c").unwrap().payload["condition_key"], "first");
    }

    // Server #1882: a held wait takes its signal as `held` says. `Scoped`
    // counts one opened in a cancellation scope, never one in the root or
    // without a scope, and never a wait that is no longer open or held.
    #[test]
    fn held_waits_count_by_scope() {
        let waits = fold(&[
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"plain","sequence":1})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"root","sequence":2,"cancellation_scope_id":"root"})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"scoped","sequence":3,"cancellation_scope_id":"scope-1"})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"cancelled","sequence":4,"cancellation_scope_id":"scope-1"})),
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"open","sequence":5,"cancellation_scope_id":"scope-1"})),
            ("SignalReceived", json!({"signal_name":"go","signal_wait_id":"plain"})),
            ("SignalReceived", json!({"signal_name":"go","signal_wait_id":"root"})),
            ("SignalReceived", json!({"signal_name":"go","signal_wait_id":"scoped"})),
            ("SignalWaitCancelled", json!({"signal_name":"go","signal_wait_id":"cancelled"})),
        ]);
        let advanceable = |id: &str, held| waits.signal_advanceable("go", id, held);
        for (id, excluded, scoped, included) in [
            ("plain", false, false, true),
            ("root", false, false, true),
            ("scoped", false, true, true),
            ("cancelled", false, false, false),
            ("open", true, true, true),
        ] {
            assert_eq!((advanceable(id, HeldWaits::Excluded), advanceable(id, HeldWaits::Scoped), advanceable(id, HeldWaits::Included)),
                (excluded, scoped, included), "{id}");
        }
        assert!(!waits.signal_advanceable("other", "scoped", HeldWaits::Included), "a wait takes only its own name");
    }

    // Server #1895: a signal received while a scoped condition wait was
    // open keeps that turn once the scope's fence cancels the wait. Not one
    // received before the wait opened or after the fence, nor one an
    // unscoped wait, a root-scoped wait or a cancellation without a scope
    // block could take.
    #[test]
    fn a_fenced_condition_keeps_the_turn_of_a_signal_received_while_it_was_open() {
        let fence = json!({"schema": "durable-workflow.scoped-wait-cancellation/v1"});
        let waits = fold(&[
            ("SignalReceived", json!({"signal_name":"go","signal_id":"early"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope_id":"scope-1"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"root","sequence":2,"cancellation_scope_id":"root"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"plain","sequence":3})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"during"})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope":fence})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"root","sequence":2,"cancellation_scope":fence})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"plain","sequence":3})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"late"})),
        ]);
        assert!(waits.fenced_condition_input("during"));
        for signal in ["early", "late", "unknown"] {
            assert!(!waits.fenced_condition_input(signal), "{signal}");
        }
        let unscoped = fold(&[
            ("ConditionWaitOpened", json!({"condition_wait_id":"root","sequence":1,"cancellation_scope_id":"root"})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"plain","sequence":2})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"group","sequence":3,"cancellation_scope_id":"scope-1"})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"during"})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"root","sequence":1,"cancellation_scope":fence})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"plain","sequence":2,"cancellation_scope":fence})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"group","sequence":3})),
        ]);
        assert!(!unscoped.fenced_condition_input("during"));
        // A wait the signal satisfied before the fence was not fenced while
        // open, and one whose timeout fired first could not take the signal.
        let resolved = fold(&[
            ("ConditionWaitOpened", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope_id":"scope-1"})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"during"})),
            ("ConditionWaitSatisfied", json!({"condition_wait_id":"scoped","sequence":1})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope":fence})),
        ]);
        assert!(!resolved.fenced_condition_input("during"));
        let fired = fold(&[
            ("ConditionWaitOpened", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope_id":"scope-1"})),
            ("TimerFired", json!({"condition_wait_id":"scoped","sequence":1,"timer_kind":"condition_timeout"})),
            ("SignalReceived", json!({"signal_name":"go","signal_id":"after"})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"scoped","sequence":1,"cancellation_scope":fence})),
        ]);
        assert!(!fired.fenced_condition_input("after"));
    }

    // Server #2053: a run's cancellation delivery closes the condition waits
    // in its sequence range and its operation range, with their later
    // openings, and leaves every other wait as it was.
    #[test]
    fn a_delivery_closes_the_condition_waits_it_covers() {
        let opened = |id: &str, sequence: i64, occurrence: &str| ("ConditionWaitOpened",
            json!({"condition_wait_id":id,"sequence":sequence,"condition_wait_occurrence_id":occurrence}));
        let received = |signal: &str| ("SignalReceived", json!({"signal_id":signal,"signal_name":"go"}));
        let open = |delivery: Value| {
            let waits = fold(&[
                received("early"),
                opened("a", 1, "a"), opened("b", 2, "b"), opened("c", 3, "c"),
                ("ConditionWaitSatisfied", json!({"condition_wait_id":"b","sequence":2})),
                opened("b2", 4, "b"),
                ("TimerFired", json!({"condition_wait_id":"c","sequence":3,"timer_kind":"condition_timeout"})),
                received("during"),
                ("CooperativeCancellationDelivered", delivery),
                received("late"),
                // An earlier Server recorded this after the delivery.
                ("ConditionWaitSatisfied", json!({"condition_wait_id":"a","sequence":1})),
            ]);
            let open: Vec<_> = waits.conditions.iter().filter(|wait| wait.is_open()).map(|wait| wait.id.clone()).collect();
            let inputs = ["early", "during", "late"].map(|signal| (waits.fenced_condition_input(signal), waits.delivered_condition_input(signal)));
            (open.join(","), inputs)
        };
        let kept = [(false, false), (true, true), (false, true)];
        assert_eq!(open(json!({"sequence":1})), ("c,b2".into(), kept));
        assert_eq!(open(json!({"sequence":2})), ("c".into(), kept));
        assert_eq!(open(json!({"sequence":1,"sequence_span":3})), ("c".into(), kept));
        assert_eq!(open(json!({"sequence":5,"operation_sequence":1,"operation_sequence_span":2})), ("c".into(), kept));
        assert_eq!(open(json!({"sequence":5,"operation_sequence":2})), ("c".into(), kept));
        assert_eq!(open(json!({"sequence":5})), ("c,b2".into(), [(false, false); 3]));
    }
}
