/-!
# Saga compensation

Each SDK's saga helper records a compensation after its forward step
succeeds, and on failure runs the compensations in reverse registration
order (Go `workflow.Saga`, PHP and Python `Saga`, Rust `Saga`). By default
the unwind stops at the first compensation that fails, and the error names
that compensation by its 1-based registration order. Go's
`SagaOptions.ContinueOnError` runs the rest and reports every failure in the
order the compensations ran. A saga compensates once: a later call returns
the first result and runs nothing, and registering after compensation
started is refused.

A compensation's outcome is an input here (`fails`): the model fixes the
order and the reported failures, not what a compensation does.
-/

namespace DurableWorkflow.Compensation

structure Saga where
  /-- Registered compensation names, in registration order. -/
  names : List String
  /-- The result of the one compensation run, once it has happened. -/
  result : Option (List Nat × List Nat)

inductive Op where
  | add (name : String)
  /-- Compensate. `fails` holds the registration orders whose compensation
  fails; `continueOnError` is Go's option. -/
  | compensate (fails : List Nat) (continueOnError : Bool)

inductive Outcome where
  | registered
  | refused
  /-- The registration orders that ran, in order, and those that failed. -/
  | compensated (ran : List Nat) (failed : List Nat)
  deriving DecidableEq, Repr

/-- Runs registrations `orders` (already in reverse) until a failure, or
through every one with `continueOnError`. -/
def unwind (fails : List Nat) (continueOnError : Bool) : List Nat → List Nat × List Nat
  | [] => ([], [])
  | o :: rest =>
    if fails.contains o then
      if continueOnError then
        let (ran, failed) := unwind fails continueOnError rest
        (o :: ran, o :: failed)
      else ([o], [o])
    else
      let (ran, failed) := unwind fails continueOnError rest
      (o :: ran, failed)

/-- Registration orders, last first. -/
def reverseOrders (s : Saga) : List Nat := (List.range s.names.length).reverse.map (· + 1)

def step (s : Saga) : Op → Saga × Outcome
  | .add name =>
    match s.result with
    | some _ => (s, .refused)
    | none => ({ s with names := s.names ++ [name] }, .registered)
  | .compensate fails continueOnError =>
    match s.result with
    | some (ran, failed) => (s, .compensated ran failed)
    | none =>
      let r := unwind fails continueOnError (reverseOrders s)
      ({ s with result := some r }, .compensated r.1 r.2)

def run : Saga → List Op → List (Op × Outcome) × Saga
  | s, [] => ([], s)
  | s, op :: ops =>
    let (s', outcome) := step s op
    let (rest, final) := run s' ops
    ((op, outcome) :: rest, final)

def initial : Saga := ⟨[], none⟩

end DurableWorkflow.Compensation
