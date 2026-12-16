import DurableWorkflow.Compensation.Model

/-!
# Compensation order

* `unwind_prefix`: the compensations that ran are a prefix of the reverse
  registration order: the last registered runs first and none is skipped.
* `unwind_all`: with no failure, or with `continueOnError`, every
  compensation runs, last registered first.
* `unwind_stops`: by default the unwind stops at the first failure, which
  is the only failure reported and the last compensation run.
* `unwind_failed_sublist`: the failures reported are exactly the
  compensations that ran and failed, in the order they ran.
* `compensate_once`: a second compensation runs nothing and returns the
  first result, and `add_after_compensate` refuses a late registration.
-/

namespace DurableWorkflow.Compensation

theorem unwind_prefix (fails : List Nat) (c : Bool) (orders : List Nat) :
    (unwind fails c orders).1 <+: orders := by
  induction orders with
  | nil => simp [unwind]
  | cons o rest ih =>
    simp only [unwind]
    split
    · split
      · exact List.prefix_cons_inj o |>.mpr ih
      · exact List.cons_prefix_cons.mpr ⟨rfl, List.nil_prefix⟩
    · exact List.prefix_cons_inj o |>.mpr ih

theorem unwind_all (fails : List Nat) (c : Bool) (orders : List Nat)
    (h : c = true ∨ ∀ o ∈ orders, fails.contains o = false) :
    (unwind fails c orders).1 = orders := by
  induction orders with
  | nil => rfl
  | cons o rest ih =>
    have ih' := ih (by
      rcases h with h | h
      · exact .inl h
      · exact .inr fun o' ho' => h o' (List.mem_cons_of_mem o ho'))
    simp only [unwind]
    by_cases hf : fails.contains o = true
    · rcases h with hc | h
      · subst hc; simp only [hf, ite_true]; rw [ih']
      · rw [h o List.mem_cons_self] at hf; cases hf
    · simp only [hf, Bool.false_eq_true, ite_false]; rw [ih']

theorem unwind_failed (fails : List Nat) (c : Bool) (orders : List Nat) :
    (unwind fails c orders).2 = (unwind fails c orders).1.filter fails.contains := by
  induction orders with
  | nil => rfl
  | cons o rest ih =>
    simp only [unwind]
    by_cases hf : fails.contains o = true
    · by_cases hc : c = true
      · subst hc; simp only [hf, ite_true, List.filter_cons]; rw [ih]
      · simp only [hf, hc, Bool.false_eq_true, ite_true, ite_false, List.filter_cons, List.filter_nil]
    · simp only [hf, Bool.false_eq_true, ite_false, List.filter_cons]; exact ih

theorem unwind_stops (fails : List Nat) (orders : List Nat) :
    (unwind fails false orders).2.length ≤ 1 ∧
      ∀ f ∈ (unwind fails false orders).2, (unwind fails false orders).1.getLast? = some f := by
  induction orders with
  | nil => simp [unwind]
  | cons p rest ih =>
    simp only [unwind]
    split
    · simp
    · obtain ⟨hlen, hlast⟩ := ih
      refine ⟨hlen, fun f hf => ?_⟩
      have := hlast f hf
      cases hr : (unwind fails false rest).1 with
      | nil => rw [hr] at this; simp at this
      | cons x xs => rw [hr] at this; simp [List.getLast?_cons_cons, this]

theorem compensate_once (s : Saga) (ran failed : List Nat) (h : s.result = some (ran, failed))
    (fails : List Nat) (c : Bool) :
    step s (.compensate fails c) = (s, .compensated ran failed) := by
  simp [step, h]

theorem add_after_compensate (s : Saga) (name : String) (h : s.result.isSome) :
    step s (.add name) = (s, .refused) := by
  cases hr : s.result with
  | none => simp [hr] at h
  | some r => simp [step, hr]

theorem compensate_reverse (s : Saga) (fails : List Nat) (c : Bool) (h : s.result = none) :
    ∃ ran failed, step s (.compensate fails c) = ({ s with result := some (ran, failed) }, .compensated ran failed) ∧
      ran <+: reverseOrders s ∧ failed = ran.filter fails.contains := by
  refine ⟨(unwind fails c (reverseOrders s)).1, (unwind fails c (reverseOrders s)).2, ?_, unwind_prefix .., unwind_failed ..⟩
  simp [step, h]

end DurableWorkflow.Compensation
