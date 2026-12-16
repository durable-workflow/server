import DurableWorkflow.Compensation.Model

/-!
# Compensation conformance scenarios

Each scenario registers named compensations and compensates once or more,
saying which registrations fail. The model computes the registrations that
run, in order, and the failures reported. Each SDK replays the scenarios
against its saga helper. Go alone offers `ContinueOnError`; the other SDKs
skip a scenario that sets it.
-/

namespace DurableWorkflow.Compensation

structure Scenario where
  id : String
  ops : List Op

open Op in
def scenarios : List Scenario := [
  ⟨"nothing-to-compensate", [compensate [] false]⟩,
  ⟨"last-registered-runs-first", [add "release-seat", add "refund-card", add "cancel-hotel",
    compensate [] false]⟩,
  ⟨"the-first-failure-stops-the-unwind", [add "a", add "b", add "c", add "d",
    compensate [3, 1] false]⟩,
  ⟨"the-last-registered-fails", [add "a", add "b", compensate [2] false]⟩,
  ⟨"the-first-registered-fails", [add "a", add "b", add "c", compensate [1] false]⟩,
  ⟨"continue-on-error-runs-every-compensation", [add "a", add "b", add "c", add "d",
    compensate [3, 1] true]⟩,
  ⟨"a-saga-compensates-once", [add "a", add "b", compensate [1] false,
    compensate [] false, add "c"]⟩
]

def Scenario.continueOnError (sc : Scenario) : Bool :=
  sc.ops.any fun | .compensate _ true => true | _ => false

def Scenario.outcomes (sc : Scenario) : List (Op × Outcome) := (run initial sc.ops).1

end DurableWorkflow.Compensation
