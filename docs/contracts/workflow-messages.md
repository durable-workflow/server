# Signals and updates in workflow tasks

When the Server hands out a workflow task, it first applies every signal and
update that arrived before. So one task shows a step's result, a signal and an
update together, whatever woke the run
([Server #2166](https://github.com/durable-workflow/server/issues/2166)).

## Handing out a task

The Server records, in the order in which the messages arrived:

- `SignalApplied` for a signal. Its arguments are those of the `SignalReceived`
  with the same `signal_id`. A signal that an open signal wait takes carries that
  wait's `signal_wait_id` and `sequence`. If the wait stands in a race, the race
  is decided: `SelectionResolved` follows.
- `UpdateApplied` for an update, with `update_id`, `update_name`, `arguments` and
  `sequence`, the workflow step that the update comes before.

One `MessageCursorAdvanced` ends them. The worker reads them in its task's
history, and the task has no other field that names a message.

A run takes a signal if a wait for it is open, if any condition is open, or if
the workflow declares a handler for it. A signal that was there while a condition
was open that a cancellation has ended since is taken as well.

A signal that arrives while a wait for it is open is meant for that wait. If the
wait ends without it, the next wait of that name takes the signal. This holds for
every way a wait can end: a cancellation of the run or of a scope, a race that
something else decides, or a time limit.

Signals of one name are applied in the order in which they arrived. So the
messages of a stream are applied in the order of their position.

These stay for a later task:

- a signal that nothing in the run takes yet;
- a signal for a wait that a requested cancellation is about to end: the wait
  after it takes the signal. If the first worker that knows of the request
  finishes its task without delivering the cancellation there, for example
  because the workflow waits in a shield, the wait takes its signals again;
- an update that the claiming worker has no handler for, and what arrived after
  it;
- what arrived after a time limit, while an earlier message can still end that
  wait in time ([Server #2109](https://github.com/durable-workflow/server/issues/2109));
- what is left after 200 messages. The next task gets them, in the same order;
- an update that arrived after the workflow was given its cancellation. It closes
  with the run.

A message that arrives while a worker has the run's task gets the next one. The
Server creates it when the current one is recorded.

## What the worker does

The place of `SignalApplied` and `UpdateApplied` in the history says when the
workflow saw the message: before the next step that history records. Replay runs
the handlers there, in their order, before the workflow goes on from the step it
waits for. In a run's first task, the workflow first runs up to its first step.

An update that is applied and has no `UpdateCompleted` is open, and the worker
runs its handler and answers it:

```json
{"type": "complete_update", "update_id": "01K…", "result": {"codec": "avro", "blob": "…"}}
{"type": "fail_update", "update_id": "01K…", "message": "not today"}
```

A completion answers every open update and goes on with the workflow in the same
command list. The answers come first, in the order of the updates, and take no
`sequence`. If a handler cancels a scope, `request_scope_cancellation` stands
directly before that update's answer, and the completion ends with the answers:
the workflow goes on in the next task, which brings the cancellation. An update that
its handler refuses, or whose handler throws, is answered with `fail_update`, and
the workflow goes on. When replay reaches an answered update whose handler throws
again, it ignores the exception.

A worker that dies, or that reports its task as failed, has answered nothing. The
next worker finds the same updates applied and open. Only a worker with handlers
for all of them gets the task.

| Answer | Meaning |
| --- | --- |
| `409 update_not_answered` | The completion, or the acknowledgement that the workflow waits, leaves an applied update without an answer. Only a completion with `fail_workflow` may. |
| `409 invalid_commands` | The completion answers an update that isn't applied and open, or answers one twice. |

Neither records anything, and the worker keeps its task.

## When the workflow ends

A signal that the run takes and that arrived after the task was handed out is
applied before the workflow completes or continues as new: the Server gives the
workflow another task instead of closing the run. Continuing as new moves the
updates that no task has applied to the new run.

An update that is still open when the run closes gets a failed outcome. See
[Accepted updates when a run closes](terminal-update-closure.md).
