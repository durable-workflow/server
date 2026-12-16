import DurableWorkflow.Receipts.Model

/-!
# Receipt conformance scenarios

Each scenario starts one workflow instance and sends it signals, keyed or
not, around the run closing or continuing as new. The model computes every
step's outcome; `tests/execution/formal_receipts.rs` sends the same requests
to the Server and compares. A command is named by the model's number for it,
so a scenario checks that a retry returns *the* original command.

A target names a run by its position in the instance: 0 is the first run.
-/

namespace DurableWorkflow.Receipts

structure Scenario where
  id : String
  ops : List Op

def note (key : Option Key) (argument : Int) (target : Option RunId := none) : Op :=
  .command .signal key ⟨"note", [argument], target⟩

def scenarios : List Scenario := [
  ⟨"retry-returns-the-receipt", [
    note "k1" 1, note "k1" 1,
    note "k1" 2,
    .command .signal "k1" ⟨"other", [1], none⟩,
    note none 1, note none 1]⟩,
  ⟨"receipt-outlives-the-run", [
    note "k1" 1, .close,
    note "k1" 1, note "k1" 2,
    note "k2" 1, note "k2" 1]⟩,
  ⟨"receipt-outlives-continue-as-new", [
    note "k1" 1, .continueAsNew,
    note "k1" 1, note "k2" 1,
    note "k3" 1 (some 0), note "k3" 1 (some 1), note "k3" 1 (some 1),
    note "k3" 1]⟩,
  ⟨"target-is-part-of-the-intent", [
    note "k1" 1 (some 0), note "k1" 1,
    note "k1" 1 (some 0),
    note "k2" 1, note "k2" 1 (some 0)]⟩
]

def Scenario.outcomes (sc : Scenario) : List (Op × Outcome) := (run initial sc.ops).1

end DurableWorkflow.Receipts
