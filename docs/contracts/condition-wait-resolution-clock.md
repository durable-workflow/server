# Condition wait resolution clock

An opted-in condition wait can advance the worker's replay clock when a signal
or update satisfies the predicate. The server fixes the instant when it
creates the workflow task for the input or its follow-on predicate evaluation.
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

The first version supports root waits with a nonempty occurrence ID. A
signal task using implicit resolution confirms a true predicate by sending
the physical wait ID as `condition_wait_resolution_clock_wait_id` on the
completion. Native also accepts it on the retained-claim checkpoint that
first commits work after the wait. Core requires ordinary lease completion
for this write. The bound claim must support v1. An ID that does not match
an eligible open wait observed on the claim, or a confirmation submitted
alongside a reopen of the same occurrence, refuses the write. Without
confirmation, a signal task can settle its signal with no commands or reopen
the same occurrence. Commands for other durable work and successful workflow
closure require confirmation. The lease omits a candidate older than the
observed opening of the eligible wait. If the claim has no candidate, history
records the confirmed satisfaction and the clock keeps its previous value. For Native receipt-ordered waits, `resolve_condition_wait`
with `satisfied: true` provides the explicit decision.

A false wake, pending predicate, or unresolved selection leaves the clock at
its previous value. A timeout continues to use the existing condition-timeout
clock rule. A wait without the policy, or a task created without a candidate,
keeps the previous value when satisfied. Existing history is read as stored.

## Authoring and mixed worker pools

Only workers registered with `condition_wait_resolution_clock` can receive the
candidate and author the policy. They may author it when the workflow task sets
`condition_wait_resolution_clock_authoring` to true. The worker pins its
authoring choice to a durable workflow decision and retains it across reopens
of the same logical wait. The opening records the policy in history. Upgrade
all Server replicas that serve the queue before enabling v1 workers to author
the policy. Servers predating v1 cannot enforce its routing fence.

A run that records the policy or a v1 satisfaction requires the capability
for workflow tasks, queries and update validations. This preserves the clock
through worker replacement, including replay after the wait has closed.
Embedded execution records the same object when it commits a condition
resolution before resuming user code. A live import keeps that history and
requires a capable worker even when the embedded opening has no policy.
