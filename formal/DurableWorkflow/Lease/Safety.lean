import DurableWorkflow.Lease.Model

/-!
# Lease and fence safety

* `only_holder_acts`: a request on a lease that is not refused was made by
  the lease's current holder, with the current attempt, before the lease
  expired. It presented the holder's current registration token, or the token
  that claimed this admitted activity attempt. Settling and renewing need an
  admitted lease (`settles_need_admission`).
* `refusal_changes_nothing`.
* `at_most_once`: in any sequence of requests, each attempt of each task
  settles at most once.
* `stale_attempt_refused`, `expired_lease_refused`: an earlier attempt or an
  expired lease never settles or renews.
* `rotated_token_refused`: a token that isn't the worker's current one is
  refused for everything except the live activity attempt it claimed
  (`Claimed`). In particular it never acts on a workflow task or a provisional
  delivery (`rotated_token_refused_unless_activity`).
* `claimed_attempt_survives_registration`: that one exception is granted. A
  live admitted activity attempt can still be completed with the token that
  claimed it, and with the new one, after its worker registers again
  (Server #2033).
* `spent_attempt_never_redelivered`: once the only attempt a retry policy
  allows has started, no sequence of requests, lost leases and registrations
  delivers the activity again.
* `strict_worker_never_gets_binary`.
* `closed_run_refuses`: once the run is completed, failed, terminated or
  cancelled directly, every lease request on its tasks is refused.
* `cancelled_run_refuses_unless_abandoned`: once the run is cancelled
  cooperatively, every lease request is refused except on an activity with
  abandon authority (Server #971), which still passes only the ordinary fence.
* `closed_run_delivers_nothing`: a poll delivers nothing from a run that no
  longer allows the task.
* `run_stays_closed`, `closed_run_never_settles`,
  `cancelled_run_never_settles_unabandoned`: once a run leaves `open`, it stays
  closed across every later transition; a completed, failed, terminated or
  directly cancelled run never settles another attempt, and a cooperatively
  cancelled run never settles a task without abandon authority.
-/

namespace DurableWorkflow.Lease

/-- The claim a lease request carries. -/
def Op.claim? : Op → Option Claim
  | .admit c | .release c | .heartbeat c | .complete c | .fail c _ => some c
  | _ => none

/-- The claim of a request that settles an attempt. -/
def Op.settles? : Op → Option Claim
  | .complete c | .fail c _ => some c
  | _ => none

/-- The claim of a request that settles or renews a lease. -/
def Op.settlesOrRenews? : Op → Option Claim
  | .heartbeat c | .complete c | .fail c _ => some c
  | _ => none

def Outcome.isRefused : Outcome → Bool
  | .refused _ => true
  | _ => false

/-- `c`'s owner holds the named lease of `c.task` under `c.attempt`, presents
its current registration token or the one that claimed this admitted activity
attempt, and the lease is live. -/
def Holds (s : State) (c : Claim) (t : Task) (l : Lease) : Prop :=
  l.owner = c.owner ∧ l.attempt = c.attempt ∧
    ((s.workers c.owner).map (·.token) = some c.token ∨ t.claimedBy c.token = true) ∧
    s.clock < l.expires ∧ t.runAllows s.run = true

theorem authorize_none {s : State} {c : Claim} {t : Task} {l : Lease} (h : authorize s c t l = none) : Holds s c t l := by
  unfold authorize at h
  split at h; · cases h
  split at h; · cases h
  split at h; · cases h
  split at h; · cases h
  split at h; · cases h
  rename_i hrun hexp howner hattempt hcred
  refine ⟨by simpa using howner, by simpa using hattempt, ?_, by omega, by simpa using hrun⟩
  by_cases hcur : (s.workers c.owner).map (·.token) = some c.token
  · exact .inl hcur
  · exact .inr (by simpa [hcur] using hcred)

/-! ## Only the holder acts -/

/-- A lease request that passes is one whose task has a lease the claim
authorizes. -/
theorem claim_passes {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hok : (step s op).2.isRefused = false) :
    ∃ t l, s.tasks c.task = some t ∧ authorize s c t l = none ∧
      ((op.settlesOrRenews?.isSome → t.status = .leased l) ∧ t.status.lease? = some l) := by
  cases op with
  | register | poll | advance | expire | closeRun => simp [Op.claim?] at hc
  | admit c' | release c' | heartbeat c' | complete c' | fail c' _ =>
    simp only [Op.claim?, Option.some.injEq] at hc
    subst hc
    cases ht : s.tasks c'.task with
    | none => simp [step, ht, Outcome.isRefused] at hok
    | some t =>
      try (by_cases hopen : (s.run != .open) = true; · simp [step, ht, hopen, Outcome.isRefused] at hok)
      cases hst : t.status with
      | ready => simp_all [step, Outcome.isRefused]
      | closed => simp_all [step, Outcome.isRefused]
      | provisional l =>
        cases ha : authorize s c' t l with
        | some r => simp_all [step, Outcome.isRefused]
        | none =>
          refine ⟨t, l, rfl, ha, fun hs => ?_, by simp [hst, Status.lease?]⟩
          simp_all [step, Outcome.isRefused, Op.settlesOrRenews?]
      | leased l =>
        cases ha : authorize s c' t l with
        | some r => simp_all [step, Outcome.isRefused]
        | none => exact ⟨t, l, rfl, ha, fun _ => hst, by simp [hst, Status.lease?]⟩

/-- **Only the current holder acts.** -/
theorem only_holder_acts {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hok : (step s op).2.isRefused = false) :
    ∃ t l, s.tasks c.task = some t ∧ t.status.lease? = some l ∧ Holds s c t l := by
  obtain ⟨t, l, ht, ha, -, hl⟩ := claim_passes hc hok
  exact ⟨t, l, ht, hl, authorize_none ha⟩

/-- Settling and renewing need an admitted lease: a provisional delivery is
only admitted or released. -/
theorem settles_need_admission {s : State} {op : Op} {c : Claim} (hc : op.settlesOrRenews? = some c)
    (hok : (step s op).2.isRefused = false) :
    ∃ t l, s.tasks c.task = some t ∧ t.status = .leased l ∧ Holds s c t l := by
  have hclaim : op.claim? = some c := by
    cases op <;> simp_all [Op.settlesOrRenews?, Op.claim?]
  obtain ⟨t, l, ht, ha, hleased, -⟩ := claim_passes hclaim hok
  exact ⟨t, l, ht, hleased (by simp [hc]), authorize_none ha⟩

theorem refusal_changes_nothing {s : State} {op : Op} (h : (step s op).2.isRefused = true) :
    (step s op).1 = s := by
  cases op with
  | register => simp [step, Outcome.isRefused] at h
  | advance => simp [step, Outcome.isRefused] at h
  | poll w k admission =>
    simp only [step] at h ⊢
    cases hw : s.workers w <;> cases hk : s.tasks k <;> simp_all
    split <;> simp_all [Outcome.isRefused]
    split <;> simp_all
    split <;> simp_all
  | closeRun to =>
    simp only [step] at h ⊢
    split <;> simp_all [Outcome.isRefused]
  | expire k =>
    simp only [step] at h ⊢
    cases hk : s.tasks k <;> simp_all
    rename_i t
    cases hl : t.status.lease? <;> simp_all
    split <;> simp_all [Outcome.isRefused]
  | admit c | release c =>
    simp only [step] at h ⊢
    cases ht : s.tasks c.task <;> simp_all
    rename_i t
    split <;> simp_all
    cases hst : t.status with
    | provisional l => cases ha : authorize s c t l <;> simp_all [Outcome.isRefused]
    | _ => simp_all
  | heartbeat c | complete c | fail c =>
    simp only [step] at h ⊢
    cases ht : s.tasks c.task <;> simp_all
    rename_i t
    cases hst : t.status <;> simp_all
    all_goals
      rename_i l
      cases ha : authorize s c t l <;> simp_all [Outcome.isRefused, settle]

/-! ## Stale requests -/

/-- A lease held by someone else, or a task with no live lease, refuses. -/
theorem stale_attempt_refused {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    {t : Task} (ht : s.tasks c.task = some t) (hstale : ∀ l, t.status.lease? = some l → l.attempt ≠ c.attempt) :
    (step s op).2.isRefused = true := by
  cases h : (step s op).2.isRefused
  · obtain ⟨t', l, ht', hl, hold⟩ := only_holder_acts hc h
    rw [ht] at ht'; cases ht'
    exact absurd hold.2.1 (hstale l hl)
  · rfl

theorem expired_lease_refused {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    {t : Task} {l : Lease} (ht : s.tasks c.task = some t) (hl : t.status.lease? = some l) (hexp : s.clock ≥ l.expires) :
    (step s op).2.isRefused = true := by
  cases h : (step s op).2.isRefused
  · obtain ⟨t', l', ht', hl', hold⟩ := only_holder_acts hc h
    rw [ht] at ht'; cases ht'
    rw [hl] at hl'; cases hl'
    exact absurd hold.2.2.2.1 (by omega)
  · rfl

/-- Every registration token issued so far is below `nextToken`. -/
def TokensIssued (s : State) : Prop := ∀ w worker, s.workers w = some worker → worker.token < s.nextToken

/-- `c` names a live admitted activity attempt that its own token claimed:
the one thing a replaced registration may still report. -/
def Claimed (s : State) (c : Claim) : Prop :=
  ∃ t l, s.tasks c.task = some t ∧ t.kind = .activity ∧ t.status = .leased l ∧
    l.owner = c.owner ∧ l.attempt = c.attempt ∧ l.token = c.token ∧ s.clock < l.expires ∧ t.runAllows s.run = true

/-- **A token that isn't its worker's current one opens nothing but the
activity attempt it claimed**, whatever the request names and however the
worker came by a newer token. -/
theorem rotated_token_refused {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hrotated : (s.workers c.owner).map (·.token) ≠ some c.token) (hnot : ¬ Claimed s c) :
    (step s op).2.isRefused = true := by
  cases h : (step s op).2.isRefused
  · obtain ⟨t, l, ht, hl, howner, hattempt, hcred, hlive, hrun⟩ := only_holder_acts hc h
    rcases hcred with hcur | hclaimed
    · exact absurd hcur hrotated
    · refine absurd ⟨t, l, ht, ?_, ?_, howner, hattempt, ?_, hlive, hrun⟩ hnot <;>
        (unfold Task.claimedBy at hclaimed; cases hst : t.status <;> simp_all [Status.lease?])
  · rfl

/-- A rotated token never acts on a workflow task, nor on a delivery that was
never admitted. -/
theorem rotated_token_refused_unless_activity {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hrotated : (s.workers c.owner).map (·.token) ≠ some c.token) {t : Task} (ht : s.tasks c.task = some t)
    (hnot : t.kind = .workflow ∨ ∀ l, t.status ≠ .leased l) : (step s op).2.isRefused = true := by
  refine rotated_token_refused hc hrotated ?_
  rintro ⟨t', l, ht', hkind, hst, -⟩
  rw [ht] at ht'; cases ht'
  rcases hnot with hw | hl
  · rw [hkind] at hw; cases hw
  · exact hl l hst

/-- After a worker registers again, a token issued before that is no longer
its current one, so `rotated_token_refused` applies to it. -/
theorem registration_rotates {s : State} {w : WorkerId} {strict : Bool} {c : Claim}
    (howner : c.owner = w) (hold : c.token < s.nextToken) :
    ((step s (.register w strict)).1.workers c.owner).map (·.token) ≠ some c.token := by
  simp [step, update, howner]
  omega

/-- **A live activity attempt survives its worker's registration.** After any
worker registers, a claimed attempt can be completed with the token that
claimed it. If that was its own worker, the new token completes it too. -/
theorem claimed_attempt_survives_registration {s : State} {c : Claim} (h : Claimed s c) (w : WorkerId) (strict : Bool) :
    (step (step s (.register w strict)).1 (.complete c)).2 = .accepted ∧
      (c.owner = w → (step (step s (.register w strict)).1 (.complete { c with token := s.nextToken })).2 = .accepted) := by
  obtain ⟨t, l, ht, hkind, hst, howner, hattempt, htoken, hlive, hrun⟩ := h
  have hkeep : releaseReplaced w t = t := by simp [releaseReplaced, hst, hkind]
  have hlive' : ¬ s.clock ≥ l.expires := by omega
  have hrun' : (step s (.register w strict)).1.run = s.run := rfl
  constructor
  · simp [step, ht, hkeep, hst, authorize, hrun, hlive', howner, hattempt, Task.claimedBy, hkind, htoken, settle]
  · intro hw
    simp [step, ht, hkeep, hst, authorize, hrun, hlive', howner, hattempt, update, hw, settle]

/-- Only registration touches workers and tokens. -/
theorem step_workers (s : State) (op : Op) (h : ∀ v b, op ≠ .register v b) :
    (step s op).1.workers = s.workers ∧ (step s op).1.nextToken = s.nextToken := by
  cases op with
  | register v b => exact absurd rfl (h v b)
  | advance => simp [step]
  | poll w k a =>
    cases hw : s.workers w with
    | none => simp [step, hw]
    | some worker =>
      cases hk : s.tasks k with
      | none => simp [step, hw, hk]
      | some t => simp only [step, hw, hk]; split <;> (try split) <;> (try split) <;> simp
  | expire k =>
    cases hk : s.tasks k with
    | none => simp [step, hk]
    | some t =>
      cases hl : t.status.lease? with
      | none => simp [step, hk, hl]
      | some l => simp only [step, hk, hl]; split <;> simp
  | closeRun to => simp only [step]; split <;> simp
  | admit c | release c =>
    cases ht : s.tasks c.task with
    | none => simp [step, ht]
    | some t =>
      simp only [step, ht]; split
      · simp
      · cases hst : t.status with
        | ready => simp
        | closed => simp
        | provisional l => cases ha : authorize s c t l <;> simp [ha]
        | leased l => simp
  | heartbeat c | complete c | fail c =>
    cases ht : s.tasks c.task with
    | none => simp [step, ht]
    | some t =>
      cases hst : t.status with
      | ready => simp [step, ht, hst]
      | closed => simp [step, ht, hst]
      | provisional l => simp [step, ht, hst]
      | leased l => cases ha : authorize s c t l <;> simp [step, ht, hst, ha, settle]

theorem tokensIssued_step {s : State} (hs : TokensIssued s) (op : Op) : TokensIssued (step s op).1 := by
  intro w worker hw
  by_cases hreg : ∃ v b, op = .register v b
  · obtain ⟨v, b, rfl⟩ := hreg
    simp only [step, update] at hw ⊢
    split at hw
    · cases hw; simp
    · have := hs w worker hw; omega
  · have hsame := step_workers s op (fun v b h => hreg ⟨v, b, h⟩)
    rw [hsame.1] at hw; rw [hsame.2]; exact hs w worker hw

/-! ## At most once -/

/-- The invariant behind at-most-once settlement: a lease's attempt is its
task's current attempt, and every settled attempt is an earlier one, or the
current one of a task no longer leased. -/
def Inv (s : State) : Prop :=
  (∀ k t l, s.tasks k = some t → t.status.lease? = some l → l.attempt = t.attempt) ∧
  (∀ k a, (k, a) ∈ s.settled → ∃ t, s.tasks k = some t ∧ a ≤ t.attempt ∧ (t.status.lease?.isSome → a < t.attempt)) ∧
  s.settled.Nodup

theorem update_eq {α : Type} {f : Nat → Option α} {k k' : Nat} {v : α} :
    update f k v k' = if k' = k then some v else f k' := rfl

theorem loseLease_attempt (t : Task) : (loseLease t).attempt = t.attempt := by
  unfold loseLease; split <;> (try split) <;> rfl

theorem loseLease_kind (t : Task) : (loseLease t).kind = t.kind := by
  unfold loseLease; split <;> (try split) <;> rfl

theorem loseLease_abandon (t : Task) : (loseLease t).abandon = t.abandon := by
  unfold loseLease; split <;> (try split) <;> rfl

/-- A task that lost its lease holds none. -/
theorem loseLease_lease (t : Task) : (loseLease t).status.lease? = none := by
  unfold loseLease; split <;> (try split) <;> simp_all [Status.lease?]

theorem releaseReplaced_attempt (w : WorkerId) (t : Task) : (releaseReplaced w t).attempt = t.attempt := by
  unfold releaseReplaced; split <;> (try split) <;> simp [loseLease_attempt]

theorem releaseReplaced_lease (w : WorkerId) (t : Task) {l : Lease} (h : (releaseReplaced w t).status.lease? = some l) :
    t.status.lease? = some l := by
  unfold releaseReplaced at h; split at h <;> (try split at h) <;> simp_all [loseLease_lease]

theorem closeTask_attempt (r : RunState) (t : Task) : (closeTask r t).attempt = t.attempt := by
  unfold closeTask; split <;> rfl

theorem closeTask_lease (r : RunState) (t : Task) {l : Lease} (h : (closeTask r t).status.lease? = some l) :
    t.status.lease? = some l := by
  unfold closeTask at h; split at h <;> simp_all [Status.lease?]

theorem lease_pollStatus (b : Bool) (l : Lease) :
    (if b then Status.provisional l else .leased l).lease? = some l := by
  cases b <;> rfl

/-- Settling records the attempt; nothing else changes `settled`. -/
theorem step_settled (s : State) (op : Op) :
    (step s op).1.settled = s.settled ++
      (match op.settles?, (step s op).2 with
       | some c, .accepted => [(c.task, c.attempt)]
       | _, _ => []) := by
  cases op with
  | register => simp [step, Op.settles?]
  | advance => simp [step, Op.settles?]
  | poll w k admission =>
    simp only [Op.settles?, List.append_nil]
    cases hw : s.workers w <;> cases hk : s.tasks k <;> simp only [step, hw, hk]
    split <;> (try split) <;> (try split) <;> rfl
  | closeRun to =>
    simp only [Op.settles?, List.append_nil]
    simp only [step]; split <;> rfl
  | expire k =>
    simp only [Op.settles?, List.append_nil]
    cases hk : s.tasks k <;> simp only [step, hk]
    rename_i t
    cases hl : t.status.lease? <;> simp only
    split <;> rfl
  | admit c | release c =>
    simp only [Op.settles?, List.append_nil]
    cases ht : s.tasks c.task <;> simp only [step, ht]
    rename_i t
    split
    · rfl
    · cases t.status <;> simp only
      rename_i l; cases authorize s c t l <;> rfl
  | heartbeat c =>
    simp only [Op.settles?, List.append_nil]
    cases ht : s.tasks c.task <;> simp only [step, ht]
    rename_i t
    cases t.status <;> simp only
    all_goals (rename_i l; cases authorize s c t l <;> rfl)
  | complete c | fail c =>
    simp only [Op.settles?]
    cases ht : s.tasks c.task <;> simp only [step, ht, List.append_nil]
    rename_i t
    cases t.status <;> simp only [List.append_nil]
    rename_i l
    cases authorize s c t l <;> simp [settle]

/-- Replacing a leased task by one with the same attempt that keeps that
attempt's lease or gives it up. -/
theorem inv_update_same {s : State} (hs : Inv s) {k : TaskId} {t t' : Task} (ht : s.tasks k = some t)
    (hattempt : t'.attempt = t.attempt)
    (hlease : ∀ l', t'.status.lease? = some l' → l'.attempt = t.attempt ∧ t.status.lease?.isSome) :
    Inv { s with tasks := update s.tasks k t' } := by
  obtain ⟨hl, hset, hnd⟩ := hs
  refine ⟨fun k' t0 l hk hl0 => ?_, fun k' a ha => ?_, hnd⟩
  · simp only [update_eq] at hk; split at hk
    · cases hk; rw [(hlease l hl0).1, hattempt]
    · exact hl k' t0 l hk hl0
  · obtain ⟨t0, ht0, hle, hlt⟩ := hset k' a ha
    simp only [update_eq]; split
    · rename_i heq; subst heq; rw [ht] at ht0; cases ht0
      refine ⟨t', rfl, hattempt ▸ hle, fun hsome => ?_⟩
      obtain ⟨l', hl'⟩ := Option.isSome_iff_exists.1 hsome
      rw [hattempt]; exact hlt (hlease l' hl').2
    · exact ⟨t0, ht0, hle, hlt⟩

theorem inv_settle {s : State} (hs : Inv s) {c : Claim} {t : Task} {l : Lease} {next : Status} {started : Bool}
    (ht : s.tasks c.task = some t) (hl : t.status.lease? = some l) (hc : l.attempt = c.attempt)
    (hnext : next.lease? = none) : Inv (settle s c t next started).1 := by
  obtain ⟨hlease, hset, hnd⟩ := hs
  have hcur : c.attempt = t.attempt := hc ▸ hlease c.task t l ht hl
  refine ⟨fun k' t0 l0 hk hl0 => ?_, fun k' a ha => ?_, ?_⟩
  · simp only [settle, update_eq] at hk; split at hk
    · cases hk; simp [hnext] at hl0
    · exact hlease k' t0 l0 hk hl0
  · simp only [settle, List.mem_append, List.mem_singleton] at ha
    simp only [settle, update_eq]
    rcases ha with ha | ha
    · obtain ⟨t0, ht0, hle, hlt⟩ := hset k' a ha
      split
      · rename_i heq; subst heq; rw [ht] at ht0; cases ht0
        exact ⟨_, rfl, hle, fun h => by simp [hnext] at h⟩
      · exact ⟨t0, ht0, hle, hlt⟩
    · obtain ⟨rfl, rfl⟩ := Prod.mk.inj ha
      simp only [↓reduceIte]
      exact ⟨_, rfl, by simp [hcur], fun h => by simp [hnext] at h⟩
  · simp only [settle]
    refine List.nodup_append.2 ⟨hnd, by simp, fun x hx y hy hxy => ?_⟩
    simp only [List.mem_singleton] at hy; subst hy; subst hxy
    obtain ⟨t0, ht0, -, hlt0⟩ := hset _ _ hx
    rw [ht] at ht0; cases ht0
    have := hlt0 (by simp [hl])
    omega

theorem inv_step {s : State} (hs : Inv s) (op : Op) : Inv (step s op).1 := by
  cases hr : (step s op).2.isRefused
  case true => rw [refusal_changes_nothing hr]; exact hs
  obtain ⟨hlease, hsettled, hnd⟩ := hs
  cases op with
  | register w strict =>
    refine ⟨fun k t l hk hl => ?_, fun k a ha => ?_, hnd⟩
    · simp only [step] at hk
      obtain ⟨t0, ht0, rfl⟩ := Option.map_eq_some_iff.1 hk
      rw [releaseReplaced_attempt]
      exact hlease k t0 l ht0 (releaseReplaced_lease w t0 hl)
    · obtain ⟨t0, ht0, hle, hlt⟩ := hsettled k a ha
      refine ⟨releaseReplaced w t0, by simp [step, ht0], by rw [releaseReplaced_attempt]; exact hle, fun hsome => ?_⟩
      rw [releaseReplaced_attempt]
      apply hlt
      obtain ⟨l, hl⟩ := Option.isSome_iff_exists.1 hsome
      simp [releaseReplaced_lease w t0 hl]
  | advance n => exact ⟨hlease, hsettled, hnd⟩
  | poll w k admission =>
    cases hw : s.workers w with
    | none => simp [step, hw, Outcome.isRefused] at hr
    | some worker =>
    cases ht : s.tasks k with
    | none => simp [step, hw, ht, Outcome.isRefused] at hr
    | some t =>
    simp only [step, hw, ht] at hr ⊢
    split at hr; · simp [Outcome.isRefused] at hr
    split at hr; · simp [Outcome.isRefused] at hr
    split at hr; · simp [Outcome.isRefused] at hr
    rename_i hrun hclaim hpay
    simp only [hrun, hclaim, hpay, Bool.false_eq_true, ↓reduceIte]
    refine ⟨fun k' t' l hk hl => ?_, fun k' a ha => ?_, hnd⟩
    · simp only [update_eq] at hk
      split at hk
      · cases hk
        rw [lease_pollStatus] at hl
        cases hl; rfl
      · exact hlease k' t' l hk hl
    · obtain ⟨t0, ht0, hle, hlt⟩ := hsettled k' a ha
      simp only [update_eq]
      split
      · rename_i heq; subst heq; rw [ht] at ht0; cases ht0
        exact ⟨_, rfl, by simp; omega, fun _ => by simp; omega⟩
      · exact ⟨t0, ht0, hle, hlt⟩
  | closeRun to =>
    simp only [step] at hr ⊢
    split at hr; · simp [Outcome.isRefused] at hr
    rename_i hopen
    simp only [hopen, Bool.false_eq_true, ↓reduceIte]
    refine ⟨fun k t l hk hl => ?_, fun k a ha => ?_, hnd⟩
    · obtain ⟨t0, ht0, rfl⟩ := Option.map_eq_some_iff.1 hk
      rw [closeTask_attempt]
      exact hlease k t0 l ht0 (closeTask_lease to t0 hl)
    · obtain ⟨t0, ht0, hle, hlt⟩ := hsettled k a ha
      refine ⟨closeTask to t0, by simp [ht0], by rw [closeTask_attempt]; exact hle, fun hsome => ?_⟩
      rw [closeTask_attempt]
      apply hlt
      obtain ⟨l, hl⟩ := Option.isSome_iff_exists.1 hsome
      simp [closeTask_lease to t0 hl]
  | expire k =>
    cases ht : s.tasks k with
    | none => simp [step, ht, Outcome.isRefused] at hr
    | some t =>
    cases hl : t.status.lease? with
    | none => simp [step, ht, hl, Outcome.isRefused] at hr
    | some l =>
    by_cases hexp : s.clock ≥ l.expires
    · simp only [step, ht, hl, hexp, ↓reduceIte]
      exact inv_update_same ⟨hlease, hsettled, hnd⟩ ht (loseLease_attempt t) (fun l' h => by simp [loseLease_lease] at h)
    · simp [step, ht, hl, hexp, Outcome.isRefused] at hr
  | admit c | release c =>
    cases ht : s.tasks c.task with
    | none => simp [step, ht, Outcome.isRefused] at hr
    | some t =>
    by_cases hopen : (s.run != .open) = true
    · simp [step, ht, hopen, Outcome.isRefused] at hr
    cases hst : t.status with
    | ready => simp [step, ht, hopen, hst, Outcome.isRefused] at hr
    | closed => simp [step, ht, hopen, hst, Outcome.isRefused] at hr
    | leased l => simp [step, ht, hopen, hst, Outcome.isRefused] at hr
    | provisional l =>
      cases ha : authorize s c t l with
      | some r => simp [step, ht, hopen, hst, ha, Outcome.isRefused] at hr
      | none =>
        have hl : t.status.lease? = some l := by simp [hst, Status.lease?]
        first
        | (simp only [step, ht, hopen, Bool.false_eq_true, ↓reduceIte, hst, ha]
           exact inv_update_same ⟨hlease, hsettled, hnd⟩ ht rfl (fun l' h => by
             simp only [Status.lease?, Option.some.injEq] at h
             subst h
             exact ⟨hlease c.task t l ht hl, by simp [hl]⟩))
        | (simp only [step, ht, hopen, Bool.false_eq_true, ↓reduceIte, hst, ha]
           exact inv_update_same ⟨hlease, hsettled, hnd⟩ ht rfl (fun l' h => by simp [Status.lease?] at h))
  | heartbeat c | complete c | fail c retry =>
    cases ht : s.tasks c.task with
    | none => simp [step, ht, Outcome.isRefused] at hr
    | some t =>
    cases hst : t.status with
    | ready => simp [step, ht, hst, Outcome.isRefused] at hr
    | closed => simp [step, ht, hst, Outcome.isRefused] at hr
    | provisional l => simp [step, ht, hst, Outcome.isRefused] at hr
    | leased l =>
      cases ha : authorize s c t l with
      | some r => simp [step, ht, hst, ha, Outcome.isRefused] at hr
      | none =>
        have hl : t.status.lease? = some l := by simp [hst, Status.lease?]
        have hold := authorize_none ha
        first
        | (simp only [step, ht, hst, ha]
           exact inv_update_same ⟨hlease, hsettled, hnd⟩ ht rfl (fun l' h => by
             simp only [Status.lease?, Option.some.injEq] at h
             subst h
             exact ⟨hlease c.task t l ht hl, by simp [hl]⟩))
        | (simp only [step, ht, hst, ha]
           exact inv_settle ⟨hlease, hsettled, hnd⟩ ht hl hold.2.1 (by split <;> rfl))
        | (simp only [step, ht, hst, ha]
           exact inv_settle ⟨hlease, hsettled, hnd⟩ ht hl hold.2.1 rfl)

theorem inv_run {s : State} (hs : Inv s) : ∀ ops, Inv (run s ops).1
  | [] => hs
  | op :: ops => by simp only [run]; exact inv_run (inv_step hs op) ops

/-- The attempts a sequence of requests settles, in order. -/
def settlements (s : State) : List Op → List (TaskId × Nat)
  | [] => []
  | op :: ops =>
    (match op.settles?, (step s op).2 with
     | some c, .accepted => [(c.task, c.attempt)]
     | _, _ => []) ++ settlements (step s op).1 ops

theorem run_settled (s : State) : ∀ ops, (run s ops).1.settled = s.settled ++ settlements s ops
  | [] => by simp [run, settlements]
  | op :: ops => by
    simp only [run, settlements, run_settled (step s op).1 ops, step_settled, List.append_assoc]

/-- **At most once.** From any state satisfying the invariant (for example,
any state with no leases and nothing settled), no sequence of requests
settles the same attempt of the same task twice. -/
theorem at_most_once {s : State} (hs : Inv s) (ops : List Op) : (settlements s ops).Nodup := by
  have := (inv_run hs ops).2.2
  rw [run_settled] at this
  exact (List.nodup_append.1 this).2.1

/-- A state with no leases and nothing settled satisfies the invariant. -/
theorem inv_initial {s : State} (hleases : ∀ k t, s.tasks k = some t → t.status.lease? = none)
    (hsettled : s.settled = []) : Inv s :=
  ⟨fun k t l hk hl => (by rw [hleases k t hk] at hl; cases hl),
    fun k a ha => (by simp [hsettled] at ha), (by simp [hsettled])⟩

/-! ## Retry policy -/

/-- The only attempt `t`'s retry policy allows has started: it is still
leased, or the activity is closed. -/
def Spent (t : Task) : Prop :=
  t.kind = .activity ∧ t.retryable = false ∧ t.started = true ∧ t.status ≠ .ready ∧ ∀ l, t.status ≠ .provisional l

theorem spent_loseLease {t : Task} (h : Spent t) : Spent (loseLease t) := by
  obtain ⟨hk, hr, hs, hready, hprov⟩ := h
  cases hst : t.status with
  | ready => exact absurd hst hready
  | provisional l => exact absurd hst (hprov l)
  | leased l => simp [Spent, loseLease, hst, Task.mayRetry, hk, hr, hs]
  | closed => simp [Spent, loseLease, hst, hk, hr, hs]

/-- No transition gives a spent activity another attempt. -/
theorem spent_step {s : State} {k : TaskId} {t : Task} (ht : s.tasks k = some t) (h : Spent t) (op : Op) :
    ∃ t', (step s op).1.tasks k = some t' ∧ Spent t' ∧ t'.attempt = t.attempt := by
  have same : ∃ t', s.tasks k = some t' ∧ Spent t' ∧ t'.attempt = t.attempt := ⟨t, ht, h, rfl⟩
  obtain ⟨hk, hr, hs, hready, hprov⟩ := h
  have h : Spent t := ⟨hk, hr, hs, hready, hprov⟩
  cases op with
  | advance => exact same
  | register w strict =>
    refine ⟨releaseReplaced w t, by simp [step, ht], ?_, releaseReplaced_attempt w t⟩
    unfold releaseReplaced; split <;> (try split) <;> first | exact spent_loseLease h | exact h
  | closeRun to =>
    simp only [step]; split
    · exact same
    · refine ⟨closeTask to t, by simp [ht], ?_, closeTask_attempt to t⟩
      unfold closeTask; split
      · exact h
      · simp [Spent, hk, hr, hs]
  | poll w k' admission =>
    cases hw : s.workers w <;> cases hk' : s.tasks k' <;> simp only [step, hw, hk']
    · exact same
    · exact same
    · exact same
    · split; · exact same
      split; · exact same
      split; · exact same
      rename_i hclaim _
      simp only [update_eq]; split
      · rename_i heq; subst heq; rw [ht] at hk'; cases hk'
        cases hst : t.status <;> simp_all [claimable]
      · exact same
  | expire k' =>
    cases hk' : s.tasks k' <;> simp only [step, hk']
    · exact same
    · rename_i t0; cases t0.status.lease? <;> simp only
      · exact same
      · split
        · simp only [update_eq]; split
          · rename_i heq; subst heq; rw [ht] at hk'; cases hk'
            exact ⟨_, rfl, spent_loseLease h, loseLease_attempt t⟩
          · exact same
        · exact same
  | admit c | release c =>
    cases hk' : s.tasks c.task <;> simp only [step, hk']
    · exact same
    · rename_i t0
      split
      · exact same
      · cases hst : t0.status with
        | ready | closed | leased _ => exact same
        | provisional l =>
          simp only
          cases authorize s c t0 l with
          | some r => exact same
          | none =>
            simp only [update_eq]; split
            · rename_i heq; subst heq; rw [ht] at hk'; cases hk'; exact absurd hst (hprov l)
            · exact same
  | heartbeat c | complete c | fail c retry =>
    cases hk' : s.tasks c.task <;> simp only [step, hk']
    · exact same
    · rename_i t0
      cases hst : t0.status with
      | ready | closed | provisional _ => exact same
      | leased l =>
        simp only
        cases authorize s c t0 l with
        | some r => exact same
        | none =>
          simp only [settle, update_eq]; split
          · rename_i heq; subst heq; rw [ht] at hk'; cases hk'
            exact ⟨_, rfl, by simp [Spent, Task.mayRetry, hk, hr, hs], rfl⟩
          · exact same

/-- **A spent attempt is never delivered again.** Once the only attempt an
activity's retry policy allows has started, no sequence of requests makes the
activity available: not a lost lease, and not its worker registering again
(Server #2033). -/
theorem spent_attempt_never_redelivered {s : State} {k : TaskId} {t : Task} (ht : s.tasks k = some t) (h : Spent t) :
    ∀ ops w admission, (step (run s ops).1 (.poll w k admission)).2.isRefused = true
  | [], w, admission => by
    obtain ⟨hk, hr, hs, hready, hprov⟩ := h
    have hclaim : claimable s t = false := by
      cases hst : t.status <;> simp_all [claimable]
    simp only [run, step, ht]
    cases s.workers w with
    | none => rfl
    | some worker => cases hrun : t.runAllows s.run <;> simp [hrun, hclaim, Outcome.isRefused]
  | op :: ops, w, admission => by
    obtain ⟨t', ht', h', -⟩ := spent_step ht h op
    simp only [run]
    exact spent_attempt_never_redelivered ht' h' ops w admission

/-! ## Strict Avro JSON workers -/

/-- **A strict Avro JSON worker never receives binary**, and is only given a
task whose payload Avro JSON can carry. -/
theorem strict_worker_never_gets_binary {s : State} {w : WorkerId} {k : TaskId} {admission : Bool}
    {worker : Worker} (hw : s.workers w = some worker) (hstrict : worker.strictAvroJson = true)
    {attempt : Nat} {encoding : Encoding} {provisional : Bool}
    (h : (step s (.poll w k admission)).2 = .delivered attempt encoding provisional) :
    encoding = .avroJson ∧ ∃ t, s.tasks k = some t ∧ t.avroJsonPayload = true := by
  cases ht : s.tasks k with
  | none => simp [step, hw, ht] at h
  | some t =>
    simp only [step, hw, ht] at h
    by_cases hrun : (!t.runAllows s.run) = true
    · simp [hrun] at h
    simp only [hrun, Bool.false_eq_true, ↓reduceIte] at h
    by_cases hc : claimable s t = true
    · by_cases hp : t.avroJsonPayload = true
      · simp [hc, hp, hstrict] at h
        exact ⟨by rw [← h.2.1]; simp [encodingFor, hstrict], t, rfl, hp⟩
      · simp [hc, hp, hstrict] at h
    · simp [hc] at h

/-- **Provisional delivery requires an open run and an unstarted activity.**
An abandoned activity polled after cooperative cancellation is delivered
directly instead of provisionally (`store.rs`). -/
theorem provisional_delivery_requires_open_unstarted {s : State} {w : WorkerId} {k : TaskId}
    {admission : Bool} {attempt : Nat} {encoding : Encoding}
    (h : (step s (.poll w k admission)).2 = .delivered attempt encoding true) :
    s.run = .open ∧ ∃ t, s.tasks k = some t ∧ t.kind = .activity ∧ t.started = false := by
  cases hw : s.workers w with
  | none => simp [step, hw] at h
  | some worker =>
    cases ht : s.tasks k with
    | none => simp [step, hw, ht] at h
    | some t =>
      simp only [step, hw, ht] at h
      split at h; · cases h
      split at h; · cases h
      split at h; · cases h
      simp only [Outcome.delivered.injEq] at h
      have hp := h.2.2
      simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at hp
      exact ⟨hp.1.2, t, rfl, hp.1.1.2, hp.2⟩

/-- **Provisional `admit` and `release` require an open run.** Even for an
abandoned activity, `activity_deliveries.rs` calls `active_run` and refuses
provisional actions once the run leaves `open`. -/
theorem provisional_actions_require_open_run {s : State} {c : Claim} (hclosed : s.run ≠ .open) :
    (step s (.admit c)).2.isRefused = true ∧ (step s (.release c)).2.isRefused = true := by
  have hne : (s.run != .open) = true := by simp [hclosed]
  constructor <;> (cases ht : s.tasks c.task <;> simp [step, ht, hne, Outcome.isRefused])

/-! ## Cancelled and closed runs -/

/-- Once the run is completed, failed, terminated or cancelled directly, every
lease request is refused, abandoned activities included. -/
theorem closed_run_refuses {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hclosed : s.run = .closed ∨ s.run = .cancelled) : (step s op).2.isRefused = true := by
  cases h : (step s op).2.isRefused
  · obtain ⟨t, l, -, -, hold⟩ := only_holder_acts hc h
    have := hold.2.2.2.2
    rcases hclosed with hr | hr <;> simp [Task.runAllows, hr] at this
  · rfl

/-- Once the run is cancelled cooperatively, a lease request on a task that is
not an activity with abandon authority is refused. -/
theorem cancelled_run_refuses_unless_abandoned {s : State} {op : Op} {c : Claim} (hc : op.claim? = some c)
    (hcancelled : s.run = .cooperativelyCancelled) {t : Task} (ht : s.tasks c.task = some t)
    (hnot : ¬ (t.kind = .activity ∧ t.abandon = true)) : (step s op).2.isRefused = true := by
  cases h : (step s op).2.isRefused
  · obtain ⟨t', l, ht', -, hold⟩ := only_holder_acts hc h
    rw [ht] at ht'; cases ht'
    have := hold.2.2.2.2
    simp [Task.runAllows, hcancelled] at this
    exact absurd this hnot
  · rfl

/-- A poll delivers nothing from a run that no longer allows the task: a
completed, failed or terminated run, or a cancelled run's task without
abandon authority. -/
theorem closed_run_delivers_nothing {s : State} {w : WorkerId} {k : TaskId} {admission : Bool}
    {t : Task} (ht : s.tasks k = some t) (hrun : t.runAllows s.run = false) :
    (step s (.poll w k admission)).2.isRefused = true := by
  simp only [step, ht]
  cases s.workers w <;> simp [Outcome.isRefused, hrun]

/-- Once a run has left `open`, no transition changes its run state. -/
theorem run_stays_closed {s : State} (hclosed : s.run ≠ .open) (op : Op) :
    (step s op).1.run = s.run := by
  cases op with
  | register | advance => rfl
  | poll w k admission =>
    cases hw : s.workers w <;> cases ht : s.tasks k <;> simp only [step, hw, ht]
    split <;> (try split) <;> (try split) <;> rfl
  | expire k =>
    cases ht : s.tasks k <;> simp only [step, ht]
    rename_i t
    cases hl : t.status.lease? <;> simp only
    split <;> rfl
  | closeRun to =>
    simp only [step]
    have hne : (s.run != .open) = true := by simp [hclosed]
    simp [hne]
  | admit c | release c =>
    cases ht : s.tasks c.task <;> simp only [step, ht]
    rename_i t
    split
    · rfl
    · cases hst : t.status <;> simp only
      rename_i l
      cases authorize s c t l <;> rfl
  | heartbeat c | complete c | fail c =>
    cases ht : s.tasks c.task <;> simp only [step, ht]
    rename_i t
    cases hst : t.status <;> simp only
    all_goals
      rename_i l
      cases authorize s c t l <;> rfl

/-- No transition changes a task's kind or abandon flag. -/
theorem step_task_identity {s : State} {k : TaskId} {t : Task} (ht : s.tasks k = some t) (op : Op) :
    ∃ t', (step s op).1.tasks k = some t' ∧ t'.kind = t.kind ∧ t'.abandon = t.abandon := by
  cases op with
  | advance => exact ⟨t, ht, rfl, rfl⟩
  | register w strict =>
    refine ⟨releaseReplaced w t, by simp [step, ht], ?_, ?_⟩
    · unfold releaseReplaced; split <;> (try split) <;> simp [loseLease_kind]
    · unfold releaseReplaced; split <;> (try split) <;> simp [loseLease_abandon]
  | closeRun to =>
    simp only [step]; split
    · exact ⟨t, ht, rfl, rfl⟩
    · refine ⟨closeTask to t, by simp [ht], ?_, ?_⟩
      · unfold closeTask; split <;> rfl
      · unfold closeTask; split <;> rfl
  | poll w k' admission =>
    cases hw : s.workers w <;> cases hk' : s.tasks k' <;> simp only [step, hw, hk']
    · exact ⟨t, ht, rfl, rfl⟩
    · exact ⟨t, ht, rfl, rfl⟩
    · exact ⟨t, ht, rfl, rfl⟩
    · split
      · exact ⟨t, ht, rfl, rfl⟩
      · split
        · exact ⟨t, ht, rfl, rfl⟩
        · split
          · exact ⟨t, ht, rfl, rfl⟩
          · simp only [update_eq]; split
            · rename_i heq; subst heq; rw [ht] at hk'; cases hk'; exact ⟨_, rfl, rfl, rfl⟩
            · exact ⟨t, ht, rfl, rfl⟩
  | expire k' =>
    cases hk' : s.tasks k' <;> simp only [step, hk']
    · exact ⟨t, ht, rfl, rfl⟩
    · rename_i t0; cases t0.status.lease? <;> simp only
      · exact ⟨t, ht, rfl, rfl⟩
      · split
        · simp only [update_eq]; split
          · rename_i heq; subst heq; rw [ht] at hk'; cases hk'
            exact ⟨_, rfl, loseLease_kind _, loseLease_abandon _⟩
          · exact ⟨t, ht, rfl, rfl⟩
        · exact ⟨t, ht, rfl, rfl⟩
  | admit c | release c =>
    cases hk' : s.tasks c.task <;> simp only [step, hk']
    · exact ⟨t, ht, rfl, rfl⟩
    · rename_i t0
      split
      · exact ⟨t, ht, rfl, rfl⟩
      · cases hst : t0.status with
        | ready | closed | leased _ => exact ⟨t, ht, rfl, rfl⟩
        | provisional l =>
          simp only
          cases authorize s c t0 l with
          | some r => exact ⟨t, ht, rfl, rfl⟩
          | none =>
            simp only [update_eq]; split
            · rename_i heq; subst heq; rw [ht] at hk'; cases hk'; exact ⟨_, rfl, rfl, rfl⟩
            · exact ⟨t, ht, rfl, rfl⟩
  | heartbeat c | complete c | fail c =>
    cases hk' : s.tasks c.task <;> simp only [step, hk']
    · exact ⟨t, ht, rfl, rfl⟩
    · rename_i t0
      cases hst : t0.status with
      | ready | closed | provisional _ => exact ⟨t, ht, rfl, rfl⟩
      | leased l =>
        simp only
        cases authorize s c t0 l with
        | some r => exact ⟨t, ht, rfl, rfl⟩
        | none =>
          simp only [settle, update_eq]; split
          · rename_i heq; subst heq; rw [ht] at hk'; cases hk'; exact ⟨_, rfl, rfl, rfl⟩
          · exact ⟨t, ht, rfl, rfl⟩

/-- Once a run is completed, failed, terminated or cancelled directly, no
sequence of requests ever settles another attempt. -/
theorem closed_run_never_settles {s : State} (hclosed : s.run = .closed ∨ s.run = .cancelled) :
    ∀ ops, settlements s ops = []
  | [] => rfl
  | op :: ops => by
    have hopen : s.run ≠ .open := by rcases hclosed with h | h <;> simp [h]
    have hnext : (step s op).1.run = .closed ∨ (step s op).1.run = .cancelled := by
      rw [run_stays_closed hopen op]; exact hclosed
    have htail := closed_run_never_settles hnext ops
    simp only [settlements, htail, List.append_nil]
    cases hs : op.settles? with
    | none => rfl
    | some c =>
      have hc : op.claim? = some c := by cases op <;> simp_all [Op.settles?, Op.claim?]
      have href := closed_run_refuses hc hclosed
      cases ho : (step s op).2 <;> simp_all [Outcome.isRefused]

/-- Once a run is cancelled cooperatively, no sequence of requests ever
settles a task without abandon authority. -/
theorem cancelled_run_never_settles_unabandoned {s : State} (hcancelled : s.run = .cooperativelyCancelled)
    {k : TaskId} {t : Task} (ht : s.tasks k = some t) (hnot : ¬ (t.kind = .activity ∧ t.abandon = true)) :
    ∀ ops a, (k, a) ∉ settlements s ops
  | [], _ => by simp [settlements]
  | op :: ops, a => by
    have hopen : s.run ≠ .open := by simp [hcancelled]
    have hrun' : (step s op).1.run = .cooperativelyCancelled := by
      rw [run_stays_closed hopen op]; exact hcancelled
    obtain ⟨t', ht', hkind, habandon⟩ := step_task_identity ht op
    have hnot' : ¬ (t'.kind = .activity ∧ t'.abandon = true) := by
      rw [hkind, habandon]; exact hnot
    have htail := cancelled_run_never_settles_unabandoned hrun' ht' hnot' ops a
    simp only [settlements, List.mem_append, not_or]
    refine ⟨?_, htail⟩
    cases hs : op.settles? with
    | none => simp
    | some c =>
      cases ho : (step s op).2 with
      | accepted =>
        simp only [List.mem_singleton, Prod.mk.injEq]
        rintro ⟨rfl, -⟩
        have hc : op.claim? = some c := by cases op <;> simp_all [Op.settles?, Op.claim?]
        have href := cancelled_run_refuses_unless_abandoned hc hcancelled ht hnot
        simp [ho, Outcome.isRefused] at href
      | _ => simp

end DurableWorkflow.Lease
