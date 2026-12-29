import DurableWorkflow.Lease.Model

/-!
# Lease conformance scenarios

Each scenario drives one task (a workflow task or an activity task) through
named workers. The model computes every step's outcome; the vector generator
prints the steps with those outcomes, and the Server's replay test
(`tests/execution/formal_leases.rs`) performs them over HTTP and compares.

A claim names its registration as `(worker, n)`: the token the worker's
`n`-th registration returned, so a scenario can present an old token or
another worker's token.
-/

namespace DurableWorkflow.Lease

inductive Act where
  | admit | release | heartbeat | complete | fail (retry : Bool)
  deriving DecidableEq, Repr

def Act.name : Act → String
  | .admit => "admit"
  | .release => "release"
  | .heartbeat => "heartbeat"
  | .complete => "complete"
  | .fail true => "fail_retry"
  | .fail false => "fail"

inductive Step where
  | register (worker : String)
  | poll (worker : String) (admission : Bool := false)
  /-- `owner` presents `registration`'s token and `attempt`. -/
  | act (act : Act) (owner : String) (registration : String × Nat) (attempt : Nat)
  /-- Every current lease runs out. -/
  | expireLeases
  /-- The Server's repair loop settles an expired activity lease. -/
  | repair
  /-- An operator cancels the run, and it closes before the workflow has
  received the request. -/
  | cancelRun
  /-- An operator cancels the run, the workflow receives the request and closes
  the run cancelled. -/
  | cancelRunCooperatively
  /-- An operator terminates the run. -/
  | terminateRun
  deriving Repr

structure Scenario where
  id : String
  kind : Kind
  steps : List Step
  /-- The activity's cancellation policy is abandon. -/
  abandon : Bool := false
  /-- The activity has no retry policy, so its first attempt is its only one. -/
  singleAttempt : Bool := false

/-- The lease length the model uses; `expireLeases` moves the clock by it. -/
def scenarioTtl : Nat := 60

def taskId : TaskId := 0

def initialState (kind : Kind) (abandon : Bool := false) (singleAttempt : Bool := false) : State where
  clock := 0
  ttl := scenarioTtl
  nextToken := 1
  workers := fun _ => none
  tasks := fun k => if k = taskId then some ⟨kind, 0, .ready, true, abandon, false, !singleAttempt⟩ else none
  settled := []

/-- Generator bookkeeping: worker names and each registration's token. -/
structure Book where
  names : List String := []
  tokens : List ((String × Nat) × Nat) := []

def Book.worker (b : Book) (name : String) : WorkerId × Book :=
  match b.names.idxOf? name with
  | some i => (i, b)
  | none => (b.names.length, { b with names := b.names ++ [name] })

def Book.registrations (b : Book) (name : String) : Nat :=
  (b.tokens.filter (·.1.1 == name)).length

def Step.op (b : Book) : Step → Op × Book
  | .register name =>
    let (w, b) := b.worker name
    (.register w false, b)
  | .poll name admission =>
    let (w, b) := b.worker name
    (.poll w taskId admission, b)
  | .act a owner registration attempt =>
    let (w, b) := b.worker owner
    let token := ((b.tokens.find? (·.1 == registration)).map (·.2)).getD 0
    let claim : Claim := ⟨taskId, w, token, attempt⟩
    let op := match a with
      | .admit => Op.admit claim
      | .release => .release claim
      | .heartbeat => .heartbeat claim
      | .complete => .complete claim
      | .fail retry => .fail claim retry
    (op, b)
  | .expireLeases => (.advance scenarioTtl, b)
  | .repair => (.expire taskId, b)
  | .cancelRun => (.closeRun .cancelled, b)
  | .cancelRunCooperatively => (.closeRun .cooperativelyCancelled, b)
  | .terminateRun => (.closeRun .closed, b)

/-- Runs a scenario through the model: each step with its outcome. -/
def Scenario.outcomes (sc : Scenario) : List (Step × Outcome) :=
  let rec go (s : State) (b : Book) : List Step → List (Step × Outcome)
    | [] => []
    | step :: rest =>
      let (op, b) := step.op b
      let (s', outcome) := Lease.step s op
      let b := match step, outcome with
        | .register name, .registered token =>
          { b with tokens := b.tokens ++ [((name, b.registrations name + 1), token)] }
        | _, _ => b
      (step, outcome) :: go s' b rest
  go (initialState sc.kind sc.abandon sc.singleAttempt) {} sc.steps

open Step in
def scenarios : List Scenario := [
  ⟨"workflow-holder-settles-once", .workflow, [
    register "a", poll "a",
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1], false, false⟩,
  ⟨"workflow-another-worker-cannot-act", .workflow, [
    register "a", register "b", poll "a",
    act .complete "b" ("b", 1) 1,
    act (.fail true) "b" ("b", 1) 1,
    act .heartbeat "b" ("b", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"workflow-visible-owner-is-not-proof", .workflow, [
    register "a", register "b", poll "a",
    act .complete "a" ("b", 1) 1,
    act .heartbeat "a" ("b", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"workflow-wrong-attempt", .workflow, [
    register "a", poll "a",
    act .complete "a" ("a", 1) 2,
    act .heartbeat "a" ("a", 1) 0,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"workflow-reregistration-returns-the-task", .workflow, [
    register "a", poll "a", register "a",
    act .complete "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1,
    poll "a",
    act .complete "a" ("a", 1) 2,
    act .complete "a" ("a", 2) 2], false, false⟩,
  ⟨"workflow-heartbeat-renews", .workflow, [
    register "a", poll "a",
    act .heartbeat "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"workflow-expired-lease", .workflow, [
    register "a", register "b", poll "a", expireLeases,
    act .complete "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    poll "b",
    act .complete "a" ("a", 1) 1,
    act .complete "b" ("b", 1) 2], false, false⟩,
  ⟨"activity-holder-settles-once", .activity, [
    register "a", poll "a",
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act (.fail false) "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1], false, false⟩,
  ⟨"activity-another-worker-cannot-act", .activity, [
    register "a", register "b", poll "a",
    act .complete "b" ("b", 1) 1,
    act (.fail false) "b" ("b", 1) 1,
    act .heartbeat "b" ("b", 1) 1,
    act .complete "a" ("b", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  -- Server #2033: an admitted activity attempt keeps its lease when its
  -- worker registers again. Released SDKs report it with either token.
  ⟨"activity-reregistration-keeps-the-attempt-old-token", .activity, [
    register "a", register "b", poll "a", register "a",
    poll "b", poll "a",
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1,
    poll "b"], false, false⟩,
  ⟨"activity-reregistration-keeps-the-attempt-new-token", .activity, [
    register "a", register "b", poll "a", register "a",
    act .heartbeat "a" ("a", 2) 1,
    act .complete "a" ("a", 2) 1,
    act .complete "a" ("a", 1) 1,
    poll "b"], false, false⟩,
  ⟨"activity-reregistration-both-tokens-take-turns", .activity, [
    register "a", poll "a", register "a",
    act .heartbeat "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 2) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1], false, true⟩,
  ⟨"activity-reregistration-failure-old-token-retries", .activity, [
    register "a", poll "a", register "a",
    act (.fail true) "a" ("a", 1) 1,
    poll "a",
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 2,
    act .complete "a" ("a", 2) 2], false, false⟩,
  ⟨"activity-reregistration-failure-new-token-retries", .activity, [
    register "a", poll "a", register "a",
    act (.fail true) "a" ("a", 2) 1,
    poll "a",
    act .complete "a" ("a", 2) 2], false, false⟩,
  ⟨"activity-reregistration-an-uninvolved-token-is-refused", .activity, [
    register "a", register "a", register "b", poll "a", register "a",
    act .complete "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("b", 1) 1,
    act .complete "b" ("a", 2) 1,
    act .complete "b" ("b", 1) 1,
    act .complete "a" ("a", 2) 1], false, false⟩,
  ⟨"activity-reregistration-lease-end-retries", .activity, [
    register "a", register "b", poll "a", register "a", expireLeases,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1,
    repair, poll "b",
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1,
    act .complete "b" ("b", 1) 2], false, false⟩,
  ⟨"activity-repeated-registration-keeps-one-attempt", .activity, [
    register "a", register "b", poll "a",
    register "a", register "a", register "a",
    poll "a", poll "b",
    act .complete "a" ("a", 2) 1,
    act .complete "a" ("a", 3) 1,
    act .heartbeat "a" ("a", 4) 1,
    act .complete "a" ("a", 1) 1], false, true⟩,
  ⟨"activity-reregistration-old-token-cannot-admit", .activity, [
    register "a", poll "a" true, register "a",
    act .admit "a" ("a", 1) 1,
    act .release "a" ("a", 1) 1,
    poll "a" true,
    act .admit "a" ("a", 1) 2,
    act .admit "a" ("a", 2) 2,
    act .complete "a" ("a", 1) 2,
    act .complete "a" ("a", 2) 2], false, false⟩,
  ⟨"activity-reregistration-cancelled-run-fences-both-tokens", .activity, [
    register "a", poll "a", register "a", cancelRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1], false, false⟩,
  ⟨"activity-expired-lease", .activity, [
    register "a", register "b", poll "a", expireLeases,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    repair, poll "b",
    act .complete "a" ("a", 1) 1,
    act .complete "b" ("b", 1) 2], false, false⟩,
  ⟨"activity-failed-attempt-is-fenced", .activity, [
    register "a", poll "a",
    act (.fail true) "a" ("a", 1) 1,
    act (.fail true) "a" ("a", 1) 1,
    poll "a",
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 2], false, false⟩,
  ⟨"activity-admission", .activity, [
    register "a", register "b", poll "a" true,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .admit "b" ("b", 1) 1,
    act .admit "a" ("b", 1) 1,
    act .admit "a" ("a", 1) 1,
    act .release "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"activity-release", .activity, [
    register "a", register "b", poll "a" true,
    act .release "b" ("b", 1) 1,
    act .release "a" ("a", 1) 1,
    act .admit "a" ("a", 1) 1,
    poll "b" true,
    act .admit "b" ("b", 1) 2,
    act .complete "b" ("b", 1) 2], false, false⟩,
  ⟨"workflow-cancelled-run-fences-the-lease", .workflow, [
    register "a", poll "a", cancelRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    poll "a"], false, false⟩,
  ⟨"activity-cancelled-run-fences-the-lease", .activity, [
    register "a", poll "a", cancelRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act (.fail true) "a" ("a", 1) 1,
    poll "a"], false, false⟩,
  ⟨"activity-terminated-run-fences-the-lease", .activity, [
    register "a", poll "a", terminateRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"activity-abandoned-refused-after-direct-cancel", .activity, [
    register "a", poll "a", cancelRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩,
  ⟨"activity-abandoned-survives-cooperative-cancel", .activity, [
    register "a", register "b", poll "a", cancelRunCooperatively,
    act .complete "b" ("b", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩,
  ⟨"activity-abandoned-unclaimed-pollable-after-cooperative-cancel", .activity, [
    register "a", cancelRunCooperatively, poll "a",
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩,
  ⟨"activity-abandoned-poll-after-cooperative-cancel-is-provisional", .activity, [
    register "a", cancelRunCooperatively, poll "a" true,
    act .complete "a" ("a", 1) 1,
    act .admit "a" ("a", 1) 1,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩,
  ⟨"activity-reregistration-keeps-an-admitted-attempt", .activity, [
    register "a", register "b", poll "a" true,
    act .admit "a" ("a", 1) 1,
    register "a",
    poll "b" true,
    act .complete "a" ("a", 1) 1], false, false⟩,
  ⟨"activity-expired-attempt-after-reregistration-offers-provisional", .activity, [
    register "a", register "b", poll "a" true,
    act .admit "a" ("a", 1) 1,
    register "a", expireLeases, repair,
    poll "b" true,
    act .complete "b" ("b", 1) 2,
    act .admit "b" ("b", 1) 2,
    act .complete "b" ("b", 1) 2], false, false⟩,
  ⟨"activity-reregistration-lease-end-ends-the-only-attempt", .activity, [
    register "a", register "b", poll "a", register "a",
    act .heartbeat "a" ("a", 1) 1,
    expireLeases,
    act .complete "a" ("a", 1) 1,
    act .complete "a" ("a", 2) 1,
    repair, poll "b", poll "a"], false, true⟩,
  ⟨"activity-reregistration-returns-an-unadmitted-only-attempt", .activity, [
    register "a", register "b", poll "a" true, register "a",
    act .admit "a" ("a", 1) 1,
    act .admit "a" ("a", 2) 1,
    poll "b" true,
    act .admit "b" ("b", 1) 2,
    act .complete "b" ("b", 1) 2], false, true⟩,
  ⟨"activity-expired-lease-ends-the-only-attempt", .activity, [
    register "a", register "b", poll "a", expireLeases,
    act .complete "a" ("a", 1) 1,
    repair, poll "b",
    act .complete "a" ("a", 1) 1], false, true⟩,
  ⟨"activity-abandoned-provisional-starts-after-cooperative-cancel", .activity, [
    register "a", poll "a" true, cancelRunCooperatively,
    act .admit "a" ("a", 1) 1,
    act .release "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩,
  ⟨"activity-abandoned-provisional-returned-after-cooperative-cancel", .activity, [
    register "a", register "b", poll "a" true, cancelRunCooperatively,
    act .release "a" ("a", 1) 1,
    act .admit "a" ("a", 1) 1,
    poll "b" true,
    act .admit "b" ("b", 1) 2,
    act .complete "b" ("b", 1) 2], true, false⟩,
  ⟨"activity-provisional-refused-after-cooperative-cancel", .activity, [
    register "a", poll "a" true, cancelRunCooperatively,
    act .admit "a" ("a", 1) 1,
    act .release "a" ("a", 1) 1], false, false⟩,
  ⟨"activity-abandoned-refused-after-terminate", .activity, [
    register "a", poll "a", terminateRun,
    act .heartbeat "a" ("a", 1) 1,
    act .complete "a" ("a", 1) 1], true, false⟩
]

end DurableWorkflow.Lease
