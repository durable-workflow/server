//! A run's signal and condition waits, derived from its history as Core
//! 2.15.1 derives them (`SignalWaits::forRun`, `ConditionWaits::forRun`).
//! Every decision about open waits, pending identities and resumption reads
//! this one view, so none can disagree with another. It reads the run's
//! wait-related history: one query through the `workflow_run_id` index,
//! limited to those event types and columns. The transaction keeps what it has
//! read, and each further use reads only the events recorded since. So a
//! completion that opens and ends n waits stays linear in n.
use super::claims::order_of_claims;
use super::{Result, backend::Backend, store::Store, transaction::Transaction};
use serde_json::{Map, Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::HashMap;
use std::sync::Arc;

const WAIT_EVENTS_SQL: &str = "SELECT sequence,event_type,payload FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>$2 AND event_type IN ('SignalWaitOpened','SignalReceived','SignalApplied','SignalRejected','SignalWaitCancelled','ConditionWaitOpened','ConditionWaitSatisfied','ConditionWaitTimedOut','ConditionWaitCancelled','SelectionResolved','SelectionOperationCancelled','TimerScheduled','TimerFired','TimerCancelled','CooperativeCancellationRequested','CooperativeCancellationDelivered','CancellationScopeRequested','CancellationScopeDelivered') ORDER BY sequence";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SignalStatus {
    Open,
    /// A `SignalReceived` holds the wait until its signal is applied.
    Received,
    Applied,
    TimedOut,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct SignalWait {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) sequence: Option<i64>,
    pub(super) status: SignalStatus,
    /// Another member won its race. The workflow can still wait for it, but a
    /// newer wait of its name goes first.
    pub(super) lost: bool,
    scope: String,
    /// Where its cancellation was requested, until it is delivered. No worker
    /// has finished a task that knew of the request, so the workflow will leave
    /// the wait with the cancellation and it takes no signal.
    leaving: Option<i64>,
}

impl SignalWait {
    /// No signal has been applied to it, and nothing has ended it.
    fn waits(&self) -> bool {
        matches!(self.status, SignalStatus::Open | SignalStatus::Received)
    }

    /// Whether it can still take a signal.
    fn takes(&self) -> bool {
        self.waits() && self.leaving.is_none()
    }

    /// It ended without a signal. One that reserved it goes to the next wait.
    fn end(&mut self, status: SignalStatus) {
        if self.waits() {
            self.status = status;
        }
    }
}

/// The first `SignalWaitOpened` / `ConditionWaitOpened` that named a wait's
/// id explicitly.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Opening {
    pub(super) payload: Value,
}

/// How a condition wait ended. The first end that history records counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Satisfied,
    TimedOut,
    /// Another member won its race, or its scope or group was cancelled.
    Cancelled,
    /// Its cancellation scope's fence, or the delivery of the run's
    /// cancellation, ended it.
    Fenced,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ConditionWait {
    pub(super) id: String,
    pub(super) sequence: Option<i64>,
    /// How it ended, and the history sequence of that event.
    end: Option<(End, i64)>,
    pub(super) timer_id: Option<String>,
    timeout_seconds: Option<i64>,
    key: Option<String>,
    fingerprint: Option<String>,
}

impl ConditionWait {
    pub(super) fn is_open(&self) -> bool {
        self.end.is_none()
    }

    /// Its condition came true or its time limit passed.
    pub(super) fn completed(&self) -> bool {
        matches!(self.end, Some((End::Satisfied | End::TimedOut, _)))
    }

    fn end(&mut self, end: End, at: i64) {
        self.end.get_or_insert((end, at));
    }

    /// The payload of its `ConditionWaitSatisfied`.
    pub(super) fn satisfied(&self, opening: &Opening) -> Value {
        let mut payload = Map::new();
        for (key, value) in [
            ("condition_wait_id", Some(json!(self.id))),
            ("condition_key", self.key.clone().map(Value::from)),
            ("condition_definition_fingerprint", self.fingerprint.clone().map(Value::from)),
            ("sequence", self.sequence.map(Value::from)),
            ("timer_id", self.timer_id.clone().map(Value::from)),
            ("timeout_seconds", self.timeout_seconds.map(Value::from)),
        ] {
            if let Some(value) = value {
                payload.insert(key.to_owned(), value);
            }
        }
        payload.extend(super::activity_metadata::payload_for_path(&opening.payload));
        Value::Object(payload)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Waits {
    /// The last event read.
    read_to: i64,
    /// `openWaitIdsByName`: each name's still-open signal waits in opening
    /// order.
    open: HashMap<String, Vec<String>>,
    signals: Vec<SignalWait>,
    signal_index: HashMap<String, usize>,
    pub(super) conditions: Vec<ConditionWait>,
    condition_index: HashMap<String, usize>,
    /// Signal openings by signal name and explicit id.
    signal_openings: HashMap<(String, String), Opening>,
    /// Condition openings by explicit id.
    condition_openings: HashMap<String, Opening>,
    /// The scopes whose cancellation is requested and not delivered yet, and
    /// where; `root` for the run.
    requested: HashMap<String, i64>,
    /// The wait that each signal not applied yet reserved.
    reserved: HashMap<String, String>,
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

/// Whether the run's cancellation was delivered at a boundary that holds this
/// step.
fn delivered_at(delivery: &Value, sequence: i64) -> bool {
    delivery["awaited"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| int(item) == Some(sequence)))
        || [("sequence", "sequence_span"), ("operation_sequence", "operation_sequence_span")]
            .into_iter()
            .any(|(base, span)| {
                int(&delivery[base]).is_some_and(|base| {
                    sequence >= base && sequence - base < int(&delivery[span]).unwrap_or(1).max(1)
                })
            })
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

/// The scope in which a wait opened.
fn scope_of(opening: &Value) -> &str {
    opening["cancellation_scope_id"].as_str().unwrap_or("root")
}

fn opening(payload: &Value) -> Opening {
    Opening { payload: payload.clone() }
}

impl Waits {
    /// Folds a run's further wait-related history, in recorded order.
    fn read(&mut self, events: Vec<(i64, String, Value)>) {
        // One that takes back events read before makes the transaction forget them.
        let withdrawn = super::withdrawn_events::withdrawn(events.iter().map(|(_, event, payload)| (event.as_str(), payload)));
        let mut open = std::mem::take(&mut self.open);
        for (at, event, payload) in events {
            self.read_to = at;
            if !withdrawn.contains(&at) {
                self.signal_event(&mut open, at, &event, &payload);
                self.condition_event(at, &event, &payload);
            }
        }
        self.open = open;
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
                    self.signal_openings.entry((name.clone(), id.clone())).or_insert_with(|| opening(payload));
                }
                let wait = SignalWait { id: id.clone(), name: name.clone(), sequence, status: SignalStatus::Open, lost: false,
                    scope: scope_of(payload).to_owned(),
                    leaving: self.requested.get(scope_of(payload)).copied() };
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
                if let Some(wait) = self.signal_mut(&id) {
                    if event == "TimerFired" {
                        wait.end(SignalStatus::TimedOut);
                    } else if wait.status == SignalStatus::Open {
                        wait.status = SignalStatus::Cancelled;
                    }
                }
            }
            "SignalWaitCancelled" => {
                // Core resolves a wait cancellation only by its id.
                let Some(id) = string(&payload["signal_wait_id"]) else { return };
                if let Some(wait) = self.signal_mut(&id) {
                    wait.end(SignalStatus::Cancelled);
                    let name = wait.name.clone();
                    Self::consume(open, &name, Some(id));
                }
            }
            "SelectionResolved" => {
                for wait in &mut self.signals {
                    let opening = self.signal_openings.get(&(wait.name.clone(), wait.id.clone()));
                    wait.lost |= opening.and_then(|opening| super::selections::selection(&opening.payload))
                        .is_some_and(|entry| entry["parallel_group_id"] == payload["selection_group_id"]);
                }
            }
            "CooperativeCancellationRequested" | "CancellationScopeRequested" => {
                let scope = payload["scope_id"].as_str().unwrap_or("root");
                self.requested.insert(scope.to_owned(), at);
                self.leave(scope, Some(at));
            }
            // What ends a wait without its signal: the cancellation of its
            // selection, of the run or of its scope.
            "SelectionOperationCancelled" | "CooperativeCancellationDelivered" | "CancellationScopeDelivered" => {
                let scope = payload["scope_id"].as_str().unwrap_or("root");
                for wait in &mut self.signals {
                    let ended = if event == "SelectionOperationCancelled" {
                        covers(payload, wait.sequence)
                    } else {
                        wait.sequence.is_some_and(|sequence| delivered_at(payload, sequence)) || scope != "root" && wait.scope == scope
                    };
                    if ended && wait.waits() {
                        wait.end(SignalStatus::Cancelled);
                        if let Some(list) = open.get_mut(&wait.name) {
                            list.retain(|open| *open != wait.id);
                        }
                    }
                }
                if event != "SelectionOperationCancelled" {
                    self.requested.remove(scope);
                    self.leave(scope, None);
                }
            }
            "SignalReceived" | "SignalApplied" => {
                if event == "SignalReceived"
                    && let Some(signal) = string(&payload["signal_id"])
                {
                    if let Some(wait) = string(&payload["signal_wait_id"]) {
                        self.reserved.insert(signal.clone(), wait);
                    }
                    self.received.entry(signal).or_insert(at);
                }
                // The wait that a signal reserved is free again when another one takes it.
                if event == "SignalApplied"
                    && let Some(reserved) = string(&payload["signal_id"]).and_then(|signal| self.reserved.remove(&signal))
                    && string(&payload["signal_wait_id"]).is_some_and(|taker| taker != reserved)
                    && let Some(wait) = self.signal_mut(&reserved).filter(|wait| wait.status == SignalStatus::Received)
                {
                    wait.status = SignalStatus::Open;
                    let name = wait.name.clone();
                    open.entry(name).or_default().push(reserved);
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

    fn leave(&mut self, scope: &str, leaving: Option<i64>) {
        for wait in self.signals.iter_mut().filter(|wait| wait.scope == scope) {
            wait.leaving = leaving;
        }
    }

    /// `claim`: how much of the history the last finished workflow task was
    /// handed out with. Its worker delivers a cancellation that it knows of, or
    /// goes on because the workflow waits in a shield, and history doesn't tell
    /// a shield. So from then on the wait takes its signals again.
    ///
    /// Whenever the Server can't tell, the wait has to take the signal. If the
    /// cancellation then ends that wait, the SDK still has the signal. But a
    /// shielded wait that never gets its signal stands still.
    fn after_claim(&mut self, claim: i64) {
        for wait in &mut self.signals {
            wait.leaving = wait.leaving.filter(|request| *request > claim);
        }
    }

    fn condition_event(&mut self, at: i64, event: &str, payload: &Value) {
        let timer = payload["timer_kind"] == "condition_timeout";
        match event {
            "ConditionWaitOpened" => {
                let Some(id) = condition_id(payload) else { return };
                if let Some(explicit) = string(&payload["condition_wait_id"]) {
                    self.condition_openings.entry(explicit).or_insert_with(|| opening(payload));
                }
                let wait = Self::new_condition(id.clone(), payload);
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
                let wait = self.condition_or_new(id, payload);
                wait.fill(payload);
                if event == "TimerFired" {
                    wait.end(End::TimedOut, at);
                }
            }
            "ConditionWaitCancelled" => {
                let Some(id) = condition_id(payload) else { return };
                let fenced = payload.get("cancellation_scope").is_some();
                if let Some(index) = self.condition_index.get(&id) {
                    self.conditions[*index].end(if fenced { End::Fenced } else { End::Cancelled }, at);
                }
            }
            "ConditionWaitSatisfied" => {
                let Some(id) = condition_id(payload) else { return };
                let wait = self.condition_or_new(id, payload);
                wait.fill(payload);
                wait.end(End::Satisfied, at);
            }
            "ConditionWaitTimedOut" => {
                let Some(id) = condition_id(payload) else { return };
                self.condition_or_new(id, payload).end(End::TimedOut, at);
            }
            "SelectionResolved" => {
                let group = &payload["selection_group_id"];
                for wait in &mut self.conditions {
                    let race = self.condition_openings.get(&wait.id).and_then(|opening| super::selections::selection(&opening.payload));
                    if race.is_some_and(|entry| entry["parallel_group_id"] == *group) {
                        wait.end(End::Cancelled, at);
                    }
                }
            }
            "SelectionOperationCancelled" => {
                for wait in &mut self.conditions {
                    if covers(payload, wait.sequence) {
                        wait.end(End::Cancelled, at);
                    }
                }
            }
            "CooperativeCancellationDelivered" => self.cancellation_delivered(at, payload),
            _ => {}
        }
    }

    /// Server #2053: the workflow raised the run's cancellation at this
    /// boundary, which ends the condition waits it covers.
    fn cancellation_delivered(&mut self, at: i64, payload: &Value) {
        for wait in &mut self.conditions {
            if wait.sequence.is_some_and(|sequence| delivered_at(payload, sequence)) {
                wait.end(End::Fenced, at);
            }
        }
    }

    /// `ConditionWaits::openWait` / `wait`.
    fn new_condition(id: String, payload: &Value) -> ConditionWait {
        ConditionWait {
            id,
            sequence: int(&payload["sequence"]),
            end: None,
            timer_id: string(&payload["timer_id"]),
            timeout_seconds: int(&payload["timeout_seconds"]).or_else(|| int(&payload["delay_seconds"])),
            key: string(&payload["condition_key"]),
            fingerprint: string(&payload["condition_definition_fingerprint"]),
        }
    }

    fn condition_or_new(&mut self, id: String, payload: &Value) -> &mut ConditionWait {
        let index = match self.condition_index.get(&id) {
            Some(index) => *index,
            None => {
                self.condition_index.insert(id.clone(), self.conditions.len());
                self.conditions.push(Self::new_condition(id, payload));
                self.conditions.len() - 1
            }
        };
        &mut self.conditions[index]
    }

    /// The wait that takes a signal of this name: the one that it reserved
    /// when it arrived, or the latest one still open. A signal whose wait ended
    /// without it goes to the next wait like one that reserved none, and so does
    /// one whose wait lost its race, if there is a next wait.
    pub(super) fn signal_wait(&self, name: &str, reserved: Option<&str>) -> Option<&SignalWait> {
        let own = self.reserved_wait(name, reserved?);
        own.filter(|wait| !wait.lost).or_else(|| self.latest_open_signal(name)).or(own)
    }

    /// Whether a wait of this name is about to end with a requested
    /// cancellation. Its signals stay until then, for the wait after it.
    pub(super) fn signal_held(&self, name: &str) -> bool {
        self.signals.iter().any(|wait| wait.name == name && wait.waits() && !wait.takes() && !wait.lost)
    }

    /// The wait that a signal reserved, while it can still take it.
    pub(super) fn reserved_wait(&self, name: &str, reserved: &str) -> Option<&SignalWait> {
        self.signal(reserved).filter(|wait| wait.name == name && wait.takes())
    }

    /// `SignalWaits::openWaitIdForName`: the latest wait of the name still
    /// open (not held by a received signal).
    pub(super) fn latest_open_signal(&self, name: &str) -> Option<&SignalWait> {
        self.signals.iter().enumerate()
            .filter(|(_, wait)| wait.status == SignalStatus::Open && wait.leaving.is_none() && wait.name == name)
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

    pub(super) fn any_open_condition(&self) -> bool {
        self.conditions.iter().any(ConditionWait::is_open)
    }

    /// The one answer to whether a condition wait is open. Where it stands,
    /// alone, in a race, in a group or in a cancellation scope, and which
    /// waits opened after it, make no difference.
    pub(super) fn open_condition(&self, sequence: i64) -> Option<(&ConditionWait, &Opening)> {
        self.condition(sequence).filter(|(wait, _)| wait.is_open())
    }

    /// The condition wait that opened at this workflow sequence.
    pub(super) fn condition(&self, sequence: i64) -> Option<(&ConditionWait, &Opening)> {
        let wait = self.conditions.iter().find(|wait| wait.sequence == Some(sequence))?;
        Some((wait, self.condition_opening(&wait.id)?))
    }

    /// The history sequence at which a condition wait ended.
    pub(super) fn condition_ended_at(&self, sequence: i64) -> Option<i64> {
        self.condition(sequence)?.0.end.map(|(_, at)| at)
    }

    /// Server #1895: whether a signal was waiting while a condition was open
    /// that a cancellation has ended since. The open condition would have taken
    /// it, so the workflow still sees it, and a close waits for it. A later
    /// signal is buffered as usual.
    pub(super) fn cancelled_after(&self, signal_id: &str) -> bool {
        self.received.get(signal_id).is_some_and(|received| self.conditions.iter()
            .any(|wait| wait.end.is_some_and(|(end, at)| *received < at && end == End::Fenced)))
    }

    /// The open waits that an input could end in place of a timer: the
    /// timer's own wait and the ones in its selection.
    pub(super) fn takers(&self, signal: Option<&str>, condition: Option<&str>, selection: Option<&str>) -> Takers<'_> {
        let selected = |opening: Option<&Opening>| selection.is_some() && opening
            .and_then(|opening| super::selections::selection(&opening.payload))
            .and_then(|entry| entry["parallel_group_id"].as_str()) == selection;
        Takers {
            condition: self.conditions.iter().any(|wait| {
                wait.is_open() && (condition == Some(wait.id.as_str()) || selected(self.condition_opening(&wait.id)))
            }),
            signals: self.signals.iter().filter(|wait| {
                wait.takes()
                    && (signal == Some(wait.id.as_str()) || selected(self.signal_opening(&wait.name, &wait.id)))
            }).collect(),
        }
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
        self.timeout_seconds = self.timeout_seconds.or_else(|| int(&payload["delay_seconds"]));
        if let Some(timer) = string(&payload["timer_id"]) {
            self.timer_id = Some(timer);
        }
    }
}

/// More than one at the same time: see [`order_of_claims`].
const LAST_FINISHED_SQL: &str = "SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' \
    AND leased_at=(SELECT MAX(leased_at) FROM workflow_tasks WHERE workflow_run_id=$2 AND task_type='workflow' AND status='completed')";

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
    /// How much of the history the last finished workflow task was handed out with.
    pub(super) async fn finished_claim(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<i64>> {
        let mut last = None;
        for row in Self::query(LAST_FINISHED_SQL).bind(run_id).bind(run_id).fetch_all(&mut **tx).await? {
            last = last.max(Some(order_of_claims(DB::optional_document_row(&row, "payload")?.as_ref())));
        }
        Ok(last)
    }

    /// Whether the workflow got a cancellation while it waited at one of these steps.
    pub(super) async fn cancellation_delivered_within(tx: &mut Transaction<'_, DB>, run_id: &str, steps: std::ops::RangeInclusive<i64>) -> Result<bool> {
        for delivery in Self::query("SELECT payload FROM workflow_history_events WHERE workflow_run_id=$1 AND event_type IN ('CooperativeCancellationDelivered','CancellationScopeDelivered')")
            .bind(run_id).fetch_all(&mut **tx).await?
        {
            let delivery = DB::document_row(&delivery, "payload")?;
            if steps.clone().any(|sequence| delivered_at(&delivery, sequence)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The run's waits, derived from its history. The transaction keeps them
    /// for each run and forgets them when it rolls back to a savepoint, with the
    /// rows that it then discards, and when a recorded payload is updated.
    pub(super) async fn waits(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Arc<Waits>> {
        let mut waits: Arc<Waits> = tx.waits.remove(run_id).and_then(|kept| kept.downcast().ok()).unwrap_or_default();
        let events = Self::wait_events(tx, run_id, waits.read_to).await?;
        if !events.is_empty() {
            #[cfg(test)]
            if Arc::strong_count(&waits) > 1 {
                COPIED.with(|copied| copied.set(copied.get() + 1));
            }
            Arc::make_mut(&mut waits).read(events);
        }
        if waits.signals.iter().any(|wait| wait.waits() && wait.leaving.is_some()) {
            if let Some(claim) = Self::finished_claim(tx, run_id).await? {
                // It may change what is kept: a later task of the run only
                // knows more of the history, so what one task has shown holds.
                Arc::make_mut(&mut waits).after_claim(claim);
            }
        }
        #[cfg(debug_assertions)]
        if waits.read_to > 0 {
            let mut fresh = Waits::default();
            fresh.read(Self::wait_events_uncounted(tx, run_id).await?);
            // What the last finished task shows is no part of the history.
            let history = |waits: &Waits| {
                let mut waits = waits.clone();
                waits.signals.iter_mut().for_each(|wait| wait.leaving = None);
                waits
            };
            assert_eq!(history(&waits), history(&fresh), "the kept waits of run {run_id} differ from its history");
        }
        tx.waits.insert(run_id.to_owned(), waits.clone());
        Ok(waits)
    }

    async fn wait_events(tx: &mut Transaction<'_, DB>, run_id: &str, after: i64) -> Result<Vec<(i64, String, Value)>> {
        let rows = Self::query(WAIT_EVENTS_SQL).bind(run_id).bind(after).fetch_all(&mut **tx).await?;
        #[cfg(test)]
        ROWS_READ.with(|read| read.set(read.get() + rows.len()));
        Self::wait_event_rows(&rows)
    }

    /// Every wait event of the run, for the comparison above. The statement
    /// counts of tests leave it out.
    #[cfg(debug_assertions)]
    async fn wait_events_uncounted(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Vec<(i64, String, Value)>> {
        let rows = sqlx::query::<DB>(sqlx::AssertSqlSafe(DB::statement(WAIT_EVENTS_SQL))).bind(run_id.to_owned()).bind(0i64).fetch_all(&mut **tx).await?;
        Self::wait_event_rows(&rows)
    }

    fn wait_event_rows(rows: &[DB::Row]) -> Result<Vec<(i64, String, Value)>> {
        rows.iter().map(|row| Ok((
            DB::number(row, "sequence")?,
            DB::string(row, "event_type")?,
            DB::optional_document_row(row, "payload")?.unwrap_or(Value::Null),
        ))).collect()
    }
}

#[cfg(test)]
thread_local! {
    /// The history rows that [`Store::waits`] read on this thread.
    pub(super) static ROWS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How often it had to copy all kept waits, because a caller still held them.
    pub(super) static COPIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(events: &[(&str, Value)]) -> Waits {
        let mut waits = Waits::default();
        waits.read(events.iter().enumerate().map(|(index, (event, payload))| (index as i64 + 1, (*event).to_owned(), payload.clone())).collect());
        waits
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
    fn cancellations_close_waits_that_took_no_signal() {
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
        assert_eq!(status(&waits, "a"), SignalStatus::Cancelled, "its signal goes to the next wait");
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
    }

    #[test]
    fn the_first_recorded_end_of_a_condition_wait_counts() {
        let race = json!([{"parallel_group_id":"select-calls:3:2","parallel_group_mode":"select"}]);
        let waits = fold(&[
            ("ConditionWaitOpened", json!({"condition_wait_id":"open","sequence":1,"condition_key":"k","timeout_seconds":600})),
            ("TimerScheduled", json!({"timer_kind":"condition_timeout","condition_wait_id":"open","timer_id":"t1","sequence":1,"delay_seconds":600})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"late","sequence":2,"timeout_seconds":1})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"lost","sequence":3,"parallel_group_path":race})),
            ("ConditionWaitOpened", json!({"condition_wait_id":"true","sequence":5})),
            ("TimerFired", json!({"timer_kind":"condition_timeout","condition_wait_id":"late","timer_id":"t2","sequence":2})),
            ("SelectionResolved", json!({"selection_group_id":"select-calls:3:2"})),
            ("ConditionWaitSatisfied", json!({"condition_wait_id":"true","sequence":5})),
            ("ConditionWaitCancelled", json!({"condition_wait_id":"true","sequence":5})),
        ]);
        let (wait, opening) = waits.open_condition(1).unwrap();
        assert_eq!(wait.satisfied(opening),
            json!({"condition_wait_id":"open","condition_key":"k","sequence":1,"timer_id":"t1","timeout_seconds":600}));
        for (sequence, ended, completed) in [(2, 6, true), (3, 7, false), (5, 8, true)] {
            assert!(waits.open_condition(sequence).is_none(), "{sequence}");
            assert_eq!(waits.condition_ended_at(sequence), Some(ended));
            assert_eq!(waits.condition(sequence).unwrap().0.completed(), completed, "{sequence}");
        }
        assert!(waits.condition(9).is_none());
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
        let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w").unwrap());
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
        let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w").unwrap());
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
            let satisfied = waits.conditions[0].satisfied(waits.condition_opening("w").unwrap());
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
        assert!(waits.signal_opening("go", "a").is_some());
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
        for (id, takes) in [("plain", true), ("root", true), ("scoped", true), ("cancelled", false), ("open", true), ("unknown", false)] {
            assert_eq!(waits.reserved_wait("go", id).is_some(), takes, "{id}");
            assert_eq!(waits.signal_wait("go", Some(id)).map(|wait| wait.id.as_str()), Some(if takes { id } else { "open" }), "{id}");
        }
        assert!(waits.signal_wait("other", Some("scoped")).is_none(), "a wait takes only its own name");
        assert_eq!(waits.signal_wait("go", Some("signal-command:later")).map(|wait| wait.id.as_str()), Some("open"));
    }

    // A signal reserves the wait that is open when it arrives. Whatever ends
    // that wait without it, the next wait of its name takes the signal.
    #[test]
    fn a_signal_whose_wait_ended_without_it_goes_to_the_next_wait() {
        let race = json!([{"parallel_group_id":"select-calls:1:2","parallel_group_mode":"select"}]);
        for (end, ended) in [
            (("CooperativeCancellationDelivered", json!({"sequence":1})), true),
            (("CancellationScopeDelivered", json!({"scope_id":"scope-1","sequence":7})), true),
            (("CancellationScopeDelivered", json!({"scope_id":"outer","sequence":1})), true),
            (("CancellationScopeDelivered", json!({"scope_id":"other","sequence":7})), false),
            (("SelectionResolved", json!({"selection_group_id":"select-calls:1:2"})), true),
            (("SelectionResolved", json!({"selection_group_id":"select-calls:5:2"})), false),
            (("SelectionOperationCancelled", json!({"member_base_sequence":1,"member_size":1})), true),
            (("TimerFired", json!({"timer_kind":"signal_timeout","signal_name":"go","signal_wait_id":"first"})), true),
            (("TimerFired", json!({"timer_id":"t","sequence":1})), false),
            (("SignalApplied", json!({"signal_name":"go","signal_wait_id":"first"})), true),
        ] {
            let waits = fold(&[
                ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"first","sequence":1,"cancellation_scope_id":"scope-1","parallel_group_path":race})),
                ("SignalReceived", json!({"signal_name":"go","signal_wait_id":"first"})), end.clone(),
                ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"next","sequence":9})),
            ]);
            assert_eq!(waits.signal_wait("go", Some("first")).map(|wait| wait.id.as_str()), Some(if ended { "next" } else { "first" }), "{end:?}");
        }
        // From the request on, the wait takes nothing: the workflow will leave it with the cancellation.
        for (request, delivery, scope) in [
            (("CooperativeCancellationRequested", json!({})), ("CooperativeCancellationDelivered", json!({"sequence":7})), "root"),
            (("CancellationScopeRequested", json!({"scope_id":"scope-1"})), ("CancellationScopeDelivered", json!({"scope_id":"scope-1","sequence":7})), "scope-1"),
        ] {
            let mut events = vec![
                ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"reached","sequence":1,"cancellation_scope_id":scope})),
                ("SignalWaitOpened", json!({"signal_name":"other","signal_wait_id":"shielded","sequence":2,"cancellation_scope_id":"shield"})),
                request,
                ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"late","sequence":3,"cancellation_scope_id":scope})),
            ];
            let waits = fold(&events);
            assert!(waits.signal_held("go") && !waits.signal_held("other"), "{scope}");
            assert!(waits.signal_wait("go", Some("reached")).is_none(), "{scope}");
            assert!(waits.signal_wait("other", Some("signal-command:x")).is_some(), "{scope}");
            events.push(delivery);
            assert!(!fold(&events).signal_held("go"), "{scope}");
        }
        // Until a worker has finished a task that knew of the request. One that didn't know of it proves nothing.
        for (claim, held) in [(1, true), (2, false), (3, false)] {
            let mut waits = fold(&[("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"wait","sequence":1})), ("CooperativeCancellationRequested", json!({}))]);
            waits.after_claim(claim);
            assert_eq!(waits.signal_held("go"), held, "{claim}");
            assert_eq!(waits.signal_wait("go", Some("wait")).is_none(), held, "{claim}");
        }
        // Without a next wait, the member that lost its race still takes it. When another wait took it, that member is free.
        let mut events = vec![
            ("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"lost","sequence":1,"parallel_group_path":race})),
            ("SignalReceived", json!({"signal_id":"one","signal_name":"go","signal_wait_id":"lost"})),
            ("SelectionResolved", json!({"selection_group_id":"select-calls:1:2"})),
        ];
        assert_eq!(fold(&events).signal_wait("go", Some("lost")).map(|wait| wait.id.as_str()), Some("lost"));
        events.push(("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"next","sequence":9})));
        events.push(("SignalApplied", json!({"signal_id":"one","signal_name":"go","signal_wait_id":"next"})));
        assert_eq!(fold(&events).latest_open_signal("go").map(|wait| wait.id.as_str()), Some("lost"));
    }

    // Server #1895: a signal that arrived while a condition was open keeps its
    // turn when a scope's fence or the run's cancellation ended that wait
    // first. One that was there before the opening does too, or a later one
    // would overtake it. One from after the end doesn't.
    #[test]
    fn a_signal_keeps_the_turn_of_a_condition_that_a_cancellation_ended() {
        let fence = json!({"condition_wait_id":"a","sequence":1,"cancellation_scope":{"schema":"durable-workflow.scoped-wait-cancellation/v1"}});
        for (end, cancelled) in [
            (("ConditionWaitCancelled", fence), true),
            (("CooperativeCancellationDelivered", json!({"sequence":1})), true),
            (("CooperativeCancellationDelivered", json!({"sequence":5,"operation_sequence":1,"operation_sequence_span":2})), true),
            (("ConditionWaitCancelled", json!({"condition_wait_id":"a","sequence":1})), false),
            (("ConditionWaitSatisfied", json!({"condition_wait_id":"a","sequence":1})), false),
            (("TimerFired", json!({"condition_wait_id":"a","sequence":1,"timer_kind":"condition_timeout"})), false),
        ] {
            let received = |signal: &str| ("SignalReceived", json!({"signal_id":signal,"signal_name":"go"}));
            let waits = fold(&[received("early"), ("ConditionWaitOpened", json!({"condition_wait_id":"a","sequence":1})),
                received("during"), end.clone(), received("late")]);
            assert_eq!(["early", "during", "late", "unknown"].map(|signal| waits.cancelled_after(signal)), [cancelled, cancelled, false, false], "{end:?}");
        }
        let elsewhere = fold(&[("ConditionWaitOpened", json!({"condition_wait_id":"a","sequence":1})),
            ("CooperativeCancellationDelivered", json!({"sequence":2,"sequence_span":3}))]);
        assert!(elsewhere.open_condition(1).is_some());
        let awaited_condition = fold(&[("ConditionWaitOpened", json!({"condition_wait_id":"a","sequence":4})),
            ("CooperativeCancellationDelivered", json!({"sequence":1,"awaited":[1,4]}))]);
        assert!(awaited_condition.open_condition(4).is_none());
        let awaited_signal = fold(&[("SignalWaitOpened", json!({"signal_name":"go","signal_wait_id":"w4","sequence":4})),
            ("CooperativeCancellationDelivered", json!({"sequence":1,"awaited":[1,4]}))]);
        assert!(awaited_signal.latest_open_signal("go").is_none());
    }
}
