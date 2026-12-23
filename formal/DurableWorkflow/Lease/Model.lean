/-!
# Leases and fences

An abstract model of how the Server hands out workflow and activity tasks
and who may act on them. Each request is one serialized transition, as the
Server runs every lease request under its transition lock (`Store::begin`),
so a step function over a state is the whole concurrency story.

* A worker registers and receives a registration token. Registering again
  rotates the token and takes back what the replaced process held: workflow
  tasks and provisional deliveries become ready. An admitted activity attempt
  keeps its lease, because the process running it may be alive
  (`activity_registrations.rs`). When that lease ends, the activity's retry
  policy decides whether it becomes ready for another attempt or closes.
* A poll leases a ready task, or an expired workflow-task lease, to the
  polling worker under a new attempt. An activity poll that asks for
  admission reserves the task provisionally until `admit`.
* `admit` and `release` act on a provisional delivery. `heartbeat` renews a
  lease. `complete` and `fail` settle the attempt.
* Every request names the task, the lease owner, a registration token and the
  attempt. Only the current holder, with the current attempt, before the
  lease expires, may act (`authorize`). The token is the owner's current one
  or, for an admitted activity attempt, the one that claimed it.
* A strict Avro JSON worker is never given a binary payload: a task whose
  payload Avro JSON cannot carry is not delivered to it.

Time is a natural number of seconds. `advance` moves the clock, and
`expire` is the Server's repair loop settling an expired lease's task, which
also follows the activity's retry policy.

The tasks belong to one workflow run. `closeRun` cancels it or closes it
(completed, failed or terminated). Closing a run cancels its open tasks and
attempts, and every later lease request on them is refused, as the Server's
`active_run` refusal (`run_closed`) does. One exception, Server #971: when a
run is cancelled, an activity whose cancellation policy is abandon keeps its
lease, may still heartbeat and settle, and stays pollable if unclaimed
(`abandoned_activity_allowed`). The exception needs a cooperative
cancellation: the Server grants it only when the run's cancellation request
was recorded and delivered, so a cancel that closes the run before that spares nothing.
-/

namespace DurableWorkflow.Lease

abbrev WorkerId := Nat
abbrev TaskId := Nat

inductive Kind where
  | workflow
  | activity
  deriving DecidableEq, Repr

/-- The run's state: open (pending, running or waiting); cancelled directly;
cancelled cooperatively (the cancellation request was delivered to the
workflow, which then closed the run); or closed another way (completed,
failed or terminated). -/
inductive RunState where
  | open
  | cancelled
  | cooperativelyCancelled
  | closed
  deriving DecidableEq, Repr

/-- Who holds a task, under which attempt, until when. -/
structure Lease where
  owner : WorkerId
  attempt : Nat
  expires : Nat
  /-- The token of the registration that claimed the task. -/
  token : Nat
  deriving DecidableEq, Repr

inductive Status where
  | ready
  /-- An activity reserved for its worker, not yet admitted. -/
  | provisional (lease : Lease)
  | leased (lease : Lease)
  | closed
  deriving DecidableEq, Repr

structure Task where
  kind : Kind
  /-- Attempts handed out so far. -/
  attempt : Nat
  status : Status
  /-- Whether Avro JSON can carry the task's payload. -/
  avroJsonPayload : Bool
  /-- An activity whose cancellation policy is abandon. -/
  abandon : Bool := false
  /-- Whether an activity execution has left `pending` for `running` (`started_at`
  recorded). A retry returns the execution to `pending`. -/
  started : Bool := false
  /-- Whether the activity's retry policy allows an attempt after a lost or
  failed one. Without a policy it doesn't. -/
  retryable : Bool := true
  deriving DecidableEq, Repr

structure Worker where
  token : Nat
  /-- Accepts only Avro JSON payloads. -/
  strictAvroJson : Bool
  deriving DecidableEq, Repr

structure State where
  clock : Nat
  /-- Lease length in seconds. -/
  ttl : Nat
  /-- The next registration token; every token issued so far is smaller. -/
  nextToken : Nat
  workers : WorkerId → Option Worker
  tasks : TaskId → Option Task
  /-- Every settled attempt, in order. -/
  settled : List (TaskId × Nat)
  /-- The run the tasks belong to. -/
  run : RunState := .open

/-- What a worker presents with a lease request. -/
structure Claim where
  task : TaskId
  owner : WorkerId
  token : Nat
  attempt : Nat
  deriving DecidableEq, Repr

inductive Op where
  | register (worker : WorkerId) (strictAvroJson : Bool)
  /-- A poll that the Server answers with `task`. With `admission`, an
  activity is reserved rather than leased. -/
  | poll (worker : WorkerId) (task : TaskId) (admission : Bool)
  | admit (claim : Claim)
  | release (claim : Claim)
  | heartbeat (claim : Claim)
  | complete (claim : Claim)
  /-- A failed attempt; with `retry` the task is ready for another attempt if
  it may retry. -/
  | fail (claim : Claim) (retry : Bool)
  | advance (seconds : Nat)
  | expire (task : TaskId)
  /-- The run is cancelled directly or cooperatively, or closed another way. -/
  | closeRun (to : RunState)
  deriving Repr

inductive Refusal where
  | workerNotRegistered
  | taskNotFound
  | taskNotReady
  | notProvisional
  | notLeased
  | leaseExpired
  | ownerMismatch
  | attemptMismatch
  | credentialMismatch
  | payloadNotAvroJson
  | notExpired
  | runClosed
  | runNotOpen
  deriving DecidableEq, Repr

inductive Encoding where
  | binary
  | avroJson
  deriving DecidableEq, Repr

inductive Outcome where
  | registered (token : Nat)
  | delivered (attempt : Nat) (encoding : Encoding) (provisional : Bool := false)
  | accepted
  | refused (reason : Refusal)
  deriving DecidableEq, Repr

def update {α : Type} (f : Nat → Option α) (k : Nat) (v : α) : Nat → Option α :=
  fun k' => if k' = k then some v else f k'

/-- The lease a status holds, provisional or admitted. -/
def Status.lease? : Status → Option Lease
  | .provisional l => some l
  | .leased l => some l
  | _ => none

/-- Whether a run in state `r` still lets `t`'s lease act: an open run, or a
cooperatively cancelled run's activity with abandon authority. -/
def Task.runAllows (t : Task) (r : RunState) : Bool :=
  r == .open || (r == .cooperativelyCancelled && t.kind == .activity && t.abandon)

/-- Closing a run to `r` cancels each task whose lease `r` no longer allows. -/
def closeTask (r : RunState) (t : Task) : Task :=
  if t.runAllows r then t else { t with status := .closed }

/-- Whether `t` is an admitted activity attempt that `token`'s registration
claimed. That registration may report the attempt after its worker registered
again. -/
def Task.claimedBy (t : Task) (token : Nat) : Bool :=
  match t.status with
  | .leased l => t.kind == .activity && l.token == token
  | _ => false

/-- The fence every lease request passes: the task's run still allows its
lease, the named owner holds the lease under the named attempt, presents its
current registration token or the one that claimed this activity attempt, and
the lease has not expired. -/
def authorize (s : State) (c : Claim) (t : Task) (l : Lease) : Option Refusal :=
  if !t.runAllows s.run then some .runClosed
  else if s.clock ≥ l.expires then some .leaseExpired
  else if l.owner ≠ c.owner then some .ownerMismatch
  else if l.attempt ≠ c.attempt then some .attemptMismatch
  else if (s.workers c.owner).map (·.token) ≠ some c.token && !t.claimedBy c.token then some .credentialMismatch
  else none

/-- Whether the task may run again after an attempt that was lost or failed:
a workflow task always, an activity if its retry policy allows it. -/
def Task.mayRetry (t : Task) : Bool :=
  t.kind == .workflow || t.retryable

/-- What losing its lease makes of a task. A provisional delivery ran nothing,
so it is ready again. An admitted attempt is spent: the task is ready for
another one only if it may retry. -/
def loseLease (t : Task) : Task :=
  match t.status with
  | .provisional _ => { t with status := .ready }
  | .leased _ => if t.mayRetry then { t with status := .ready, started := false } else { t with status := .closed }
  | _ => t

/-- A registration takes back the workflow tasks and provisional deliveries
the replaced process held. An admitted activity attempt keeps its lease. -/
def releaseReplaced (w : WorkerId) (t : Task) : Task :=
  match t.status with
  | .provisional l => if l.owner = w then loseLease t else t
  | .leased l => if t.kind = .workflow ∧ l.owner = w then loseLease t else t
  | _ => t

def encodingFor (worker : Worker) : Encoding :=
  if worker.strictAvroJson then .avroJson else .binary

/-- Whether a poll may take the task: ready, or a workflow task whose lease
expired (the Server's candidates lease those again). -/
def claimable (s : State) (t : Task) : Bool :=
  match t.status with
  | .ready => true
  | .leased l => t.kind == .workflow && s.clock ≥ l.expires
  | _ => false

def settle (s : State) (c : Claim) (t : Task) (next : Status) (started : Bool := t.started) : State × Outcome :=
  ({ s with tasks := (update s.tasks c.task { t with status := next, started := started }),
            settled := s.settled ++ [(c.task, c.attempt)] }, .accepted)

/-- One serialized transition. A refusal leaves the state unchanged. -/
def step (s : State) : Op → State × Outcome
  | .register w strict =>
    ({ s with nextToken := s.nextToken + 1,
              workers := update s.workers w ⟨s.nextToken, strict⟩,
              tasks := fun k => (s.tasks k).map (releaseReplaced w) },
     .registered s.nextToken)
  | .poll w k admission =>
    match s.workers w, s.tasks k with
    | none, _ => (s, .refused .workerNotRegistered)
    | _, none => (s, .refused .taskNotFound)
    | some worker, some t =>
      if !t.runAllows s.run then (s, .refused .runClosed)
      else if !claimable s t then (s, .refused .taskNotReady)
      else if worker.strictAvroJson && !t.avroJsonPayload then (s, .refused .payloadNotAvroJson)
      else
        let l : Lease := ⟨w, t.attempt + 1, s.clock + s.ttl, worker.token⟩
        let provisional := admission && t.kind == .activity && s.run == .open && !t.started
        let status := if provisional then Status.provisional l else .leased l
        let started := if provisional then t.started else true
        ({ s with tasks := (update s.tasks k { t with attempt := t.attempt + 1, status := status, started := started }) },
         .delivered (t.attempt + 1) (encodingFor worker) provisional)
  | .admit c =>
    match s.tasks c.task with
    | none => (s, .refused .taskNotFound)
    | some t =>
      if s.run != .open then (s, .refused .runClosed)
      else match t.status with
      | .provisional l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => ({ s with tasks := (update s.tasks c.task
                      { t with status := .leased ⟨l.owner, l.attempt, s.clock + s.ttl, l.token⟩, started := true }) }, .accepted)
      | _ => (s, .refused .notProvisional)
  | .release c =>
    match s.tasks c.task with
    | none => (s, .refused .taskNotFound)
    | some t =>
      if s.run != .open then (s, .refused .runClosed)
      else match t.status with
      | .provisional l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => ({ s with tasks := (update s.tasks c.task { t with status := .ready }) }, .accepted)
      | _ => (s, .refused .notProvisional)
  | .heartbeat c =>
    match s.tasks c.task with
    | none => (s, .refused .taskNotFound)
    | some t =>
      match t.status with
      | .leased l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => ({ s with tasks := (update s.tasks c.task
                      { t with status := .leased ⟨l.owner, l.attempt, s.clock + s.ttl, l.token⟩ }) }, .accepted)
      | _ => (s, .refused .notLeased)
  | .complete c =>
    match s.tasks c.task with
    | none => (s, .refused .taskNotFound)
    | some t =>
      match t.status with
      | .leased l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => settle s c t .closed
      | _ => (s, .refused .notLeased)
  | .fail c retry =>
    match s.tasks c.task with
    | none => (s, .refused .taskNotFound)
    | some t =>
      match t.status with
      | .leased l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => settle s c t (if retry && t.mayRetry then .ready else .closed) (if retry && t.mayRetry then false else t.started)
      | _ => (s, .refused .notLeased)
  | .advance n => ({ s with clock := s.clock + n }, .accepted)
  | .expire k =>
    match s.tasks k with
    | none => (s, .refused .taskNotFound)
    | some t =>
      match t.status.lease? with
      | some l =>
        if s.clock ≥ l.expires then ({ s with tasks := (update s.tasks k (loseLease t)) }, .accepted)
        else (s, .refused .notExpired)
      | none => (s, .refused .notLeased)
  | .closeRun to =>
    if s.run != .open || to == .open then (s, .refused .runNotOpen)
    else ({ s with run := to, tasks := fun k => (s.tasks k).map (closeTask to) }, .accepted)

/-- Runs a sequence of requests, collecting each outcome. -/
def run (s : State) : List Op → State × List Outcome
  | [] => (s, [])
  | op :: ops =>
    let (s', o) := step s op
    let (s'', os) := run s' ops
    (s'', o :: os)

end DurableWorkflow.Lease
