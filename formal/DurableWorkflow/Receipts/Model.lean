/-!
# Keyed command receipts

A caller may send a signal or an update with a `request_id`: a key that makes
the request safe to retry (Server #934). The Server reserves the key on the
workflow instance when it accepts the command, and records the command's
*intent*: its type, name, arguments and explicit run target, as a digest
(`src/runtime/command_intent.rs`). A request carrying a reserved key is
answered from that receipt, under the transition lock and before any run gate:

* with the same intent, the original command, with nothing written;
* with a different intent, a `request_id_conflict`, with nothing written.

Only an accepted command reserves its key. A rejected command, such as a
signal to a closed run, records its rejection without the key
(`admit_signal_in` writes it with `request_id: None`), so the caller can
retry it once the reason is gone.

This model abstracts the instance to its current run and whether that run is
open, and each request to one transition. Receipts written before intent
digests existed (the Server's `Intent::Unverified`) are not modelled.
-/

namespace DurableWorkflow.Receipts

abbrev Key := String
abbrev CommandId := Nat
abbrev RunId := Nat

inductive Kind where
  | signal | update
  deriving DecidableEq, Repr

/-- What the intent digest covers besides the command type. -/
structure Intent where
  name : String
  arguments : List Int
  /-- An explicit run target, or the instance's current run. -/
  target : Option RunId
  deriving DecidableEq, Repr

structure Receipt where
  kind : Kind
  key : Key
  intent : Intent
  command : CommandId
  deriving DecidableEq, Repr

structure State where
  run : RunId
  running : Bool
  nextCommand : CommandId
  receipts : List Receipt

inductive Op where
  | command (kind : Kind) (key : Option Key) (intent : Intent)
  /-- The run completes, fails or is cancelled. -/
  | close
  /-- The run continues as new: the instance's current run moves on. -/
  | continueAsNew

inductive Outcome where
  | accepted (command : CommandId)
  | retained (command : CommandId)
  | conflict (command : CommandId)
  /-- An explicit target that is not the current run. -/
  | historicalRun
  /-- The current run is closed: the rejection is recorded, the key is not. -/
  | rejected (command : CommandId)
  | done
  /-- No open run to continue. -/
  | refused
  deriving DecidableEq, Repr

/-- The receipt a key holds for a command type. -/
def State.lookup (s : State) (kind : Kind) (key : Key) : Option Receipt :=
  s.receipts.find? fun r => r.kind == kind && r.key == key

def step (s : State) : Op → State × Outcome
  | .command kind key intent =>
    match key.bind (s.lookup kind) with
    | some r =>
      if r.intent = intent then (s, .retained r.command) else (s, .conflict r.command)
    | none =>
      if intent.target.isSome && intent.target != some s.run then (s, .historicalRun)
      else
        let c := s.nextCommand
        if !s.running then ({ s with nextCommand := c + 1 }, .rejected c)
        else
          let receipts := match key with
            | some k => s.receipts ++ [⟨kind, k, intent, c⟩]
            | none => s.receipts
          ({ s with nextCommand := c + 1, receipts }, .accepted c)
  | .close => ({ s with running := false }, .done)
  | .continueAsNew =>
    if s.running then ({ s with run := s.run + 1 }, .done) else (s, .refused)

/-- Runs operations, recording each with its outcome. -/
def run : State → List Op → List (Op × Outcome) × State
  | s, [] => ([], s)
  | s, op :: ops =>
    let (s', outcome) := step s op
    let (rest, final) := run s' ops
    ((op, outcome) :: rest, final)

def initial : State := ⟨0, true, 0, []⟩

end DurableWorkflow.Receipts
