/-!
# Extended lease lifecycle: cooperative cancel handshake, sessions, delivery offers, query/update/local tasks, and sweeps

Closes the omissions documented in `docs/formal-verification.md` for
`DurableWorkflow.Lease`:

* **Cooperative cancellation handshake:** a run transitions `open` →
  `cancelRequested (deadline)` → `cancelDelivered` → `cooperativelyCancelled`.
  Only `cooperativelyCancelled` (which requires the request to have been
  delivered to the workflow before closing) grants abandon authority to
  activities with `abandon = true` (Server #971). Direct cancellation and
  sweep-enforced cleanup deadline expiry (`timedOut`) grant no abandon
  authority.
* **Extended task kinds and delivery offers:** models `workflow`, `activity`,
  `localActivity`, `query`, and `updateValidation` tasks, including provisional
  delivery offers (`offered → admitted | released | expired`).
* **Worker sessions:** models single-owner session creation, reuse, heartbeat,
  per-worker concurrent-session limits, permanent closure (`closed` is never
  reacquired), lease/TTL expiry, and orphaning on holder deregistration.
* **Replaced registrations:** registering again leaves an admitted activity
  attempt with its lease, and the token that claimed it can still report it.
  Deregistering ends only the attempts the ending registration claimed; one
  left over from an earlier registration keeps its lease
  (`activity_registrations.rs`, Server #2033).
* **Background sweeps:** an explicit `sweep` step expires overdue leases,
  enforces expired cancellation cleanup deadlines, and marks expired sessions.
-/

namespace DurableWorkflow.LeaseExtended

abbrev WorkerId := Nat
abbrev TaskId := Nat
abbrev SessionId := Nat

inductive TaskKind where
  | workflow
  | activity
  | localActivity
  | query
  | updateValidation
  deriving DecidableEq, Repr

/-- Full cooperative cancellation handshake states for a run. -/
inductive CancelStage where
  | running
  /-- Cancellation requested with a cleanup deadline; not yet delivered. -/
  | cancelRequested (deadline : Nat)
  /-- Cancellation request delivered to a workflow task; awaiting close. -/
  | cancelDelivered (deadline : Nat)
  /-- Workflow closed cooperatively after receiving cancellation. -/
  | cooperativelyCancelled
  /-- Direct cancel or terminated/completed without cooperative handshake. -/
  | closedDirect
  /-- Background sweep enforced an expired cleanup deadline. -/
  | cleanupTimedOut
  deriving DecidableEq, Repr

def CancelStage.isClosed : CancelStage → Bool
  | .cooperativelyCancelled | .closedDirect | .cleanupTimedOut => true
  | _ => false

def CancelStage.allowsAbandon : CancelStage → Bool
  | .cooperativelyCancelled => true
  | _ => false

structure Lease where
  owner : WorkerId
  attempt : Nat
  expires : Nat
  /-- The token of the registration that claimed the task. -/
  token : Nat
  deriving DecidableEq, Repr

inductive TaskStatus where
  | ready
  | offered (lease : Lease)
  | leased (lease : Lease)
  | closed
  deriving DecidableEq, Repr

def TaskStatus.lease? : TaskStatus → Option Lease
  | .offered l | .leased l => some l
  | _ => none

structure Task where
  kind : TaskKind
  attempt : Nat
  status : TaskStatus
  abandon : Bool := false
  deriving DecidableEq, Repr

def Task.runAllows (t : Task) (stage : CancelStage) : Bool :=
  !stage.isClosed || (stage.allowsAbandon && t.kind == .activity && t.abandon)

/-- Whether `t` is an admitted activity attempt that `token`'s registration
claimed. -/
def Task.claimedBy (t : Task) (token : Nat) : Bool :=
  match t.status with
  | .leased l => t.kind == .activity && l.token == token
  | _ => false

inductive SessionStatus where
  | active (owner : WorkerId) (leaseExpires : Nat) (ttlExpires : Nat)
  | expired
  | orphaned
  | closed
  deriving DecidableEq, Repr

structure Worker where
  token : Nat
  maxSessions : Nat
  deriving DecidableEq, Repr

structure Claim where
  task : TaskId
  owner : WorkerId
  token : Nat
  attempt : Nat
  deriving DecidableEq, Repr

structure State where
  clock : Nat
  ttl : Nat
  nextToken : Nat
  stage : CancelStage
  workers : WorkerId → Option Worker
  tasks : TaskId → Option Task
  sessions : List (SessionId × SessionStatus)
  settled : List (TaskId × Nat)

def update {α : Type} (f : Nat → Option α) (k : Nat) (v : α) : Nat → Option α :=
  fun k' => if k' = k then some v else f k'

def removeWorker (f : WorkerId → Option Worker) (w : WorkerId) : WorkerId → Option Worker :=
  fun w' => if w' = w then none else f w'

def activeSessionCount (sessions : List (SessionId × SessionStatus)) (clock : Nat) (w : WorkerId) : Nat :=
  (sessions.filter fun (_, st) =>
    match st with
    | .active owner leaseExp ttlExp => owner == w && clock < leaseExp && clock < ttlExp
    | _ => false).length

def setSession (sessions : List (SessionId × SessionStatus)) (sid : SessionId) (st : SessionStatus) :
    List (SessionId × SessionStatus) :=
  if sessions.any (fun p => p.1 == sid) then
    sessions.map fun (k, v) => if k == sid then (k, st) else (k, v)
  else
    sessions ++ [(sid, st)]

def expireSessionAt (clock : Nat) : SessionStatus → SessionStatus
  | .active owner leaseExp ttlExp =>
    if clock ≥ leaseExp || clock ≥ ttlExp then .expired else .active owner leaseExp ttlExp
  | other => other

def orphanSessionFor (w : WorkerId) : SessionStatus → SessionStatus
  | .active owner leaseExp ttlExp =>
    if owner = w then .orphaned else .active owner leaseExp ttlExp
  | other => other

def authorize (s : State) (c : Claim) (t : Task) (l : Lease) : Option String :=
  if !t.runAllows s.stage then some "run_closed"
  else if s.clock ≥ l.expires then some "lease_expired"
  else if l.owner ≠ c.owner then some "owner_mismatch"
  else if l.attempt ≠ c.attempt then some "attempt_mismatch"
  else if (s.workers c.owner).map (·.token) ≠ some c.token && !t.claimedBy c.token then some "credential_mismatch"
  else none

/-- Ending or replacing `w`'s registration takes back what `w` holds, except
an admitted activity attempt that `ending` (the registration being ended, if
any) did not claim. -/
def takeBack (w : WorkerId) (ending : Option Nat) (t : Task) : Task :=
  match t.status with
  | .offered l => if l.owner = w then { t with status := .ready } else t
  | .leased l =>
    if l.owner = w ∧ (t.kind ≠ .activity ∨ some l.token = ending) then { t with status := .ready } else t
  | _ => t

def closeTaskFor (stage : CancelStage) (t : Task) : Task :=
  if t.runAllows stage then t else { t with status := .closed }

def sweepTask (clock : Nat) (stage : CancelStage) (t : Task) : Task :=
  let t := closeTaskFor stage t
  match t.status.lease? with
  | some l => if clock ≥ l.expires then { t with status := .ready } else t
  | none => t

def sweepStage (clock : Nat) : CancelStage → CancelStage
  | .cancelRequested deadline => if clock ≥ deadline then .cleanupTimedOut else .cancelRequested deadline
  | .cancelDelivered deadline => if clock ≥ deadline then .cleanupTimedOut else .cancelDelivered deadline
  | other => other

inductive Op where
  | registerWorker (w : WorkerId) (maxSessions : Nat)
  | deregisterWorker (w : WorkerId)
  | offerTask (w : WorkerId) (task : TaskId) (provisional : Bool)
  | admitOffer (c : Claim)
  | releaseOffer (c : Claim)
  | completeTask (c : Claim)
  | requestCancel (cleanupTimeout : Nat)
  | deliverCancel
  | closeCooperatively
  | closeDirect
  | createSession (w : WorkerId) (sid : SessionId) (leaseSeconds ttlSeconds : Nat)
  | heartbeatSession (w : WorkerId) (sid : SessionId) (leaseSeconds : Nat)
  | closeSession (w : WorkerId) (sid : SessionId)
  | advance (seconds : Nat)
  | sweep
  deriving DecidableEq, Repr

inductive Outcome where
  | registered (token : Nat)
  | delivered (attempt : Nat) (provisional : Bool)
  | accepted
  | sessionCreated
  | sessionReused
  | sessionReacquired
  | sessionClosed
  | sessionAlreadyClosed
  | refused (reason : String)
  deriving DecidableEq, Repr

def step (s : State) : Op → State × Outcome
  | .registerWorker w maxSessions =>
    let tok := s.nextToken
    let tasks := fun k => (s.tasks k).map (takeBack w none)
    ({ s with
        nextToken := tok + 1,
        workers := update s.workers w ⟨tok, maxSessions⟩,
        tasks }, .registered tok)
  | .deregisterWorker w =>
    let tasks := fun k => (s.tasks k).map (takeBack w ((s.workers w).map (·.token)))
    let sessions := s.sessions.map fun (sid, st) => (sid, orphanSessionFor w st)
    ({ s with workers := removeWorker s.workers w, tasks, sessions }, .accepted)
  | .offerTask w k provisional =>
    match s.workers w, s.tasks k with
    | none, _ => (s, .refused "worker_not_registered")
    | _, none => (s, .refused "task_not_found")
    | some worker, some t =>
      if !t.runAllows s.stage then (s, .refused "run_closed")
      else match t.status with
      | .ready =>
        let l : Lease := ⟨w, t.attempt + 1, s.clock + s.ttl, worker.token⟩
        let useOffer := provisional && t.kind == .activity && !s.stage.isClosed
        let st := if useOffer then TaskStatus.offered l else .leased l
        ({ s with tasks := update s.tasks k { t with attempt := t.attempt + 1, status := st } },
         .delivered (t.attempt + 1) useOffer)
      | _ => (s, .refused "task_not_ready")
  | .admitOffer c =>
    match s.tasks c.task with
    | none => (s, .refused "task_not_found")
    | some t =>
      if s.stage.isClosed then (s, .refused "run_closed")
      else match t.status with
      | .offered l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none =>
          ({ s with tasks := (update s.tasks c.task
              { t with status := .leased ⟨l.owner, l.attempt, s.clock + s.ttl, l.token⟩ }) }, .accepted)
      | _ => (s, .refused "not_offered")
  | .releaseOffer c =>
    match s.tasks c.task with
    | none => (s, .refused "task_not_found")
    | some t =>
      if s.stage.isClosed then (s, .refused "run_closed")
      else match t.status with
      | .offered l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none => ({ s with tasks := update s.tasks c.task { t with status := .ready } }, .accepted)
      | _ => (s, .refused "not_offered")
  | .completeTask c =>
    match s.tasks c.task with
    | none => (s, .refused "task_not_found")
    | some t =>
      match t.status with
      | .leased l =>
        match authorize s c t l with
        | some r => (s, .refused r)
        | none =>
          ({ s with
              tasks := update s.tasks c.task { t with status := .closed },
              settled := s.settled ++ [(c.task, c.attempt)] }, .accepted)
      | _ => (s, .refused "not_leased")
  | .requestCancel cleanupTimeout =>
    match s.stage with
    | .running => ({ s with stage := .cancelRequested (s.clock + cleanupTimeout) }, .accepted)
    | _ => (s, .refused "cancel_not_open")
  | .deliverCancel =>
    match s.stage with
    | .cancelRequested deadline =>
      if s.clock ≥ deadline then (s, .refused "cleanup_deadline_expired")
      else ({ s with stage := .cancelDelivered deadline }, .accepted)
    | _ => (s, .refused "cancel_not_requested")
  | .closeCooperatively =>
    match s.stage with
    | .cancelDelivered _ =>
      let stage := CancelStage.cooperativelyCancelled
      ({ s with stage, tasks := fun k => (s.tasks k).map (closeTaskFor stage) }, .accepted)
    | _ => (s, .refused "cancel_not_delivered")
  | .closeDirect =>
    if s.stage.isClosed then (s, .refused "run_already_closed")
    else
      let stage := CancelStage.closedDirect
      ({ s with stage, tasks := fun k => (s.tasks k).map (closeTaskFor stage) }, .accepted)
  | .createSession w sid leaseSeconds ttlSeconds =>
    match s.workers w with
    | none => (s, .refused "worker_not_registered")
    | some worker =>
      let cur := (s.sessions.lookup sid).map (expireSessionAt s.clock)
      match cur with
      | some .closed => (s, .refused "session_closed")
      | some (.active owner _ ttlExp) =>
        if owner = w then
          let next := SessionStatus.active w (s.clock + leaseSeconds) ttlExp
          ({ s with sessions := setSession s.sessions sid next }, .sessionReused)
        else (s, .refused "session_owned_by_another_worker")
      | some .expired | some .orphaned =>
        if worker.maxSessions > 0 && activeSessionCount s.sessions s.clock w ≥ worker.maxSessions then
          (s, .refused "max_concurrent_worker_sessions")
        else
          let next := SessionStatus.active w (s.clock + leaseSeconds) (s.clock + ttlSeconds)
          ({ s with sessions := setSession s.sessions sid next }, .sessionReacquired)
      | none =>
        if worker.maxSessions > 0 && activeSessionCount s.sessions s.clock w ≥ worker.maxSessions then
          (s, .refused "max_concurrent_worker_sessions")
        else
          let next := SessionStatus.active w (s.clock + leaseSeconds) (s.clock + ttlSeconds)
          ({ s with sessions := setSession s.sessions sid next }, .sessionCreated)
  | .heartbeatSession w sid leaseSeconds =>
    match s.workers w with
    | none => (s, .refused "worker_not_registered")
    | some _ =>
      match (s.sessions.lookup sid).map (expireSessionAt s.clock) with
      | some (.active owner _ ttlExp) =>
        if owner = w then
          let next := SessionStatus.active w (s.clock + leaseSeconds) ttlExp
          ({ s with sessions := setSession s.sessions sid next }, .accepted)
        else (s, .refused "session_owner_mismatch")
      | some .closed => (s, .refused "session_closed")
      | some .expired => (s, .refused "session_expired")
      | some .orphaned => (s, .refused "session_orphaned")
      | none => (s, .refused "session_not_found")
  | .closeSession w sid =>
    match s.sessions.lookup sid with
    | none => (s, .refused "session_not_found")
    | some .closed => (s, .sessionAlreadyClosed)
    | some (.active owner _ _) =>
      if owner = w then
        ({ s with sessions := setSession s.sessions sid .closed }, .sessionClosed)
      else (s, .refused "session_owner_mismatch")
    | some _ =>
      ({ s with sessions := setSession s.sessions sid .closed }, .sessionClosed)
  | .advance n => ({ s with clock := s.clock + n }, .accepted)
  | .sweep =>
    let stage := sweepStage s.clock s.stage
    let tasks := fun k => (s.tasks k).map (sweepTask s.clock stage)
    let sessions := s.sessions.map fun (sid, st) => (sid, expireSessionAt s.clock st)
    ({ s with stage, tasks, sessions }, .accepted)

def run : State → List Op → List (Op × Outcome) × State
  | s, [] => ([], s)
  | s, op :: ops =>
    let (s', o) := step s op
    let (rest, final) := run s' ops
    ((op, o) :: rest, final)

end DurableWorkflow.LeaseExtended
