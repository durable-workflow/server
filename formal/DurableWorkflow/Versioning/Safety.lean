import DurableWorkflow.Versioning.Model

/-!
# Staged patch safety

* `activation_needs_ready`: a change is activated only while every live
  worker on the queue declares it.
* `new_path_needs_everyone`: a run records version `1`, the new code path,
  only when the change was active at the turn's claim and is active and
  ready at the write: every live worker can replay it.
* `delivered_replayable`: a run's task is delivered only to a worker that
  declares every staged change the run has recorded.
* `markers_unique` and `inv_run`: a run records at most one marker per
  change, and every marker's version is `-1` or `1`.
-/

namespace DurableWorkflow.Versioning

theorem activation_needs_ready (s : State) (p : PatchId) (h : (step s (.activate p)).2 = .ok) :
    ready s p = true ∧ s.rollout p = some false := by
  simp only [step] at h
  split at h
  · cases h
  · cases h
  · rename_i hr; split at h
    · exact ⟨by assumption, hr⟩
    · cases h

theorem delivered_replayable (s : State) (w : WorkerId) (h : (step s (.poll w)).2 = .delivered) :
    ∀ m ∈ s.markers, declares s w m.1 = true := by
  simp only [step] at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · cases h
      · rename_i hrep
        simp only [Bool.not_eq_true', Bool.not_eq_false] at hrep
        intro m hm
        exact List.all_eq_true.mp hrep m hm

theorem markerVersion_one {current frozen : Option PatchState} (h : markerVersion current frozen = .ok (some 1)) :
    current = some .active ∧ frozen = some .active := by
  unfold markerVersion at h
  split at h <;> first | (cases h; done) | (simp_all) | skip
  all_goals (injection h with h; injection h with h; cases h)

theorem markerVersion_error {current frozen : Option PatchState} {e : Outcome}
    (h : markerVersion current frozen = .error e) : e = .unready := by
  unfold markerVersion at h
  split at h <;> first | (cases h; rfl) | cases h

theorem new_path_needs_everyone (s : State) (w : WorkerId) (p : PatchId) (version : Int)
    (h : (step s (.record w p version)).2 = .ok) (hv : version = 1) :
    s.rollout p = some true ∧ ready s p = true ∧
      ∃ frozen, s.claim = some (w, frozen) ∧ frozen p = some .active := by
  subst hv
  simp only [step] at h
  split at h
  · rename_i h0 frozen hc
    split at h
    · cases h
    · split at h
      · cases h
      · rename_i hne _
        simp only [bne_iff_ne, ne_eq, Decidable.not_not] at hne
        subst hne
        split at h
        · rename_i e hmv
          simp only at h; subst h; cases markerVersion_error hmv
        · cases h
        · rename_i v hmv
          split at h
          · rename_i hv1
            subst hv1
            obtain ⟨hcur, hfro⟩ := markerVersion_one hmv
            simp only [patchState, Option.map_eq_some_iff] at hcur
            obtain ⟨active, hact, hst⟩ := hcur
            split at hst
            · cases hst
            · rename_i hready
              split at hst
              · subst_vars; exact ⟨hact, by simpa using hready, frozen, hc, hfro⟩
              · cases hst
          · cases h
  · cases h

/-- The run's markers name distinct changes, with version `-1` or `1`. -/
def Inv (s : State) : Prop :=
  (s.markers.map (·.1)).Nodup ∧ ∀ m ∈ s.markers, m.2 = -1 ∨ m.2 = 1

theorem markerVersion_values {current frozen : Option PatchState} {v : Int}
    (h : markerVersion current frozen = .ok (some v)) : v = -1 ∨ v = 1 := by
  unfold markerVersion at h
  split at h <;> simp_all <;> (injection h with h; injection h with h; omega)

theorem inv_step (s : State) (op : Op) (h : Inv s) : Inv (step s op).1 := by
  obtain ⟨hnd, hver⟩ := h
  cases op with
  | register w d => exact ⟨hnd, hver⟩
  | retire w => exact ⟨hnd, hver⟩
  | stage p => simp only [step]; split <;> exact ⟨hnd, hver⟩
  | activate p => simp only [step]; split <;> (try split) <;> exact ⟨hnd, hver⟩
  | poll w => simp only [step]; split <;> (try split) <;> (try split) <;> exact ⟨hnd, hver⟩
  | finish w => simp only [step]; split <;> (try split) <;> exact ⟨hnd, hver⟩
  | record w p version =>
    simp only [step]
    split
    · split
      · exact ⟨hnd, hver⟩
      · split
        · exact ⟨hnd, hver⟩
        · rename_i hany
          split
          · exact ⟨hnd, hver⟩
          · exact ⟨hnd, hver⟩
          · rename_i v hmv
            split
            · rename_i hv
              refine ⟨?_, ?_⟩
              · simp only [List.map_append, List.map_cons, List.map_nil]
                rw [List.nodup_append]
                refine ⟨hnd, by simp, ?_⟩
                intro a ha b hb
                simp only [List.mem_singleton] at hb
                subst hb
                intro hab; subst hab
                apply hany
                simp only [List.any_eq_true, beq_iff_eq]
                obtain ⟨m, hm, hm1⟩ := List.mem_map.mp ha
                exact ⟨m, hm, hm1⟩
              · intro m hm
                simp only [List.mem_append, List.mem_singleton] at hm
                rcases hm with hm | rfl
                · exact hver m hm
                · exact markerVersion_values hmv
            · exact ⟨hnd, hver⟩
    · exact ⟨hnd, hver⟩

theorem inv_initial : Inv initial := by simp [Inv, initial]

theorem inv_run (s : State) (ops : List Op) (h : Inv s) : Inv (run s ops).2 := by
  induction ops generalizing s with
  | nil => exact h
  | cons op ops ih => exact ih _ (inv_step s op h)

theorem markers_unique (ops : List Op) : ((run initial ops).2.markers.map (·.1)).Nodup :=
  (inv_run initial ops inv_initial).1

end DurableWorkflow.Versioning
