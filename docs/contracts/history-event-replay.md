# History event replay kinds

Every history event type published in
[`history-event-payloads.schema.json`](../../resources/platform-protocol-specs/history-event-payloads.schema.json)
has a replay kind declaring what a worker's replay engine must do with it
([Server #2066](https://github.com/durable-workflow/server/issues/2066)).

## The four kinds

| Kind | Replay rule | Examples |
| --- | --- | --- |
| `step` | A step the workflow authored; replay must match it against workflow code | `ActivityScheduled`, `TimerScheduled`, `CancellationScopeOpened` |
| `outcome` | An outcome, input, or cancellation the workflow observes; replay must apply it | `TimerFired`, `ActivityCompleted`, `SignalApplied`, `SignalRejected`, `CooperativeCancellationRequested` |
| `information` | Operational, audit, or schedule metadata; replay may safely ignore it | `StartRejected`, `RepairRequested`, `WorkflowTimeoutCleanupStarted` |
| `run_end` | The terminal event of a run; nothing after it is for this workflow run | `WorkflowCompleted`, `WorkflowFailed`, `WorkflowTerminated`, `WorkflowContinuedAsNew` |

The schema declares the kind for all published event types in
`$defs.historyEventType["x-durable-workflow-replay-kinds"]` and mirrors it on
each payload definition under `$defs.payloads.<EventType>["x-durable-workflow-replay-kind"]`.
A Server unit test fails if any published event type is missing or mismatched.

## What an SDK does with an unknown event type

When a worker encounters an `event_type` it does not recognize:

- **Ignore `information`.** Operational or audit events added by a newer Server
  must not stop an existing run.
- **Refuse everything else (`step`, `outcome`, `run_end`).** Silently skipping
  an unknown step, outcome, or run-end event risks diverging on replay and
  producing wrong side effects.

## Rule for new event types

Because an older SDK does not have the newer Server's schema table, new history
event types follow a payload rule so older workers can tell whether an unknown
event is safely ignorable from the event itself:

1. **New `information` events** must not place workflow-step, scope, wait,
   selection, or operation identity keys in their payload:
   `sequence`, `workflow_sequence`, `operation_sequence`, `turn_sequence`,
   `activity_execution_id`, `child_call_id`, `condition_wait_id`, `scope_id`,
   `selection_group_id`, `service_call_id`, `signal_wait_id`, `timer_id`.
   They may also set `"replay_kind": "information"`.
2. **New `step`, `outcome`, and `run_end` events** must either carry at least
   one of those identity keys in their payload or be gated behind a negotiated
   worker capability so they are never emitted into a run handled by a worker
   that does not understand them.

An SDK reading an unknown `event_type` may ignore it if
`payload.replay_kind == "information"` or if its payload contains none of the
non-ignorable identity keys listed above (also published in
`$defs.historyEventType["x-durable-workflow-replay-kind-rules"]`); otherwise it
must refuse replay.
