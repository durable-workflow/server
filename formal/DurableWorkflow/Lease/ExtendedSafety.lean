import DurableWorkflow.Lease.Extended

/-!
# Safety proofs for the extended lease lifecycle model

* `abandon_requires_delivered_cancel`: a run enters `cooperativelyCancelled`
  (the sole stage that grants abandon authority) only via `closeCooperatively`
  from `cancelDelivered`—never via direct close or cleanup-deadline sweep.
* `closed_stage_stays_closed`: once a run enters any closed stage
  (`cooperativelyCancelled`, `closedDirect`, `cleanupTimedOut`), it never
  returns to an open or in-flight cancellation stage.
* `closed_session_never_reopens`: once a worker session has status `.closed`,
  no transition makes it active again.
* `session_heartbeat_requires_owner`: only the current registered owner of an
  unexpired active session can renew its heartbeat.
* `extended_task_completion_fenced`: completing any task (`workflow`,
  `activity`, `localActivity`, `query`, or `updateValidation`) requires an
  admitted live lease matching the current holder, registration token, attempt,
  and run stage.
* `sweep_never_settles`: a background sweep never settles any task attempt.
-/

namespace DurableWorkflow.LeaseExtended

private theorem step_stage_unchanged (s : State) (op : Op)
    (h : match op with
      | .requestCancel _ | .deliverCancel | .closeCooperatively | .closeDirect | .sweep => False
      | _ => True) :
    (step s op).1.stage = s.stage := by
  cases op <;> try exact False.elim h
  all_goals
    simp only [step]
    repeat (first | rfl | split)

theorem abandon_requires_delivered_cancel {s : State} {op : Op}
    (hnot : s.stage ≠ .cooperativelyCancelled)
    (hnext : (step s op).1.stage = .cooperativelyCancelled) :
    op = .closeCooperatively ∧ ∃ d, s.stage = .cancelDelivered d := by
  cases op with
  | registerWorker | deregisterWorker | offerTask | admitOffer | releaseOffer
  | completeTask | createSession | heartbeatSession | closeSession | advance =>
    rw [step_stage_unchanged s _ trivial] at hnext
    exact absurd hnext hnot
  | requestCancel _ =>
    cases hs : s.stage <;> simp_all [step]
  | deliverCancel =>
    cases hs : s.stage <;> simp_all [step]
    split at hnext <;> simp_all
  | closeDirect =>
    simp only [step] at hnext
    split at hnext
    · exact absurd hnext hnot
    · simp at hnext
  | sweep =>
    cases hs : s.stage <;> simp_all [step, sweepStage]
    · split at hnext <;> simp_all
    · split at hnext <;> simp_all
  | closeCooperatively =>
    cases hs : s.stage with
    | cancelDelivered d => exact ⟨rfl, d, rfl⟩
    | running | cancelRequested _ | cooperativelyCancelled | closedDirect | cleanupTimedOut =>
      simp_all [step]

theorem closed_stage_stays_closed {s : State} (hclosed : s.stage.isClosed = true) (op : Op) :
    (step s op).1.stage = s.stage := by
  cases op with
  | registerWorker | deregisterWorker | offerTask | admitOffer | releaseOffer
  | completeTask | createSession | heartbeatSession | closeSession | advance =>
    exact step_stage_unchanged s _ trivial
  | requestCancel _ =>
    cases hs : s.stage <;> simp_all [CancelStage.isClosed, step]
  | deliverCancel =>
    cases hs : s.stage <;> simp_all [CancelStage.isClosed, step]
  | closeCooperatively =>
    cases hs : s.stage <;> simp_all [CancelStage.isClosed, step]
  | closeDirect =>
    simp [step, hclosed]
  | sweep =>
    cases hs : s.stage <;> simp_all [CancelStage.isClosed, step, sweepStage]

private theorem lookup_map_status (f : SessionStatus → SessionStatus)
    (sessions : List (SessionId × SessionStatus)) (sid : SessionId) :
    (sessions.map fun (k, v) => (k, f v)).lookup sid = (sessions.lookup sid).map f := by
  induction sessions with
  | nil => rfl
  | cons p ps ih =>
    obtain ⟨k, v⟩ := p
    simp only [List.map_cons, List.lookup]
    cases (sid == k) <;> simp [ih]

private theorem lookup_map_set_ne (sessions : List (SessionId × SessionStatus))
    (sid sid' : SessionId) (st : SessionStatus) (hne : sid ≠ sid') :
    (sessions.map fun (k, v) => if k == sid then (k, st) else (k, v)).lookup sid' =
      sessions.lookup sid' := by
  induction sessions with
  | nil => rfl
  | cons p ps ih =>
    obtain ⟨k, v⟩ := p
    by_cases hk : k = sid
    · subst hk
      have hbeq : (sid' == k) = false := beq_false_of_ne (Ne.symm hne)
      simp only [List.map_cons, beq_self_eq_true, ↓reduceIte, List.lookup, hbeq]
      exact ih
    · have hkb : (k == sid) = false := beq_false_of_ne hk
      simp only [List.map_cons, hkb, Bool.false_eq_true, ↓reduceIte, List.lookup]
      cases (sid' == k)
      · exact ih
      · rfl

private theorem lookup_append_ne (sessions : List (SessionId × SessionStatus))
    (sid sid' : SessionId) (st : SessionStatus) (hne : sid ≠ sid') :
    (sessions ++ [(sid, st)]).lookup sid' = sessions.lookup sid' := by
  induction sessions with
  | nil =>
    have hbeq : (sid' == sid) = false := beq_false_of_ne (Ne.symm hne)
    simp [List.lookup, hbeq]
  | cons p ps ih =>
    obtain ⟨k, v⟩ := p
    simp only [List.cons_append, List.lookup]
    cases (sid' == k)
    · exact ih
    · rfl

private theorem lookup_setSession_ne (sessions : List (SessionId × SessionStatus))
    (sid sid' : SessionId) (st : SessionStatus) (hne : sid ≠ sid') :
    (setSession sessions sid st).lookup sid' = sessions.lookup sid' := by
  unfold setSession
  split
  · exact lookup_map_set_ne sessions sid sid' st hne
  · exact lookup_append_ne sessions sid sid' st hne

private theorem step_sessions_unchanged (s : State) (op : Op)
    (h : match op with
      | .deregisterWorker _ | .sweep | .createSession .. | .heartbeatSession .. | .closeSession .. => False
      | _ => True) :
    (step s op).1.sessions = s.sessions := by
  cases op <;> try exact False.elim h
  all_goals
    simp only [step]
    repeat (first | rfl | split)

theorem closed_session_never_reopens {s : State} {sid : SessionId}
    (hclosed : s.sessions.lookup sid = some .closed) (op : Op) :
    (step s op).1.sessions.lookup sid = some .closed := by
  cases op with
  | registerWorker | offerTask | admitOffer | releaseOffer | completeTask
  | requestCancel | deliverCancel | closeCooperatively | closeDirect | advance =>
    rw [step_sessions_unchanged s _ trivial]
    exact hclosed
  | deregisterWorker w =>
    simp only [step]
    rw [lookup_map_status, hclosed]
    rfl
  | sweep =>
    simp only [step]
    rw [lookup_map_status, hclosed]
    rfl
  | createSession w sid' lease ttl =>
    by_cases heq : sid' = sid
    · subst heq
      simp only [step]
      cases s.workers w with
      | none => exact hclosed
      | some _ => simp [hclosed, expireSessionAt]
    · simp only [step]
      repeat (first | exact hclosed | exact (lookup_setSession_ne s.sessions sid' sid _ heq).trans hclosed | split)
  | heartbeatSession w sid' lease =>
    by_cases heq : sid' = sid
    · subst heq
      simp only [step]
      cases s.workers w with
      | none => exact hclosed
      | some _ => simp [hclosed, expireSessionAt]
    · simp only [step]
      repeat (first | exact hclosed | exact (lookup_setSession_ne s.sessions sid' sid _ heq).trans hclosed | split)
  | closeSession w sid' =>
    by_cases heq : sid' = sid
    · subst heq
      simp [step, hclosed]
    · simp only [step]
      repeat (first | exact hclosed | exact (lookup_setSession_ne s.sessions sid' sid _ heq).trans hclosed | split)

theorem session_heartbeat_requires_owner {s : State} {w : WorkerId} {sid leaseSeconds : Nat}
    (hok : (step s (.heartbeatSession w sid leaseSeconds)).2 = .accepted) :
    ∃ worker leaseExp ttlExp,
      s.workers w = some worker ∧
      s.sessions.lookup sid = some (.active w leaseExp ttlExp) ∧
      s.clock < leaseExp ∧ s.clock < ttlExp := by
  simp only [step] at hok
  cases hw : s.workers w with
  | none => simp [hw] at hok
  | some worker =>
    simp only [hw] at hok
    cases hlu : s.sessions.lookup sid with
    | none => simp [hlu] at hok
    | some st =>
      cases st with
      | closed | expired | orphaned => simp [hlu, expireSessionAt] at hok
      | active owner leaseExp ttlExp =>
        simp only [hlu, Option.map_some, expireSessionAt] at hok
        by_cases hexp : (s.clock ≥ leaseExp || s.clock ≥ ttlExp) = true
        · simp [hexp] at hok
        · have hnotexp : s.clock < leaseExp ∧ s.clock < ttlExp := by
            simp only [Bool.or_eq_true, decide_eq_true_eq, not_or] at hexp
            omega
          have hcond : (decide (s.clock ≥ leaseExp) || decide (s.clock ≥ ttlExp)) = false := by
            cases h : (decide (s.clock ≥ leaseExp) || decide (s.clock ≥ ttlExp))
            · rfl
            · exact absurd h hexp
          simp only [hcond, Bool.false_eq_true, ↓reduceIte] at hok
          split at hok
          · rename_i hown
            subst hown
            exact ⟨worker, leaseExp, ttlExp, rfl, rfl, hnotexp.1, hnotexp.2⟩
          · cases hok

theorem extended_task_completion_fenced {s : State} {c : Claim}
    (hok : (step s (.completeTask c)).2 = .accepted) :
    ∃ t l, s.tasks c.task = some t ∧
      t.status = .leased l ∧
      t.runAllows s.stage = true ∧
      s.clock < l.expires ∧
      l.owner = c.owner ∧
      l.attempt = c.attempt ∧
      ((s.workers c.owner).map (·.token) = some c.token ∨ (t.kind = .activity ∧ l.token = c.token)) := by
  simp only [step] at hok
  cases ht : s.tasks c.task with
  | none => simp [ht] at hok
  | some t =>
    simp only [ht] at hok
    cases hst : t.status with
    | ready | offered _ | closed => simp [hst] at hok
    | leased l =>
      simp only [hst] at hok
      cases ha : authorize s c t l with
      | some r => simp [ha] at hok
      | none =>
        unfold authorize at ha
        split at ha; · cases ha
        split at ha; · cases ha
        split at ha; · cases ha
        split at ha; · cases ha
        split at ha; · cases ha
        rename_i hrun hexp howner hattempt hcred
        refine ⟨t, l, rfl, hst, by simpa using hrun, by omega, by simpa using howner, by simpa using hattempt, ?_⟩
        by_cases hcur : (s.workers c.owner).map (·.token) = some c.token
        · exact .inl hcur
        · exact .inr (by simpa [hcur, Task.claimedBy, hst] using hcred)

/-- Deregistering never ends an admitted activity attempt that another
registration claimed, and registering again never ends one at all. -/
theorem leftover_attempt_kept {w : WorkerId} {ending : Option Nat} {t : Task} {l : Lease}
    (hkind : t.kind = .activity) (hst : t.status = .leased l) (hother : some l.token ≠ ending) :
    takeBack w ending t = t := by
  simp [takeBack, hst, hkind, hother]

theorem sweep_never_settles (s : State) :
    (step s .sweep).1.settled = s.settled := rfl

end DurableWorkflow.LeaseExtended
