# Condition waits

A workflow waits until a condition over its own state is true. The state changes
when a signal or an update arrives, so only the worker can tell whether the
condition is true. The Server keeps the wait and everything that can end it.

**A condition wait opens once and ends once.**

## Opening

```json
{"type": "open_condition_wait", "condition_key": "approved", "timeout_seconds": 3600}
```

The Server records `ConditionWaitOpened`. The wait takes the next workflow
`sequence`, like a timer or an activity, and that sequence identifies it from
then on. `condition_key` and `condition_definition_fingerprint` are optional and
let replay notice changed workflow code. The fields of a parallel group or a
cancellation scope are the same as for every other step.

`timeout_seconds` is a time limit of zero or more seconds. The Server schedules
one timer (`timer_kind: condition_timeout`) in the same transaction. Nothing ever
restarts it.

## Evaluating

In every workflow task, after it has applied the new signals and updates, the
worker evaluates each condition that is still open. That includes the task of an
update.

- **False:** the worker says nothing about that wait. It stays open, with its
  time limit.
- **True:** the worker names the wait by its sequence:

```json
{"type": "resolve_condition_wait", "sequence": 4}
```

The Server records `ConditionWaitSatisfied`, cancels the time limit and decides
the race if the wait stands in one. The completion may carry the workflow's next
steps as well. If nothing follows the wait's end in the completion, the Server
creates another workflow task.

A worker whose conditions are all false, and which has nothing else to record,
reports the task as failed with the type `WorkflowTaskWaitingForHistory`. The
Server then closes the task, and the run waits.

A condition that is true when the workflow reaches it is opened and named in the
same completion. Its wait gets no timer.

If a member of a race is decided when the race begins, it wins at once and
nothing else starts: the worker opens and names only that condition, without the
fields of the race. A false condition with a time limit of zero seconds is decided
too. If several conditions of a race become true later, the worker names the first
one in member order. Any number of conditions outside a race can be named
together.

## What ends a wait

| End | History |
| --- | --- |
| Its condition is true | `ConditionWaitSatisfied` |
| Its time limit passes | `TimerFired` with the wait's `condition_wait_id` |
| Another member wins its race | `SelectionResolved` |
| A cancellation reaches it | `CooperativeCancellationDelivered` at the wait, or `ConditionWaitCancelled` in a cancelled scope |

What is recorded first counts. A signal or an update that arrived before the time
limit is evaluated first, also when its task comes after the limit
([Server #2109](https://github.com/durable-workflow/server/issues/2109)).

## When the worker was too late

| Answer | Meaning |
| --- | --- |
| `409 condition_wait_ended` | The wait ended after the worker claimed the task. Nothing is recorded, and the task is offered again with the new history. An update in it stays accepted. |
| `409 signal_queued_behind_selection`, `409 update_queued_behind_wake` | The same for the task of a signal whose race was decided meanwhile, and for the task of an update when any wait ended meanwhile. |
| `409 condition_wait_not_open` | The wait wasn't open in the history that the worker had, or it is named twice. |
| `422 invalid_condition_wait_sequence` | The command names no sequence. |

## Replay

`ConditionWaitSatisfied` says what the worker had when it decided:

- `history_sequence`: the last event of its history. When replay reaches the
  event, it shows the workflow the signals and updates up to there.
- `resolved_at`: the task's `started_at`, which the Server sends with the task.
  Workflow time after the wait is this time. It is never earlier than the last
  event of the task's history. After a time limit it is the time of `TimerFired`.

A signal is recorded as applied whether or not it made a condition true.

## Groups

A condition can be a member of a group. If another member ends while the worker
has the task, and the group closes with the worker's completion, the Server
creates a task for the workflow, because that worker didn't see the other end.

## Runs from Server 3.76.0

There a signal that left a condition false closed its wait, and the workflow
opened it again with the same `condition_wait_occurrence_id`. Server and SDKs
read such histories until 3.78.0: a `ConditionWaitSatisfied` that is followed by
an opening with the same occurrence ID is a wait that stayed open. The open one
goes on as described here.
