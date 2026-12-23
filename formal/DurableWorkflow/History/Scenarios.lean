import DurableWorkflow.History.Model

/-!
# History monotonicity and hand-out conformance scenarios

Drives what a hand-out decides (#2166): a signal wins its selection when its task
is handed out, and an answer is recorded beside a wait that ended meanwhile. Also
contiguous terminal history transitions. Replayed over HTTP in
`tests/execution/formal_history.rs`.
-/

namespace DurableWorkflow.History

structure Scenario where
  id : String
  ops : List Op

def Scenario.outcomes (sc : Scenario) : List (Op × Outcome) :=
  (run initial sc.ops).1

open Op in
def scenarios : List Scenario := [
  ⟨"child-wins-selection-before-the-signal-is-handed-out", [
    openSelection,
    receiveSignal,
    resolveSelection .child,
    claimSignal,
    completeSignalClaim,
    closeRun .completed,
    receiveSignal
  ]⟩,
  ⟨"handed-out-signal-wins-selection-before-child", [
    openSelection,
    receiveSignal,
    claimSignal,
    resolveSelection .child,
    completeSignalClaim,
    closeRun .completed
  ]⟩,
  ⟨"update-is-answered-beside-a-wait-that-ended", [
    claimUpdate,
    resolveWait,
    completeUpdateClaim,
    closeRun .completed,
    claimUpdate
  ]⟩,
  ⟨"direct-close-refuses-later-events", [
    closeRun .completed,
    openSelection,
    receiveSignal,
    resolveWait,
    settleAbandonedActivity
  ]⟩,
  ⟨"cooperatively-cancelled-allows-abandoned-activity", [
    closeRun .cooperativelyCancelled,
    settleAbandonedActivity,
    receiveSignal,
    closeRun .terminated
  ]⟩
]

end DurableWorkflow.History
