import DurableWorkflow.History.Model

/-!
# History monotonicity and claim-cut fencing conformance scenarios

Drives selection/signal claim-cut fencing (#1875), update-behind-wake fencing
(#1811), and contiguous terminal history transitions. Replayed over HTTP in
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
  ⟨"signal-behind-selection-fenced-then-redelivered", [
    openSelection,
    receiveSignal,
    claimSignal,
    resolveSelection .child,
    completeSignalClaim,
    claimSignal,
    completeSignalClaim,
    closeRun .completed,
    receiveSignal
  ]⟩,
  ⟨"signal-wins-open-selection-before-child", [
    openSelection,
    receiveSignal,
    claimSignal,
    completeSignalClaim,
    resolveSelection .child,
    closeRun .completed
  ]⟩,
  ⟨"update-behind-wake-fenced-then-redelivered", [
    claimUpdate,
    resolveWait,
    completeUpdateClaim,
    claimUpdate,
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
