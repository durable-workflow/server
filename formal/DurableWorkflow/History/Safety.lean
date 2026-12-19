import DurableWorkflow.History.Model

/-!
# History monotonicity and claim-cut fencing safety proofs

* `history_contiguous`: `events.map (·.seq) = List.range' 1 events.length`.
* `history_strictly_monotone`: for any `i < j`, `events[i].seq < events[j].seq`.
* `at_most_one_terminal_event`: at most one event in `events` is terminal.
* `non_abandoned_closed_terminal_last`: once closed without cooperative
  cancellation, the terminal event is the last event in `events`.
* `selection_single_winner`: once a selection resolves to `(winner, seq)`,
  neither `winner` nor `seq` ever changes.
* `signal_behind_selection_fenced`: a signal claim whose `cut < resolvedSeq`
  while the signal is `received` is fenced (`fencedSelectionBehindCut`),
  leaving history and signal status unchanged (Server #1875).
* `update_behind_wake_fenced`: an update claim whose `cut < resolvedSeq` is
  fenced (`fencedUpdateBehindWake`), leaving history unchanged (Server #1811).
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
    (sel : SelectionState) (sig : SignalStatus) (lw : Option Nat) (cl : Option ClaimKind) :
    Inv { s with selection := sel, signalStatus := sig, lastWaitResolvedSeq := lw, activeClaim := cl } :=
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
      exact inv_set_fields h1 .waiting s.signalStatus s.lastWaitResolvedSeq s.activeClaim
  | receiveSignal =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by
        cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .signalReceived rfl
      exact inv_set_fields h1 s.selection .received s.lastWaitResolvedSeq s.activeClaim
  | claimOrdinary =>
    simp only [step]
    split
    · exact hs
    · exact inv_set_fields hs s.selection s.signalStatus s.lastWaitResolvedSeq (some .ordinary)
  | claimSignal =>
    simp only [step]
    split
    · exact hs
    · exact inv_set_fields hs s.selection s.signalStatus s.lastWaitResolvedSeq (some (.signal s.events.length))
  | claimUpdate =>
    simp only [step]
    split
    · exact hs
    · exact inv_set_fields hs s.selection s.signalStatus s.lastWaitResolvedSeq (some (.update s.events.length))
  | resolveSelection winner =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      cases hsel : s.selection with
      | waiting =>
        have h1 := inv_append_open hs hopen (.selectionResolved winner) rfl
        exact inv_set_fields h1 (.resolved winner (s.events.length + 1)) s.signalStatus
          (some (s.events.length + 1)) s.activeClaim
      | none => exact hs
      | resolved _ _ => exact hs
  | resolveWait =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      have h1 := inv_append_open hs hopen .waitResolved rfl
      exact inv_set_fields h1 s.selection s.signalStatus (some (s.events.length + 1)) s.activeClaim
  | completeSignalClaim =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      cases hc : s.activeClaim with
      | none => exact hs
      | some ck =>
        cases ck with
        | ordinary => exact hs
        | update _ => exact hs
        | signal cut =>
          simp only []
          split
          · exact hs
          · cases hsel : s.selection with
            | resolved w rseq =>
              simp only []
              split
              · exact inv_set_fields hs (.resolved w rseq) s.signalStatus s.lastWaitResolvedSeq none
              · have h1 := inv_append_open hs hopen .signalApplied rfl
                exact inv_set_fields h1 _ _ _ _
            | waiting =>
              have h1 := inv_append_open hs hopen .signalApplied rfl
              exact inv_set_fields h1 (.resolved .signal (s.events.length + 1)) .applied
                (some (s.events.length + 1)) none
            | none =>
              have h1 := inv_append_open hs hopen .signalApplied rfl
              exact inv_set_fields h1 s.selection .applied s.lastWaitResolvedSeq none
  | completeUpdateClaim =>
    simp only [step]
    split
    · exact hs
    · rename_i h
      have hopen : s.runOpen = true := by cases ho : s.runOpen <;> simp_all
      cases hc : s.activeClaim with
      | none => exact hs
      | some ck =>
        cases ck with
        | ordinary => exact hs
        | signal _ => exact hs
        | update cut =>
          simp only []
          cases hlw : s.lastWaitResolvedSeq with
          | none =>
            have h1 := inv_append_open hs hopen .updateApplied rfl
            exact inv_set_fields h1 s.selection s.signalStatus s.lastWaitResolvedSeq none
          | some rseq =>
            simp only []
            split
            · exact inv_set_fields hs s.selection s.signalStatus (some rseq) none
            · have h1 := inv_append_open hs hopen .updateApplied rfl
              exact inv_set_fields h1 _ _ _ _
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
  | claimUpdate => simp [step]; split <;> simp [h]
  | resolveSelection _ => simp [step]; split <;> simp [h]
  | resolveWait => simp [step]; split <;> simp [appendEvent, h]
  | completeSignalClaim =>
    simp only [step]
    split
    · exact h
    · cases s.activeClaim with
      | none => exact h
      | some ck =>
        cases ck with
        | ordinary => exact h
        | update _ => exact h
        | signal cut =>
          simp only []
          split
          · exact h
          · simp only [h]
            split <;> simp [appendEvent, h]
  | completeUpdateClaim =>
    simp only [step]
    split
    · exact h
    · cases s.activeClaim with
      | none => exact h
      | some ck =>
        cases ck with
        | ordinary => exact h
        | signal _ => exact h
        | update cut =>
          simp only []
          cases s.lastWaitResolvedSeq with
          | none => simp [appendEvent, h]
          | some rseq =>
            by_cases hgt : rseq > cut <;> simp [hgt, appendEvent, h]
  | closeRun _ => simp [step]; split <;> simp [appendEvent, h]
  | settleAbandonedActivity => simp [step]; split <;> simp [appendEvent, h]

/-- Server #1875: a signal claim delivered at `cut` before a selection resolved
at `resolvedSeq > cut` is fenced, leaving history and signal status unchanged
and releasing the claim for redelivery. -/
theorem signal_behind_selection_fenced {s : State} {cut resolvedSeq : Nat} {w : Winner}
    (hopen : s.runOpen = true)
    (hclaim : s.activeClaim = some (.signal cut))
    (hsig : s.signalStatus = .received)
    (hsel : s.selection = .resolved w resolvedSeq)
    (hbehind : resolvedSeq > cut) :
    step s .completeSignalClaim = ({ s with activeClaim := none }, .fencedSelectionBehindCut resolvedSeq) := by
  simp [step, hopen, hclaim, hsig, hsel, hbehind]

/-- Server #1811: an update claim delivered at `cut` before a wait resolved at
`resolvedSeq > cut` is fenced, leaving history unchanged and releasing the claim
for redelivery. -/
theorem update_behind_wake_fenced {s : State} {cut resolvedSeq : Nat}
    (hopen : s.runOpen = true)
    (hclaim : s.activeClaim = some (.update cut))
    (hwait : s.lastWaitResolvedSeq = some resolvedSeq)
    (hbehind : resolvedSeq > cut) :
    step s .completeUpdateClaim = ({ s with activeClaim := none }, .fencedUpdateBehindWake resolvedSeq) := by
  simp [step, hopen, hclaim, hwait, hbehind]

end DurableWorkflow.History
