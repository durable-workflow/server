import DurableWorkflow.Versioning.Model

/-!
# Staged patch conformance scenarios

Each scenario drives one run on one task queue. The model computes every
step's outcome; `tests/execution/formal_versioning.rs` performs the same
requests on the Server and compares. After a turn completes, the replay
signals the run so that it has a next workflow task, which the model's
single claim slot stands for.
-/

namespace DurableWorkflow.Versioning

structure Scenario where
  id : String
  ops : List Op

open Op in
def scenarios : List Scenario := [
  ⟨"activation-waits-for-every-worker", [
    register 1 ["rate"], register 2 [], stage "rate",
    activate "rate", register 2 ["rate"], activate "rate",
    activate "rate", stage "rate", activate "other"]⟩,
  ⟨"inactive-change-records-the-old-path", [
    register 1 ["rate"], stage "rate", poll 1,
    record 1 "rate" 1, record 1 "rate" (-1),
    poll 1, record 1 "rate" (-1), finish 1]⟩,
  ⟨"active-change-records-the-new-path", [
    register 1 ["rate"], register 2 ["rate"], stage "rate", activate "rate", poll 1,
    record 1 "rate" (-1), record 1 "rate" 1,
    register 3 [], poll 3, poll 2, finish 2]⟩,
  ⟨"the-claim-freezes-the-rollout", [
    register 1 ["rate"], stage "rate", poll 1, activate "rate",
    record 1 "rate" 1, record 1 "rate" (-1)]⟩,
  ⟨"an-unready-change-refuses-the-new-path", [
    register 1 ["rate"], stage "rate", activate "rate", poll 1,
    register 2 [], record 1 "rate" 1, retire 2, record 1 "rate" 1]⟩,
  ⟨"only-the-holder-records", [
    register 1 ["rate"], register 2 ["rate"], stage "rate", poll 1,
    record 2 "rate" (-1), finish 2, poll 2, record 1 "rate" (-1)]⟩,
  ⟨"an-unstaged-change-does-not-gate", [
    register 1 [], poll 1, record 1 "other" 1,
    register 2 [], poll 2, finish 2]⟩
]

def Scenario.outcomes (sc : Scenario) : List (Op × Outcome) := (run initial sc.ops).1

end DurableWorkflow.Versioning
