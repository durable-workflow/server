/-!
# History monotonicity and claim-cut fencing

Models one workflow run's durable event log (`workflow_history_events`) together
with Server #1811 (update-behind-wake fencing) and Server #1875 (signal-behind-
selection fencing).

* Every appended event takes sequence `events.length + 1`, so sequences stay
  strictly contiguous `1..=N` and strictly monotone.
* At most one terminal event is recorded. Once a run closes directly (completed,
  failed, terminated, directly cancelled, continued as new), no further events
  may be appended. After a cooperative cancellation, only abandoned-activity
  settlements may follow (Server #971), still preserving contiguous sequences.
* A selection wait resolves at most once to a single winner (`child`, `timer`,
  or `signal`).
* Claiming a signal or update workflow task freezes `cut = events.length`.
  - If a selection resolves at sequence `seq > cut` while the signal is still
    `received`, completing the stale signal claim is fenced
    (`fencedSelectionBehindCut`), releasing the claim back to ready with
    history and signal status unchanged (Server #1875).
  - If a wait resolves at sequence `seq > cut`, completing a stale update claim
    is fenced (`fencedUpdateBehindWake`), releasing the claim back to ready with
    history unchanged (Server #1811).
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
  | signal (cut : Nat)
  | update (cut : Nat)
  deriving DecidableEq, Repr

structure State where
  events : List Event
  runOpen : Bool
  cooperativelyCancelled : Bool
  selection : SelectionState
  signalStatus : SignalStatus
  lastWaitResolvedSeq : Option Nat
  activeClaim : Option ClaimKind
  deriving DecidableEq, Repr

def initial : State where
  events := [⟨1, .workflowStarted⟩]
  runOpen := true
  cooperativelyCancelled := false
  selection := .none
  signalStatus := .none
  lastWaitResolvedSeq := none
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
  | fencedSelectionBehindCut (resolvedSeq : Nat)
  | fencedUpdateBehindWake (resolvedSeq : Nat)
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
      let cut := s.events.length
      ({ s with activeClaim := some (.signal cut) }, .claimed cut)
  | .claimUpdate =>
    if !s.runOpen || s.activeClaim.isSome then (s, .refused)
    else
      let cut := s.events.length
      ({ s with activeClaim := some (.update cut) }, .claimed cut)
  | .resolveSelection winner =>
    if !s.runOpen then (s, .refused)
    else match s.selection with
    | .waiting =>
      let (s', seq) := appendEvent s (.selectionResolved winner)
      ({ s' with selection := .resolved winner seq, lastWaitResolvedSeq := some seq }, .appended seq)
    | _ => (s, .refused)
  | .resolveWait =>
    if !s.runOpen then (s, .refused)
    else
      let (s', seq) := appendEvent s .waitResolved
      ({ s' with lastWaitResolvedSeq := some seq }, .appended seq)
  | .completeSignalClaim =>
    if !s.runOpen then (s, .refused)
    else match s.activeClaim with
    | some (.signal cut) =>
      if s.signalStatus != .received then (s, .refused)
      else match s.selection with
      | .resolved _ resolvedSeq =>
        if resolvedSeq > cut then
          -- Server #1875: release stale signal claim back to ready, keeping signal received.
          ({ s with activeClaim := none }, .fencedSelectionBehindCut resolvedSeq)
        else
          let (s', seq) := appendEvent s .signalApplied
          ({ s' with signalStatus := .applied, activeClaim := none }, .appended seq)
      | .waiting =>
        let (s', seq) := appendEvent s .signalApplied
        ({ s' with
            signalStatus := .applied,
            selection := .resolved .signal seq,
            lastWaitResolvedSeq := some seq,
            activeClaim := none }, .appended seq)
      | .none =>
        let (s', seq) := appendEvent s .signalApplied
        ({ s' with signalStatus := .applied, activeClaim := none }, .appended seq)
    | _ => (s, .refused)
  | .completeUpdateClaim =>
    if !s.runOpen then (s, .refused)
    else match s.activeClaim with
    | some (.update cut) =>
      match s.lastWaitResolvedSeq with
      | some resolvedSeq =>
        if resolvedSeq > cut then
          -- Server #1811: release stale update claim back to ready.
          ({ s with activeClaim := none }, .fencedUpdateBehindWake resolvedSeq)
        else
          let (s', seq) := appendEvent s .updateApplied
          ({ s' with activeClaim := none }, .appended seq)
      | none =>
        let (s', seq) := appendEvent s .updateApplied
        ({ s' with activeClaim := none }, .appended seq)
    | _ => (s, .refused)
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
