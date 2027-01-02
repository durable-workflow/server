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

A task's history applies every signal and update that arrived before the task was
handed out (see [Messages](workflow-messages.md)). In every task, after it has run
their handlers, the worker evaluates each condition that is still open.

- **False:** the worker says nothing about that wait. It stays open, with its
  time limit.
- **True:** the worker names the wait by its sequence:

```json
{"type": "resolve_condition_wait", "sequence": 4}
```

The Server records `ConditionWaitSatisfied`, cancels the time limit and decides
the race if the wait stands in one. The workflow goes on in the same task, and
its next steps follow in the same completion. The Server creates no other task
for the end of a condition.

**The worker names the wait as soon as its condition is true,** before it starts a
local activity or goes on waiting for one. It also evaluates the open conditions
again when a local activity ends. A local activity can outlast the time limit, and
the Server records the limit when it passes, also while the worker has the task.
The condition would then count as timed out, although it was true in time.

A worker whose conditions are all false, and which has nothing else to record,
reports the task as failed with the type `WorkflowTaskWaitingForHistory`. The
Server then closes the task, and the run waits. If the run's cancellation was
requested after the task was handed out, the Server creates one more task, which
carries the request.

A condition that is true when the workflow reaches it is opened and named in the
same completion, directly after each other. Its wait gets no timer. It waits for
nothing, so the Server also records it while the run holds a cancellation request.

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
| A cancellation reaches it | `CooperativeCancellationDelivered` at the wait or at its race or group, or `ConditionWaitCancelled` in a cancelled scope |

What is recorded first counts. A signal or an update that arrived before the time
limit is evaluated first, also when its task comes after the limit
([Server #2109](https://github.com/durable-workflow/server/issues/2109)).

## When the worker was too late

| Answer | Meaning |
| --- | --- |
| `409 condition_wait_ended` | The wait ended after the worker claimed the task. Only the local activities that had finished before that command are recorded, with the commands before them, and the task is offered again with the new history. The worker answers its updates then. |
| `409 condition_wait_not_open` | The wait wasn't open in the history that the worker had, or it is named twice. |
| `422 invalid_condition_wait_sequence` | The command names no sequence. |

## Replay

`ConditionWaitSatisfied` says what the worker had when it decided:

- `history_sequence`: the last event of its history.
- `resolved_at`: the task's `started_at`, which the Server sends with the task.
  Workflow time after the wait is this time. It is never earlier than the last
  event of the task's history. This also holds after a race that the condition won.
  After a time limit it is the time of `TimerFired`, and after a race that another
  member won the time of `SelectionResolved`.

## Groups

A condition can be a member of a group. If another member ends while the worker
has the task, and the group closes with the worker's completion, the Server
creates a task for the workflow, because that worker didn't see the other end.
