/-!
# Staged workflow patches

A workflow change is rolled out per task queue in two steps
(`src/runtime/staged_patch_rollouts.rs`, `src/runtime/workflow_turns.rs`):

* An operator *stages* a change id. It starts inactive: a run that reaches
  the change records version `-1`, the old code path.
* The operator *activates* it, which the Server allows only while the
  change is *ready*: the queue has live workflow workers and every one of
  them declares the change id. Runs then record version `1`.

A workflow task claim freezes the queue's patch states. A version marker for
a staged change is refused when the run already holds one for that change or
when the change is unready now. Otherwise its version must be `-1` if the
change was inactive at the claim, and `1` only if it was active both at the
claim and now. The Server delivers a run's task only to a worker that
declares every staged change the run has recorded.

This model abstracts one run on one queue, and each request to one
transition. Worker liveness is explicit (`retire`). It does not model a
worker's refusal of an unsupported patch, an open turn kept by another
writer, or markers for changes that were never staged (the Server records
those as ordinary markers and they do not gate delivery).
-/

namespace DurableWorkflow.Versioning

abbrev WorkerId := Nat
abbrev PatchId := String

/-- A staged change's rollout: inactive or active. -/
abbrev Rollout := PatchId → Option Bool

inductive PatchState where
  | unready | inactive | active
  deriving DecidableEq, Repr

structure State where
  /-- Live workflow workers on the queue and the change ids each declares. -/
  workers : List (WorkerId × List PatchId)
  rollout : Rollout
  /-- The worker holding the run's task and the states frozen at its claim. -/
  claim : Option (WorkerId × (PatchId → Option PatchState))
  /-- The staged markers the run has recorded, oldest first. -/
  markers : List (PatchId × Int)

inductive Op where
  | register (w : WorkerId) (declared : List PatchId)
  /-- The worker leaves the live cohort (deregistered or stale). -/
  | retire (w : WorkerId)
  | stage (p : PatchId)
  | activate (p : PatchId)
  | poll (w : WorkerId)
  /-- The holder completes its turn recording a marker for `p`. -/
  | record (w : WorkerId) (p : PatchId) (version : Int)
  /-- The holder completes its turn with no marker. -/
  | finish (w : WorkerId)

inductive Outcome where
  | ok
  | alreadyStaged | alreadyActive | notStaged | unready
  | delivered | noTask | notReplayable
  | notHolder | alreadyRecorded | markerMismatch | unstagedMarker
  deriving DecidableEq, Repr

def declares (s : State) (w : WorkerId) (p : PatchId) : Bool :=
  match s.workers.lookup w with
  | some ids => ids.contains p
  | none => false

/-- Every live worker declares `p`, and there is at least one. -/
def ready (s : State) (p : PatchId) : Bool :=
  !s.workers.isEmpty && s.workers.all fun (_, ids) => ids.contains p

def patchState (s : State) (p : PatchId) : Option PatchState :=
  (s.rollout p).map fun active =>
    if !ready s p then .unready else if active then .active else .inactive

/-- The worker can replay every staged change the run has recorded. -/
def replayable (s : State) (w : WorkerId) : Bool :=
  s.markers.all fun (p, _) => declares s w p

def setRollout (r : Rollout) (p : PatchId) (v : Bool) : Rollout :=
  fun q => if q = p then some v else r q

/-- A marker's validation: the version it must have, or a refusal. -/
def markerVersion (current frozen : Option PatchState) : Except Outcome (Option Int) :=
  match current, frozen with
  | none, none => .ok none
  | some .unready, _ => .error .unready
  | some .inactive, some .inactive => .ok (some (-1))
  | some .active, some .inactive => .ok (some (-1))
  | some .active, some .active => .ok (some 1)
  | _, _ => .error .unready

def step (s : State) : Op → State × Outcome
  | .register w declared =>
    -- Registering again returns the task the replaced process held.
    let claim := match s.claim with
      | some (h, frozen) => if h = w then none else some (h, frozen)
      | none => none
    ({ s with workers := (w, declared) :: s.workers.filter (·.1 != w), claim }, .ok)
  | .retire w => ({ s with workers := s.workers.filter (·.1 != w) }, .ok)
  | .stage p =>
    match s.rollout p with
    | some _ => (s, .alreadyStaged)
    | none => ({ s with rollout := setRollout s.rollout p false }, .ok)
  | .activate p =>
    match s.rollout p with
    | none => (s, .notStaged)
    | some true => (s, .alreadyActive)
    | some false =>
      if ready s p then ({ s with rollout := setRollout s.rollout p true }, .ok) else (s, .unready)
  | .poll w =>
    match s.claim with
    | some _ => (s, .noTask)
    | none =>
      if (s.workers.lookup w).isNone then (s, .noTask)
      else if !replayable s w then (s, .notReplayable)
      else ({ s with claim := some (w, patchState s) }, .delivered)
  | .record w p version =>
    match s.claim with
    | some (h, frozen) =>
      if h != w then (s, .notHolder)
      else if s.markers.any (·.1 == p) then (s, .alreadyRecorded)
      else match markerVersion (patchState s p) (frozen p) with
        | .error e => (s, e)
        | .ok none => ({ s with claim := none }, .unstagedMarker)
        | .ok (some v) =>
          if v = version then ({ s with claim := none, markers := s.markers ++ [(p, v)] }, .ok)
          else (s, .markerMismatch)
    | none => (s, .notHolder)
  | .finish w =>
    match s.claim with
    | some (h, _) => if h != w then (s, .notHolder) else ({ s with claim := none }, .ok)
    | none => (s, .notHolder)

def run : State → List Op → List (Op × Outcome) × State
  | s, [] => ([], s)
  | s, op :: ops =>
    let (s', outcome) := step s op
    let (rest, final) := run s' ops
    ((op, outcome) :: rest, final)

def initial : State := ⟨[], fun _ => none, none, []⟩

end DurableWorkflow.Versioning
