import DurableWorkflow.History.Model
import DurableWorkflow.History.Safety
import DurableWorkflow.Lease.Model
import DurableWorkflow.Receipts.Model

/-!
# Executable Lean trace-replay checker (`lake exe trace_check`)

Replays recorded transition logs (from `scripts/perf/soak_chaos.py --trace-name`
or execution tests) directly against the compiled Lean `History`, `Lease`, and
`Receipts` models and invariants (Server #1958).

Line format (tab-separated, `#` comments and empty lines ignored):

  run\t<run_id>\t<allow_abandoned_post_cancel:0|1>
  event\t<seq>\t<event_type>[\t<attempt_id>]
  receipt_run\t<instance_id>
  receipt_op\t<signal|update>\t<key|->\t<name>\t<target_run|->\t<expect>[\t<arg_int>]
  receipt_close
  receipt_continue
  lease_run\t<workflow|activity>\t<abandon:0|1>
  lease_op\t<op>\t...
-/

open DurableWorkflow

namespace TraceCheck

def isTerminalEventType (eventType : String) : Bool :=
  eventType == "WorkflowCompleted" ||
  eventType == "WorkflowFailed" ||
  eventType == "WorkflowCancelled" ||
  eventType == "WorkflowTerminated" ||
  eventType == "WorkflowContinuedAsNew" ||
  eventType == "WorkflowTimedOut"

def isActivitySettlementType (eventType : String) : Bool :=
  eventType == "ActivityCompleted" ||
  eventType == "ActivityFailed" ||
  eventType == "ActivityTimedOut" ||
  eventType == "ActivityCancelled"

/-- Server #971: an abandon-policy activity may still start, heartbeat, retry,
or settle after cooperative `WorkflowCancelled`, while workflow/timer/signal/update
events remain forbidden after terminal closure. -/
def isAbandonedPostCancelEventType (eventType : String) : Bool :=
  isActivitySettlementType eventType ||
  eventType == "ActivityStarted" ||
  eventType == "ActivityHeartbeatRecorded" ||
  eventType == "ActivityRetryScheduled"

structure HistoryRunState where
  runId : String
  allowAbandonedPostCancel : Bool
  expectedSeq : Nat := 1
  terminalSeen : Option String := none
  settledAttempts : List String := []

structure CheckerState where
  historyRun : Option HistoryRunState := none
  receiptState : Option (String × Receipts.State) := none
  leaseState : Option (String × Lease.State) := none
  runsChecked : Nat := 0
  eventsChecked : Nat := 0
  receiptOpsChecked : Nat := 0
  leaseOpsChecked : Nat := 0

def parseNatField (lineNo : Nat) (label raw : String) : Except String Nat :=
  match raw.toNat? with
  | some n => .ok n
  | none => .error s!"line {lineNo}: invalid {label} '{raw}'"

def parseIntField (lineNo : Nat) (label raw : String) : Except String Int :=
  match raw.toInt? with
  | some n => .ok n
  | none => .error s!"line {lineNo}: invalid {label} '{raw}'"

def receiptOutcomeClass : Receipts.Outcome → String
  | .accepted _ => "accepted"
  | .retained _ => "retained"
  | .conflict _ => "conflict"
  | .historicalRun => "historical_run"
  | .rejected _ => "rejected"
  | .done => "done"
  | .refused => "refused"

def leaseOutcomeClass : Lease.Outcome → String
  | .registered _ => "registered"
  | .delivered _ _ _ => "delivered"
  | .accepted => "accepted"
  | .refused _ => "refused"

def processHistoryEvent (st : CheckerState) (lineNo : Nat) (seq : Nat) (eventType : String)
    (attemptId : Option String) : Except String CheckerState := do
  let some run := st.historyRun
    | throw s!"line {lineNo}: 'event' outside of any 'run'"
  if seq != run.expectedSeq then
    throw s!"line {lineNo} ({run.runId}): non-contiguous history sequence: expected {run.expectedSeq}, got {seq} ({eventType})"
  let terminal := isTerminalEventType eventType
  let nextTerminal ← match run.terminalSeen with
    | none =>
      if terminal then pure (some eventType) else pure none
    | some prev =>
      if terminal then
        throw s!"line {lineNo} ({run.runId}): duplicate terminal event '{eventType}' after '{prev}'"
      else if prev == "WorkflowCancelled" && run.allowAbandonedPostCancel && isAbandonedPostCancelEventType eventType then
        pure (some prev)
      else
        throw s!"line {lineNo} ({run.runId}): event '{eventType}' at seq {seq} after terminal '{prev}'"
  let nextSettled ← match attemptId with
    | some aid =>
      if !aid.isEmpty && isActivitySettlementType eventType then
        if run.settledAttempts.contains aid then
          throw s!"line {lineNo} ({run.runId}): duplicate activity attempt settlement '{aid}' at seq {seq}"
        else pure (aid :: run.settledAttempts)
      else pure run.settledAttempts
    | none => pure run.settledAttempts
  let run' : HistoryRunState := {
    run with
    expectedSeq := run.expectedSeq + 1
    terminalSeen := nextTerminal
    settledAttempts := nextSettled
  }
  pure { st with historyRun := some run', eventsChecked := st.eventsChecked + 1 }

def processReceiptOp (st : CheckerState) (lineNo : Nat) (kindStr keyStr name targetStr expected : String)
    (argOpt : Option Int) : Except String CheckerState := do
  let some (instId, rs) := st.receiptState
    | throw s!"line {lineNo}: 'receipt_op' outside of any 'receipt_run'"
  let kind ← match kindStr with
    | "signal" => pure Receipts.Kind.signal
    | "update" => pure Receipts.Kind.update
    | other => throw s!"line {lineNo} ({instId}): unknown receipt kind '{other}'"
  let key := if keyStr == "-" || keyStr.isEmpty then none else some keyStr
  let target ← if targetStr == "-" || targetStr.isEmpty then pure none
    else some <$> parseNatField lineNo "target_run" targetStr
  let args : List Int := match argOpt with
    | some v => [v]
    | none => []
  let (rs', out) := Receipts.step rs (.command kind key ⟨name, args, target⟩)
  let actual := receiptOutcomeClass out
  if actual != expected then
    throw s!"line {lineNo} ({instId}): Receipts.step predicted '{actual}', trace observed '{expected}'"
  pure { st with receiptState := some (instId, rs'), receiptOpsChecked := st.receiptOpsChecked + 1 }

def processLine (st : CheckerState) (lineNo : Nat) (raw : String) : Except String CheckerState := do
  let line := raw.trimAscii.toString
  if line.isEmpty || line.startsWith "#" then
    return st
  let cols := line.splitOn "\t"
  match cols with
  | ["run", runId, allowFlag] =>
    let allow := allowFlag == "1" || allowFlag == "true"
    pure {
      st with
      historyRun := some { runId, allowAbandonedPostCancel := allow }
      runsChecked := st.runsChecked + 1
    }
  | ["event", seqStr, eventType] =>
    let seq ← parseNatField lineNo "sequence" seqStr
    processHistoryEvent st lineNo seq eventType none
  | ["event", seqStr, eventType, attemptId] =>
    let seq ← parseNatField lineNo "sequence" seqStr
    processHistoryEvent st lineNo seq eventType (some attemptId)
  | ["receipt_run", instanceId] =>
    pure { st with receiptState := some (instanceId, Receipts.initial) }
  | ["receipt_op", kindStr, keyStr, name, targetStr, expected] =>
    processReceiptOp st lineNo kindStr keyStr name targetStr expected none
  | ["receipt_op", kindStr, keyStr, name, targetStr, expected, argStr] =>
    let argOpt ← if argStr == "-" || argStr.isEmpty then pure none
      else some <$> parseIntField lineNo "arg_int" argStr
    processReceiptOp st lineNo kindStr keyStr name targetStr expected argOpt
  | ["receipt_close"] =>
    let some (instId, rs) := st.receiptState
      | throw s!"line {lineNo}: 'receipt_close' outside of any 'receipt_run'"
    let (rs', _) := Receipts.step rs .close
    pure { st with receiptState := some (instId, rs'), receiptOpsChecked := st.receiptOpsChecked + 1 }
  | ["receipt_continue"] =>
    let some (instId, rs) := st.receiptState
      | throw s!"line {lineNo}: 'receipt_continue' outside of any 'receipt_run'"
    let (rs', _) := Receipts.step rs .continueAsNew
    pure { st with receiptState := some (instId, rs'), receiptOpsChecked := st.receiptOpsChecked + 1 }
  | ["lease_run", kindStr, abandonFlag] =>
    let kind ← match kindStr with
      | "workflow" => pure Lease.Kind.workflow
      | "activity" => pure Lease.Kind.activity
      | other => throw s!"line {lineNo}: unknown lease kind '{other}'"
    let abandon := abandonFlag == "1" || abandonFlag == "true"
    let init : Lease.State := {
      clock := 0
      ttl := 60
      nextToken := 1
      workers := fun _ => none
      tasks := fun k => if k = 0 then some ⟨kind, 0, .ready, true, abandon, false, true⟩ else none
      settled := []
    }
    pure { st with leaseState := some (kindStr, init) }
  | "lease_op" :: rest =>
    let some (label, ls) := st.leaseState
      | throw s!"line {lineNo}: 'lease_op' outside of any 'lease_run'"
    match rest with
    | ["register", wStr, expected] =>
      let w ← parseNatField lineNo "worker" wStr
      let (ls', out) := Lease.step ls (.register w false)
      let actual := leaseOutcomeClass out
      if actual != expected then
        throw s!"line {lineNo} ({label}): Lease.step register predicted '{actual}', trace observed '{expected}'"
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | ["poll", wStr, admFlag, expected] =>
      let w ← parseNatField lineNo "worker" wStr
      let adm := admFlag == "1" || admFlag == "true"
      let (ls', out) := Lease.step ls (.poll w 0 adm)
      let actual := leaseOutcomeClass out
      if actual != expected then
        throw s!"line {lineNo} ({label}): Lease.step poll predicted '{actual}', trace observed '{expected}'"
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | ["advance", secStr] =>
      let secs ← parseNatField lineNo "seconds" secStr
      let (ls', _) := Lease.step ls (.advance secs)
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | ["expire", expected] =>
      let (ls', out) := Lease.step ls (.expire 0)
      let actual := leaseOutcomeClass out
      if actual != expected then
        throw s!"line {lineNo} ({label}): Lease.step expire predicted '{actual}', trace observed '{expected}'"
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | ["close", mode, expected] =>
      let target ← match mode with
        | "cancelled" => pure Lease.RunState.cancelled
        | "cooperatively_cancelled" => pure Lease.RunState.cooperativelyCancelled
        | "closed" => pure Lease.RunState.closed
        | other => throw s!"line {lineNo} ({label}): unknown close mode '{other}'"
      let (ls', out) := Lease.step ls (.closeRun target)
      let actual := leaseOutcomeClass out
      if actual != expected then
        throw s!"line {lineNo} ({label}): Lease.step close predicted '{actual}', trace observed '{expected}'"
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | [actName, ownerStr, tokenStr, attemptStr, expected] =>
      let owner ← parseNatField lineNo "owner" ownerStr
      let token ← parseNatField lineNo "token" tokenStr
      let attempt ← parseNatField lineNo "attempt" attemptStr
      let claim : Lease.Claim := ⟨0, owner, token, attempt⟩
      let op ← match actName with
        | "admit" => pure (Lease.Op.admit claim)
        | "release" => pure (Lease.Op.release claim)
        | "heartbeat" => pure (Lease.Op.heartbeat claim)
        | "complete" => pure (Lease.Op.complete claim)
        | "fail" => pure (Lease.Op.fail claim false)
        | "fail_retry" => pure (Lease.Op.fail claim true)
        | other => throw s!"line {lineNo} ({label}): unknown lease action '{other}'"
      let (ls', out) := Lease.step ls op
      let actual := leaseOutcomeClass out
      if actual != expected then
        throw s!"line {lineNo} ({label}): Lease.step {actName} predicted '{actual}', trace observed '{expected}'"
      pure { st with leaseState := some (label, ls'), leaseOpsChecked := st.leaseOpsChecked + 1 }
    | _ => throw s!"line {lineNo}: malformed lease_op: {line}"
  | _ => throw s!"line {lineNo}: unknown trace record: {line}"

def checkTrace (content : String) : Except String CheckerState := do
  let lines := content.splitOn "\n"
  let mut st : CheckerState := {}
  let mut idx := 0
  for line in lines do
    idx := idx + 1
    st ← processLine st idx line
  pure st

end TraceCheck

def main (args : List String) : IO UInt32 := do
  let (requireAll, pathOpt) := match args with
    | ["--require-all-models", path] => (true, some path)
    | [path] => (false, some path)
    | _ => (false, none)
  match pathOpt with
  | some path =>
    let content ← if path == "-" then (← IO.getStdin).readToEnd else IO.FS.readFile path
    match TraceCheck.checkTrace content with
    | .ok st =>
      if requireAll && (st.runsChecked == 0 || st.eventsChecked == 0 || st.receiptOpsChecked == 0 || st.leaseOpsChecked == 0) then
        IO.eprintln s!"trace_check failed: expected non-zero coverage across all models (runs={st.runsChecked}, events={st.eventsChecked}, receipt_ops={st.receiptOpsChecked}, lease_ops={st.leaseOpsChecked})"
        return 1
      IO.println s!"trace_check ok: {st.runsChecked} runs, {st.eventsChecked} events, {st.receiptOpsChecked} receipt ops, {st.leaseOpsChecked} lease ops"
      return 0
    | .error err =>
      IO.eprintln s!"trace_check failed: {err}"
      return 1
  | none =>
    IO.eprintln "usage: trace_check [--require-all-models] <trace-file|->"
    return 2
