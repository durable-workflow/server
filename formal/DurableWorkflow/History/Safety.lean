import DurableWorkflow.History.Model

/-!
# History monotonicity and hand-out safety proofs

* `history_contiguous`: `events.map (·.seq) = List.range' 1 events.length`.
* `history_strictly_monotone`: for any `i < j`, `events[i].seq < events[j].seq`.
* `at_most_one_terminal_event`: at most one event in `events` is terminal.
* `non_abandoned_closed_terminal_last`: once closed without cooperative
  cancellation, the terminal event is the last event in `events`.
* `selection_single_winner`: once a selection resolves to `(winner, seq)`,
  neither `winner` nor `seq` ever changes.
* `handed_out_signal_wins`: a signal that is handed out while a selection waits
  has won it. With `selection_single_winner`, no later child or timer changes
  that (Server #1875, #2166).
* `applied_update_answer_recorded`: the answer to an applied update is recorded,
  whatever was recorded since its task was handed out (Server #1811, #2166).
-/

namespace DurableWorkflow.History

def terminalCount (events : List Event) : Nat :=
  (events.filter fun e => e.kind.isTerminal).length

def Contiguous (events : List Event) : Prop :=
  events.map (·.seq) = List.range' 1 events.length

structure Inv (s : State) : Prop where
  contiguous : Contiguous s.events
  nonempty : 0 < s.events.length
  open_no_terminal : s.runOpen = true → terminalCount s.events = 0
  closed_one_terminal : s.runOpen = false → terminalCount s.events = 1
  closed_direct_terminal_last :
    s.runOpen = false → s.cooperativelyCancelled = false →
      ∃ e, s.events.getLast? = some e ∧ e.kind.isTerminal = true
  coop_requires_closed : s.cooperativelyCancelled = true → s.runOpen = false

private theorem contiguous_append {events : List Event} (h : Contiguous events) (kind : EventKind) :
    Contiguous (events ++ [⟨events.length + 1, kind⟩]) := by
  unfold Contiguous at *
  rw [List.map_append, h, List.length_append, List.length_singleton, List.map_singleton, List.range'_concat]
  simp [Nat.add_comm]

private theorem terminalCount_append_nonterm (events : List Event) (kind : EventKind)
    (hk : kind.isTerminal = false) :
    terminalCount (events ++ [⟨events.length + 1, kind⟩]) = terminalCount events := by
  unfold terminalCount
  simp [List.filter_append, hk]

private theorem terminalCount_append_term (events : List Event) (r : TerminalReason) :
    terminalCount (events ++ [⟨events.length + 1, .terminal r⟩]) = terminalCount events + 1 := by
  unfold terminalCount
  simp [List.filter_append, EventKind.isTerminal]

theorem inv_initial : Inv initial where
  contiguous := rfl
  nonempty := by decide
  open_no_terminal := by intro _; rfl
  closed_one_terminal := by intro h; cases h
  closed_direct_terminal_last := by intro h; cases h
  coop_requires_closed := by intro h; cases h

private theorem inv_append_open {s : State} (hs : Inv s) (hopen : s.runOpen = true)
    (kind : EventKind) (hk : kind.isTerminal = false) :
    Inv (appendEvent s kind).1 := by
  have hnc : s.cooperativelyCancelled = false := by
    cases hc : s.cooperativelyCancelled
    · rfl
    · have := hs.coop_requires_closed hc; rw [hopen] at this; cases this
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact contiguous_append hs.contiguous kind
  · simp [appendEvent]
  · intro _
    simpa [appendEvent, terminalCount_append_nonterm _ _ hk] using hs.open_no_terminal hopen
  · intro hclosed
    simp [appendEvent, hopen] at hclosed
  · intro hclosed
    simp [appendEvent, hopen] at hclosed
  · intro hc
    simp [appendEvent, hnc] at hc

private theorem inv_set_fields {s : State} (hs : Inv s)
    (sel : SelectionState) (sig : SignalStatus) (cl : Option ClaimKind) :
    Inv { s with selection := sel, signalStatus := sig, activeClaim := cl } :=
  ⟨hs.contiguous, hs.nonempty, hs.open_no_terminal, hs.closed_one_terminal,
    hs.closed_direct_terminal_last, hs.coop_requires_closed⟩

theorem inv_step {s : State} (hs : Inv s) (op : Op) : Inv (step s op).1 := by
  cases op with
  | openSelection =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .selectionOpened rfl
      exact inv_set_fields h1 .waiting s.signalStatus s.activeClaim
  | receiveSignal =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .signalReceived rfl
      exact inv_set_fields h1 s.selection .received s.activeClaim
  | claimOrdinary =>
    simp only [step]
    split
    · exact hs
    · exact inv_set_fields hs s.selection s.signalStatus (some .ordinary)
  | claimSignal =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .signalApplied rfl
      exact inv_set_fields h1 _ .applied (some .signal)
  | claimUpdate =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .updateApplied rfl
      exact inv_set_fields h1 s.selection s.signalStatus (some .update)
  | resolveSelection winner =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      cases hsel : s.selection with
      | waiting =>
        have h1 := inv_append_open hs hopen (.selectionResolved winner) rfl
        exact inv_set_fields h1 (.resolved winner (s.events.length + 1)) s.signalStatus s.activeClaim
      | none => exact hs
      | resolved _ _ => exact hs
  | resolveWait =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      exact inv_append_open hs hopen .waitResolved rfl
  | completeSignalClaim =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .stepRecorded rfl
      exact inv_set_fields h1 s.selection s.signalStatus none
  | completeUpdateClaim =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .updateAnswered rfl
      exact inv_set_fields h1 s.selection s.signalStatus none
  | closeRun reason =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
      · exact contiguous_append hs.contiguous (.terminal reason)
      · simp [appendEvent]
      · intro ho; cases ho
      · intro _
        rw [appendEvent, terminalCount_append_term, hs.open_no_terminal hopen]
      · intro _ _
        refine ⟨⟨s.events.length + 1, .terminal reason⟩, ?_, rfl⟩
        simp [appendEvent]
      · intro _; rfl
  | settleAbandonedActivity =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hclosed : s.runOpen = false := by cases ho : s.runOpen <;> simp_all
      have hcoop : s.cooperativelyCancelled = true := by cases hc : s.cooperativelyCancelled <;> simp_all
      refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
      · exact contiguous_append hs.contiguous .abandonedActivitySettled
      · simp [appendEvent]
      · intro ho; simp [appendEvent, hclosed] at ho
      · intro _
        simpa [appendEvent, terminalCount_append_nonterm s.events .abandonedActivitySettled rfl] using
          hs.closed_one_terminal hclosed
      · intro _ hnc
        simp [appendEvent, hcoop] at hnc
      · intro _; exact hclosed

theorem inv_run {s : State} (hs : Inv s) (ops : List Op) : Inv (run s ops).2 := by
  induction ops generalizing s with
  | nil => exact hs
  | cons op ops ih => exact ih (inv_step hs op)

theorem history_contiguous {s : State} (hs : Inv s) : Contiguous s.events := hs.contiguous

theorem history_strictly_monotone {s : State} (hs : Inv s) {i j : Nat}
    (hij : i < j) (hj : j < s.events.length) :
    (s.events[i]'(by omega)).seq < (s.events[j]'hj).seq := by
  have hc := hs.contiguous
  unfold Contiguous at hc
  have hi : i < s.events.length := by omega
  have h1 : (s.events.map (·.seq))[i]'(by simp [hi]) = (List.range' 1 s.events.length)[i]'(by simp [hi]) := by
    simp [hc]
  have h2 : (s.events.map (·.seq))[j]'(by simp [hj]) = (List.range' 1 s.events.length)[j]'(by simp [hj]) := by
    simp [hc]
  simp only [List.getElem_map, List.getElem_range'] at h1 h2
  omega

theorem at_most_one_terminal_event {s : State} (hs : Inv s) : terminalCount s.events ≤ 1 := by
  cases ho : s.runOpen
  · have := hs.closed_one_terminal ho; omega
  · have := hs.open_no_terminal ho; omega

theorem non_abandoned_closed_terminal_last {s : State} (hs : Inv s)
    (hclosed : s.runOpen = false) (hdirect : s.cooperativelyCancelled = false) :
    ∃ e, s.events.getLast? = some e ∧ e.kind.isTerminal = true :=
  hs.closed_direct_terminal_last hclosed hdirect

/-- Once a selection resolves to `(winner, atSeq)`, no transition changes its
winner or resolution sequence. -/
theorem selection_single_winner {s : State} {w : Winner} {atSeq : Nat}
    (h : s.selection = .resolved w atSeq) (op : Op) :
    (step s op).1.selection = .resolved w atSeq := by
  cases op with
  | openSelection => simp [step, h]
  | receiveSignal => simp [step]; split <;> simp [appendEvent, h]
  | claimOrdinary => simp [step]; split <;> simp [h]
  | claimSignal => simp [step]; split <;> simp [h]
  | claimUpdate => simp [step]; split <;> simp [appendEvent, h]
  | resolveSelection _ => simp [step]; split <;> simp [h]
  | resolveWait => simp [step]; split <;> simp [appendEvent, h]
  | completeSignalClaim => simp [step]; split <;> simp [appendEvent, h]
  | completeUpdateClaim => simp [step]; split <;> simp [appendEvent, h]
  | closeRun _ => simp [step]; split <;> simp [appendEvent, h]
  | settleAbandonedActivity => simp [step]; split <;> simp [appendEvent, h]

/-- Server #2166: a signal that is handed out while a selection waits wins it, at
the sequence of its own application. -/
theorem handed_out_signal_wins {s : State}
    (hopen : s.runOpen = true)
    (hclaim : s.activeClaim = none)
    (hsig : s.signalStatus = .received)
    (hsel : s.selection = .waiting) :
    (step s .claimSignal).1.selection = .resolved .signal (s.events.length + 1) := by
  simp [step, hopen, hclaim, hsig, hsel, appendEvent]

/-- Server #2166: the answer to an applied update is recorded in any state of its
open run, so whatever ended since the hand-out doesn't refuse it. -/
theorem applied_update_answer_recorded {s : State}
    (hopen : s.runOpen = true)
    (hclaim : s.activeClaim = some .update) :
    (step s .completeUpdateClaim).2 = .appended (s.events.length + 1) := by
  simp [step, hopen, hclaim, appendEvent]

end DurableWorkflow.History
