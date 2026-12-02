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

A workflow task can carry this object as a candidate. The worker uses it when
a condition wait authored with `condition_wait_resolution_clock_policy:
"task_start_v1"` returns satisfied in that task. The corresponding
`ConditionWaitSatisfied` event carries the identical object in its payload.
Replay of a committed wait uses the event payload. The event's `recorded_at`
continues to describe insertion time.

A false wake, pending predicate, or unresolved selection leaves the clock at
its previous value. A timeout continues to use the existing condition-timeout
clock rule. A wait without the policy, or a task created without a candidate,
keeps the previous value when satisfied. Existing history is read as stored.

## Authoring and mixed worker pools

Only workers registered with `condition_wait_resolution_clock` can receive the
candidate and author the policy. They may author it when the workflow task sets
`condition_wait_resolution_clock_authoring` to true. The worker pins its
authoring choice to a durable workflow decision and retains it across reopens
of the same logical wait. The opening records the policy in history.

After a run records the policy, workers need the same capability to execute
that run's workflow tasks, queries and update validations. This preserves the
clock through worker replacement, including replay after the wait has closed.
Embedded execution can record the same object when it commits a condition
resolution before resuming user code.
