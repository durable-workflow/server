# How an open condition wait ends

A worker evaluates its conditions with every signal and update. When one comes
true, the worker says so in the same completion, with one
`resolve_condition_wait` for each condition:

```json
{"type": "resolve_condition_wait", "condition_wait_id": "01J…", "satisfied": true, "input_receipt_sequence": 12}
```

`input_receipt_sequence` is the history sequence of the `SignalReceived` or
`UpdateAccepted` that made it true. The Server records `ConditionWaitSatisfied`,
ends the wait's pending time limit, and decides the race if the wait stands in
one.

One rule says whether an input can end a wait. It is the same for a wait alone,
in a race, in a group, in a nested group and in a cancellation scope, and it
doesn't matter whether another wait opened later:

- The wait is open. It wasn't cancelled, and its time limit hasn't passed.
- The workflow applied the input after the wait opened.

Otherwise the completion is refused with `409 condition_wait_outcome_mismatch`,
and nothing is recorded. It is refused too when the race was decided after the
worker claimed the task. The winner stays, and the next turn sees it.

The Server advertises `settle_any_condition_wait: true` in the
`server_capabilities` of every worker answer. The worker registers
`condition_wait_update_settlement`. If the Server advertises only
`condition_wait_update_settlement`, an SDK may send the command only after an
update, and only for a wait outside groups, races and scopes that no newer wait
follows.

## Workers that don't send it after a signal

A completion after a signal that names no condition works as before: the Server
ends the newest open condition, together with the open conditions of its group.
The worker opens the ones that are still false again. An older condition that the
same signal made true stays open, because the Server can't know about it.

As soon as a completion names one such condition, the Server infers nothing: the
worker has to name every condition that came true.

## A group that closes meanwhile

Another member of the group can end after the worker claimed its task. If the
condition was the last one missing, the group closes with the worker's
completion, and the Server creates a task for the workflow.

## After a cancellation request

The command is accepted while a run holds a cancellation request. The input ended
the wait first, so the workflow goes on and meets the cancellation at its next
wait.

Receipt-ordered waits (`condition_wait_input_order`) have their own rules for
inputs and time limits, and
[marked waits](condition-wait-resolution-clock.md) their own confirmation.
