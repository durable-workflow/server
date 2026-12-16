import DurableWorkflow.Receipts.Model

/-!
# Receipt safety

* `Inv`, kept by `inv_step`: every receipt is the one its key answers with,
  so a key never holds two commands of one type.
* `retry_returns_receipt`: retrying with a reserved key and the same intent
  returns the original command and changes nothing, in any later state of
  the instance: after the run closes or continues as new too.
* `different_intent_conflicts`: the same key with another intent is a
  conflict naming the original command, and changes nothing.
* `receipts_kept`: no step drops or changes a receipt.
* `at_most_one_admission`: across any sequence of requests, a key admits at
  most one command of a type, and none once it is reserved.
-/

namespace DurableWorkflow.Receipts

/-- Each receipt is what its key looks up. -/
def Inv (s : State) : Prop := ∀ r ∈ s.receipts, s.lookup r.kind r.key = some r

theorem inv_initial : Inv initial := by simp [Inv, initial]

theorem find?_append_of_none {l : List Receipt} {p : Receipt → Bool} (h : l.find? p = none)
    (r : Receipt) : (l ++ [r]).find? p = if p r then some r else none := by
  rw [List.find?_append, h]; simp [List.find?_cons]; split <;> simp_all

theorem inv_step (s : State) (op : Op) (h : Inv s) : Inv (step s op).1 := by
  cases op with
  | command kind key intent =>
    simp only [step]
    cases hk : key.bind (s.lookup kind) with
    | some r => simp only; split <;> exact h
    | none =>
      simp only
      split
      · exact h
      · split
        · exact h
        · cases key with
          | none => exact h
          | some k =>
            simp only [Option.bind_some] at hk
            intro r hr
            simp only [State.lookup] at hk ⊢
            simp only [List.mem_append, List.mem_singleton] at hr
            rcases hr with hr | rfl
            · have hold := h r hr
              simp only [State.lookup] at hold
              rw [List.find?_append, hold]; rfl
            · rw [find?_append_of_none hk]; simp
  | close => exact h
  | continueAsNew => simp only [step]; split <;> exact h

theorem retry_returns_receipt (s : State) (h : Inv s) (r : Receipt) (hr : r ∈ s.receipts) :
    step s (.command r.kind (some r.key) r.intent) = (s, .retained r.command) := by
  simp [step, h r hr]

theorem different_intent_conflicts (s : State) (h : Inv s) (r : Receipt) (hr : r ∈ s.receipts)
    (intent : Intent) (hne : r.intent ≠ intent) :
    step s (.command r.kind (some r.key) intent) = (s, .conflict r.command) := by
  simp [step, h r hr, hne]

theorem receipts_kept (s : State) (op : Op) : ∀ r ∈ s.receipts, r ∈ (step s op).1.receipts := by
  intro r hr
  cases op with
  | command kind key intent =>
    simp only [step]
    split
    · split <;> exact hr
    · split
      · exact hr
      · split
        · exact hr
        · cases key <;> simp [hr]
  | close => exact hr
  | continueAsNew => simp only [step]; split <;> exact hr

/-- Whether the key holds a receipt for the command type. -/
def State.reserved (s : State) (kind : Kind) (key : Key) : Prop := (s.lookup kind key).isSome

theorem reserved_step (s : State) (op : Op) (kind : Kind) (key : Key) (h : s.reserved kind key) :
    (step s op).1.reserved kind key := by
  simp only [State.reserved, State.lookup, Option.isSome_iff_exists] at h ⊢
  obtain ⟨r, hr⟩ := h
  have hmem := List.mem_of_find?_eq_some hr
  have hp := List.find?_some hr
  have := receipts_kept s op r hmem
  cases hf : (step s op).1.receipts.find? (fun r => r.kind == kind && r.key == key) with
  | some r' => exact ⟨r', rfl⟩
  | none => exact absurd hp (by simpa using List.find?_eq_none.mp hf r this)

theorem accepted_reserves (s : State) (kind : Kind) (key : Key) (intent : Intent) (c : CommandId)
    (h : (step s (.command kind (some key) intent)).2 = .accepted c) :
    (step s (.command kind (some key) intent)).1.reserved kind key := by
  simp only [step, Option.bind_some] at h ⊢
  cases hk : s.lookup kind key with
  | some r => rw [hk] at h; simp only at h; split at h <;> cases h
  | none =>
    rw [hk] at h; simp only at h ⊢
    split at h
    · cases h
    · split at h
      · cases h
      · rename_i h1 h2
        simp only [Bool.not_eq_true] at h1 h2
        simp only [h1, h2, Bool.false_eq_true, ↓reduceIte]
        simp only [State.reserved, State.lookup] at hk ⊢
        rw [find?_append_of_none hk]; simp

/-- How many of the outcomes admitted a command of `kind` under `key`. -/
def admissions (kind : Kind) (key : Key) : List (Op × Outcome) → Nat
  | [] => 0
  | (.command k (some k') _, .accepted _) :: rest =>
    (if k = kind ∧ k' = key then 1 else 0) + admissions kind key rest
  | _ :: rest => admissions kind key rest

theorem admissions_reserved (kind : Kind) (key : Key) :
    ∀ (ops : List Op) (s : State), s.reserved kind key → admissions kind key (run s ops).1 = 0 := by
  intro ops
  induction ops with
  | nil => intro s _; rfl
  | cons op ops ih =>
    intro s hres
    have hnext := ih (step s op).1 (reserved_step s op kind key hres)
    simp only [run]
    cases op with
    | command k key' intent =>
      cases key' with
      | none => cases (step s (.command k none intent)).2 <;> simpa [admissions] using hnext
      | some k' =>
        cases hout : (step s (.command k (some k') intent)).2 with
        | accepted c =>
          simp only [admissions, hnext]
          split
          · rename_i hkk
            obtain ⟨rfl, rfl⟩ := hkk
            simp only [step, Option.bind_some, State.reserved, Option.isSome_iff_exists] at hout hres
            obtain ⟨r, hr⟩ := hres
            rw [hr] at hout; simp only at hout; split at hout <;> cases hout
          · rfl
        | _ => simp [admissions, hnext]
    | close => simpa [admissions] using hnext
    | continueAsNew => simpa [admissions] using hnext

theorem at_most_one_admission (kind : Kind) (key : Key) :
    ∀ (ops : List Op) (s : State), admissions kind key (run s ops).1 ≤ 1 := by
  intro ops
  induction ops with
  | nil => intro s; simp [run, admissions]
  | cons op ops ih =>
    intro s
    have hnext := ih (step s op).1
    simp only [run]
    cases op with
    | command k key' intent =>
      cases key' with
      | none => cases (step s (.command k none intent)).2 <;> simpa [admissions] using hnext
      | some k' =>
        cases hout : (step s (.command k (some k') intent)).2 with
        | accepted c =>
          simp only [admissions]
          split
          · rename_i hkk
            obtain ⟨rfl, rfl⟩ := hkk
            have := admissions_reserved k k' ops _ (accepted_reserves s k k' intent c hout)
            omega
          · simpa using hnext
        | _ => simpa [admissions] using hnext
    | close => simpa [admissions] using hnext
    | continueAsNew => simpa [admissions] using hnext

end DurableWorkflow.Receipts
