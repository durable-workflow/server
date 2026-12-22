# Condition wait resolution clock

An opted-in condition wait can advance the worker's replay clock when a signal
satisfies the predicate, or when an update satisfies a receipt-ordered wait.
An update does not advance the clock of any other wait. The server fixes the
instant when it creates the workflow task for the input or its follow-on
predicate evaluation.
The task payload retains the instant across poll retries, re-leases and
workflow task retries.

```json
{
  "condition_wait_resolution_clock": {
    "schema": "durable-workflow.condition-wait-resolution-clock/v1",
    "resolved_at": "2026-11-12T10:00:00.123456Z"
  }
}
```

A workflow task can carry this object as a candidate. It also carries
`condition_wait_resolution_clock_wait_id` to identify the exact physical wait
that can use it. The worker consumes the candidate when that wait, authored
with `condition_wait_resolution_clock_policy: "task_start_v1"`, returns
satisfied. The corresponding
`ConditionWaitSatisfied` event carries the identical object in its payload.
Replay of a committed wait uses the event payload. The event's `recorded_at`
continues to describe insertion time.

The first version supports root waits with a nonempty occurrence ID. An
opening that marks the policy on a wait in a cancellation scope, on a
selection member, or without an occurrence ID is refused with
`invalid_condition_wait_resolution_clock_policy`. A task using implicit
resolution confirms a true predicate by sending the physical wait ID as
`condition_wait_resolution_clock_wait_id` on the first task that runs past
that wait. The worker confirms the wait even when it has no new commands.
The worker can send the confirmation on ordinary completion or on the
retained-claim checkpoint that first commits work after the wait. Native
also accepts it on a waiting-for-history report. A confirmation with no
commands settles the wait and cancels its timeout. The Server schedules a
follow-up task if no workflow task is ready or leased.

For timer, update, and activity-result tasks that pass a marked wait, the
worker confirms the same way. The satisfaction preserves the prior clock
when the claim has no candidate bound to that wait. The claim must support
v1. An ID that does not match an eligible open wait observed on the claim,
or a confirmation submitted alongside a reopen of the same occurrence,
refuses the write. A worker never confirms after an earlier task committed
work produced by that wait's continuation. Later sequence numbers alone
cannot establish that the continuation ran.

Without confirmation, a signal-resumed task on a marked wait records no
`ConditionWaitSatisfied`. It can settle its signal with no commands, reopen
the same occurrence once with any version markers needed to pin the signal view,
or end with a terminal `fail_workflow`. An unconfirmed
`fail_workflow` closes the run with no satisfaction: the open wait closes with
the run and its timeout timer is cancelled with the run's other open work.
This covers a signal handler that throws. Without confirmation the write refuses `complete_workflow`,
`continue_as_new`, and every other command that advances the run, such as
`start_timer`, `schedule_activity`, `start_child_workflow`, `open_signal_wait`
or an `open_condition_wait` for a different occurrence. The refusal reason is
`condition_wait_resolution_clock_confirmation_required`.

A run's cancellation delivered at a condition wait closes the wait, whether
or not it is marked. From then on a signal is applied without it: the worker
sends no confirmation, the Server records no `ConditionWaitSatisfied`, and
every cleanup command is accepted. The delivery covers each condition wait in
its sequence range or its operation range, and a wait that opened again under
the same occurrence ID. There is no separate `ConditionWaitCancelled` event.

When the original marked wait has no fixed deadline, a reopen keeps its key
and definition fingerprint. An untimed wait remains untimed. A timed wait may
report any remaining `timeout_seconds` from zero through its original value.
The original timer stays in place. A mismatch returns
`condition_wait_resolution_clock_wait_mismatch`.

The lease omits a candidate when more than one marked wait is open or when
the candidate predates the observed opening of the eligible wait. It also
omits a stored candidate that is malformed or has an unknown
schema version, as it omits a stale one. In either case a later confirmation
is permitted and records the satisfaction without a clock, so the clock keeps
its previous value. A fired timeout removes its wait from the candidate count.
For Native receipt-ordered waits, `resolve_condition_wait`
with `satisfied: true` provides the explicit decision.

A false wake, pending predicate, or unresolved selection leaves the clock at
its previous value. A timeout continues to use the existing condition-timeout
clock rule. A wait without the policy, or a task created without a candidate,
keeps the previous value when satisfied.

When a signal task commits, Native can record `SignalApplied` using the
handler declaration of the worker that leased it. This covers a run started
before the worker registered and a signal that leaves the predicate false.
The event uses the existing signal and command IDs. Older histories can have
an application linked by `ConditionWaitSatisfied.workflow_signal_id`.
`MessageCursorAdvanced` alone records cursor movement and cannot establish
that a signal handler ran.

On replay of history, an absent `condition_wait_resolution_clock` on
`ConditionWaitSatisfied` preserves the prior portable value, as legacy history
does. Present but invalid evidence makes portable time unavailable from that
point: a value that is not an object, an unknown schema version, or a
`resolved_at` that is not the canonical UTC microsecond form of its instant.
The history retains the recorded value as stored.

## Authoring and mixed worker pools

Only workers registered with `condition_wait_resolution_clock` can receive the
candidate and author the policy. They may author it when the workflow task sets
`condition_wait_resolution_clock_authoring` to true. The worker pins its
authoring choice to a durable workflow decision and retains it across reopens
of the same logical wait. The opening records the policy in history. Upgrade
all Server replicas that serve the queue before enabling v1 workers to author
the policy. Servers predating v1 cannot enforce its routing fence.

A run that records the policy, or a `ConditionWaitSatisfied` carrying the
`condition_wait_resolution_clock` field, requires the capability for workflow
tasks, queries and update validations. This preserves the clock through worker
replacement, including replay after the wait has closed. When the run type has
no active worker with the capability on its task queue, the ready task waits and the
run diagnostics report `condition_wait_resolution_clock_worker_unavailable`.
A query is refused with
`query_worker_condition_wait_resolution_clock_unsupported`, an update
validation with `update_validator_condition_wait_resolution_clock_unsupported`,
and an accepted task offer with
`condition_wait_resolution_clock_worker_required`.
Embedded execution records the same object when it commits a condition
resolution before resuming user code. A live import keeps that history and
requires a capable worker even when the embedded opening has no policy.
