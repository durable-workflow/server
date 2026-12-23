/-!
# History monotonicity and what a hand-out decides

Models one workflow run's durable event log (`workflow_history_events`) and the
messages that a workflow task applies when it is handed out (Server #2166).

* Every appended event takes sequence `events.length + 1`, so sequences stay
  strictly contiguous `1..=N` and strictly monotone.
* At most one terminal event is recorded. Once a run closes directly (completed,
  failed, terminated, directly cancelled, continued as new), no further events
  may be appended. After a cooperative cancellation, only abandoned-activity
  settlements may follow (Server #971), still preserving contiguous sequences.
* A selection wait resolves at most once to a single winner (`child`, `timer`,
  or `signal`).
* Handing out a workflow task applies the message that waits for it, in the same
  step: `signalApplied` or `updateApplied` is recorded before the worker sees
  the history. A signal that is applied while a selection waits wins it, so a
  child or timer that ends while the worker computes comes too late.
* A completion that answers an applied message is recorded, whatever else was
  recorded in the meantime. Nothing the worker decided can be out of date.
-/

namespace DurableWorkflow.History

inductive Winner where
  | child
  | timer
  | signal
  deriving DecidableEq, Repr

inductive TerminalReason where
  | completed
  | failed
  | cancelled
  | cooperativelyCancelled
  | terminated
  | continuedAsNew
  deriving DecidableEq, Repr

inductive EventKind where
  | workflowStarted
  | selectionOpened
  | signalReceived
  | signalApplied
  | selectionResolved (winner : Winner)
  | waitResolved
  | updateApplied
  | updateAnswered
  | stepRecorded
  | abandonedActivitySettled
  | terminal (reason : TerminalReason)
  deriving DecidableEq, Repr

def EventKind.isTerminal : EventKind → Bool
  | .terminal _ => true
  | _ => false

structure Event where
  seq : Nat
  kind : EventKind
  deriving DecidableEq, Repr

inductive SelectionState where
  | none
  | waiting
  | resolved (winner : Winner) (atSeq : Nat)
  deriving DecidableEq, Repr

inductive SignalStatus where
  | none
  | received
  | applied
  deriving DecidableEq, Repr

inductive ClaimKind where
  | ordinary
  | signal
  | update
  deriving DecidableEq, Repr

structure State where
  events : List Event
  runOpen : Bool
  cooperativelyCancelled : Bool
  selection : SelectionState
  signalStatus : SignalStatus
  activeClaim : Option ClaimKind
  deriving DecidableEq, Repr

def initial : State where
  events := [⟨1, .workflowStarted⟩]
  runOpen := true
  cooperativelyCancelled := false
  selection := .none
  signalStatus := .none
  activeClaim := none

inductive Op where
  | openSelection
  | receiveSignal
  | claimOrdinary
  | claimSignal
  | claimUpdate
  | resolveSelection (winner : Winner)
  | resolveWait
  | completeSignalClaim
  | completeUpdateClaim
  | closeRun (reason : TerminalReason)
  | settleAbandonedActivity
  deriving DecidableEq, Repr

inductive Outcome where
  | appended (seq : Nat)
  | claimed (cut : Nat)
  | refused
  deriving DecidableEq, Repr

def appendEvent (s : State) (kind : EventKind) : State × Nat :=
  let seq := s.events.length + 1
  ({ s with events := s.events ++ [⟨seq, kind⟩] }, seq)

def step (s : State) : Op → State × Outcome
  | .openSelection =>
    if !s.runOpen || s.selection != .none then (s, .refused)
    else
      let (s', seq) := appendEvent s .selectionOpened
      ({ s' with selection := .waiting }, .appended seq)
  | .receiveSignal =>
    if !s.runOpen || s.signalStatus != .none then (s, .refused)
    else
      let (s', seq) := appendEvent s .signalReceived
      ({ s' with signalStatus := .received }, .appended seq)
  | .claimOrdinary =>
    if !s.runOpen || s.activeClaim.isSome then (s, .refused)
    else ({ s with activeClaim := some .ordinary }, .claimed s.events.length)
  | .claimSignal =>
    if !s.runOpen || s.activeClaim.isSome || s.signalStatus != .received then (s, .refused)
    else
      let (s', seq) := appendEvent s .signalApplied
      let selection := if s.selection = .waiting then .resolved .signal seq else s.selection
      ({ s' with signalStatus := .applied, selection, activeClaim := some .signal }, .appended seq)
  | .claimUpdate =>
    if !s.runOpen || s.activeClaim.isSome then (s, .refused)
    else
      let (s', seq) := appendEvent s .updateApplied
      ({ s' with activeClaim := some .update }, .appended seq)
  | .resolveSelection winner =>
    if !s.runOpen then (s, .refused)
    else match s.selection with
    | .waiting =>
      let (s', seq) := appendEvent s (.selectionResolved winner)
      ({ s' with selection := .resolved winner seq }, .appended seq)
    | _ => (s, .refused)
  | .resolveWait =>
    if !s.runOpen then (s, .refused)
    else
      let (s', seq) := appendEvent s .waitResolved
      (s', .appended seq)
  | .completeSignalClaim =>
    if !s.runOpen || s.activeClaim != some .signal then (s, .refused)
    else
      let (s', seq) := appendEvent s .stepRecorded
      ({ s' with activeClaim := none }, .appended seq)
  | .completeUpdateClaim =>
    if !s.runOpen || s.activeClaim != some .update then (s, .refused)
    else
      let (s', seq) := appendEvent s .updateAnswered
      ({ s' with activeClaim := none }, .appended seq)
  | .closeRun reason =>
    if !s.runOpen then (s, .refused)
    else
      let (s', seq) := appendEvent s (.terminal reason)
      ({ s' with
          runOpen := false,
          cooperativelyCancelled := reason == .cooperativelyCancelled,
          activeClaim := none }, .appended seq)
  | .settleAbandonedActivity =>
    if s.runOpen || !s.cooperativelyCancelled then (s, .refused)
    else
      let (s', seq) := appendEvent s .abandonedActivitySettled
      (s', .appended seq)

def run : State → List Op → List (Op × Outcome) × State
  | s, [] => ([], s)
  | s, op :: ops =>
    let (s', outcome) := step s op
    let (rest, final) := run s' ops
    ((op, outcome) :: rest, final)

end DurableWorkflow.History
