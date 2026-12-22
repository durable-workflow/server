import DurableWorkflow.Lease.Extended

/-!
# Conformance scenarios for the extended lease lifecycle model

Covers cooperative cancellation handshake + cleanup deadline sweep, worker
session lifecycle (create, reuse, owner fencing, limit, expiry, reacquire,
permanent close, deregistration orphaning), and delivery offers. Replayed over
HTTP in `tests/execution/formal_lease_extended.rs`.
-/

namespace DurableWorkflow.LeaseExtended

structure Scenario where
  id : String
  kind : TaskKind
  abandon : Bool := false
  ops : List Op

def initialFor (kind : TaskKind) (abandon : Bool := false) : State where
  clock := 0
  ttl := 60
  nextToken := 1
  stage := .running
  workers := fun _ => none
  tasks := fun k => if k = 0 then some ⟨kind, 0, .ready, abandon⟩ else none
  sessions := []
  settled := []

def Scenario.outcomes (sc : Scenario) : List (Op × Outcome) :=
  (run (initialFor sc.kind sc.abandon) sc.ops).1

open Op in
def scenarios : List Scenario := [
  ⟨"cooperative-cancel-handshake-grants-abandon", .activity, true, [
    registerWorker 0 2,
    offerTask 0 0 false,
    requestCancel 60,
    deliverCancel,
    closeCooperatively,
    completeTask ⟨0, 0, 1, 1⟩
  ]⟩,
  ⟨"cleanup-deadline-sweep-denies-abandon", .activity, true, [
    registerWorker 0 2,
    offerTask 0 0 false,
    requestCancel 10,
    advance 15,
    sweep,
    closeCooperatively,
    completeTask ⟨0, 0, 1, 1⟩
  ]⟩,
  ⟨"direct-close-denies-abandon", .activity, true, [
    registerWorker 0 2,
    offerTask 0 0 false,
    closeDirect,
    completeTask ⟨0, 0, 1, 1⟩
  ]⟩,
  ⟨"worker-session-lifecycle-and-fencing", .activity, false, [
    registerWorker 0 2,
    registerWorker 1 2,
    createSession 0 1 60 300,
    createSession 0 1 60 300,
    createSession 1 1 60 300,
    heartbeatSession 1 1 60,
    heartbeatSession 0 1 60,
    createSession 0 2 10 300,
    createSession 0 3 60 300,
    advance 15,
    sweep,
    createSession 1 2 60 300,
    closeSession 0 1,
    closeSession 0 1,
    createSession 0 1 60 300,
    deregisterWorker 1,
    heartbeatSession 1 2 60
  ]⟩,
  ⟨"delivery-offer-admit-and-sweep-expiry", .activity, false, [
    registerWorker 0 1,
    offerTask 0 0 true,
    completeTask ⟨0, 0, 1, 1⟩,
    admitOffer ⟨0, 0, 1, 1⟩,
    advance 65,
    sweep,
    completeTask ⟨0, 0, 1, 1⟩,
    offerTask 0 0 true,
    admitOffer ⟨0, 0, 1, 2⟩,
    completeTask ⟨0, 0, 1, 2⟩
  ]⟩,
  -- The replaced process still holds the attempt: deregistering the new
  -- registration leaves it alone, and the claiming token completes it.
  ⟨"deregistration-keeps-a-leftover-attempt", .activity, false, [
    registerWorker 0 1,
    offerTask 0 0 false,
    registerWorker 0 1,
    offerTask 0 0 false,
    deregisterWorker 0,
    registerWorker 1 1,
    offerTask 1 0 false,
    completeTask ⟨0, 0, 2, 1⟩,
    completeTask ⟨0, 0, 1, 1⟩
  ]⟩,
  ⟨"deregistration-ends-its-own-attempt", .activity, false, [
    registerWorker 0 1,
    offerTask 0 0 false,
    deregisterWorker 0,
    completeTask ⟨0, 0, 1, 1⟩,
    registerWorker 1 1,
    offerTask 1 0 false,
    completeTask ⟨0, 1, 2, 2⟩
  ]⟩
]

end DurableWorkflow.LeaseExtended
