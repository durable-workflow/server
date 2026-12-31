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
`sequence`. If a handler cancels a scope, `request_scope_cancellation` has the
update's `update_id` and stands directly before that update's answer, and the
completion ends with the answers: the workflow goes on in the next task, which brings
the cancellation. An update that its handler refuses, or whose handler throws, is
answered with `fail_update`, and the workflow goes on. When replay reaches an answered update whose handler throws
again, it ignores the exception.

A worker that dies, or that reports its task as failed, has answered nothing. The
next worker finds the same updates applied and open. Only a worker with handlers
for all of them gets the task.

| Answer | Meaning |
| --- | --- |
| `409 update_not_answered` | The completion, or the acknowledgement that the workflow waits, leaves an applied update without an answer. Only a completion with `fail_workflow` may, or a task that goes back [while a scope's delivery waits](#an-update-while-a-scopes-delivery-waits). |
| `409 invalid_commands` | The completion answers an update that isn't applied and open, or answers one twice. |

Neither records anything, and the worker keeps its task.

## An update while a scope's delivery waits

A scope's cancellation can be prepared and wait for a child or an activity to stop. An update
can come in that time, or be open already. The worker runs its handler as usual:

- **The handler cancels no scope.** The worker completes its task with the answer alone. The
  workflow goes on when the delivery succeeds.
- **The handler cancels another scope,** and the delivery is prepared at a step that is already in
  the history. The Server takes the request, as at any other time.
- **The handler cancels another scope,** and the delivery is prepared at a step that isn't in the
  history yet. The request would need the number of that step, so the Server refuses it with
  `409 operation_cancellation_delivery_reserved` until the delivery succeeds. The worker leaves the
  update open. It completes its task with the answers to the other updates. If there are none, it
  acknowledges that the workflow waits. It doesn't keep the task, because the child may need the
  same worker.

When the step stops, or the time for it is over, the run gets its next task. That one has the
update in its history, still open. Its worker delivers the cancellation first and then answers
the update.

## A signal that doesn't fit

The Server checks a signal's arguments against the workflow's declaration only if
it can read them. It can't read encrypted ones, and it accepts what a worker of
another build declares. So a worker can be the first to see that a signal doesn't
fit: its arguments have the wrong number or type, or they can't be opened although
the worker has its keys. That mustn't stop the run
([Server #2331](https://github.com/durable-workflow/server/issues/2331)).

The worker reports its task as failed, with the reason and the place of the signal:

```json
{"failure": {"message": "Signal approve: the first argument isn't a boolean.",
  "type": "InvalidSignalArguments", "reason": "invalid_signal_arguments", "sequence": 7}}
```

`sequence` is the history sequence of the `SignalReceived`. `message` never
contains the value. The Server rejects the signal, records `SignalRejected` and
answers with `next_task_id`. The run isn't blocked, and the next task replays its
history as if the signal hadn't come. If something else woke the run, such as an
activity's result or a time limit, the next task names it as the first one did.

**`withdrawn_history_sequences` in `SignalRejected` lists the events that no longer
count.** Replay reads these lists first and leaves out every event that they name.
That is the whole rule. A worker that keeps the run in memory starts it over from its
history. The events are:

- the signal's `SignalReceived` and `SignalApplied`;
- if the signal ended a wait: the `TimerCancelled` of that wait's time limit, the
  `SelectionResolved` of the race that it won, and the same three for the messages
  applied after it. Those messages wait again, and the next task applies them in
  their old order.

`MessageCursorAdvanced` for the run's inbox isn't in the list. It only says how far
the Server has read the inbox, no worker replays it, and it isn't recorded again.

The wait is then open again. Its time limit keeps its end, and fires at once if
that has passed. In a race, what ended after the signal and before the report
wins; otherwise the race goes on.

**What the workflow has done since stays.** So a worker checks a signal when it
applies it: before it ends the wait, decides the race or runs the handler. It
sends this reason only if no step that the workflow recorded follows the signal.
Otherwise it reports `payload_type_mismatch`, and the run waits for a worker that
can read the signal. The Server does the same if it can't withdraw the signal any
more.

**The declaration decides, as far as it goes.** A signal that fits it and that the code
reads as another type stays: the code is wrong and not the signal. The worker reports
`payload_type_mismatch`, and the run waits for a corrected worker. What the
declaration leaves open, such as the fields of a record or every type if it names
none, the type at the first read decides.

A worker that lacks the key for a signal can't say whether it fits, so it reports
nothing when it applies the signal. Only when the workflow reads the signal does the
task fail as before, and the run waits for a worker that has the key. A run that
never reads it goes on. This is for a key that can still be added: an SDK without
payload protection never has one, so it rejects an encrypted signal with
`invalid_signal_arguments`.

The same holds for a signal whose stored object is missing or damaged. The Server
checked the object when it accepted the signal, so the signal is good. The Server
tries a waiting run again by itself, at least every five minutes, so the run goes on
once the object is restored.

## When the workflow ends

A signal that the run takes and that arrived after the task was handed out is
applied before the workflow completes or continues as new: the Server gives the
workflow another task instead of closing the run. Continuing as new moves the
updates that no task has applied to the new run.

An update that is still open when the run closes gets a failed outcome. See
[Accepted updates when a run closes](terminal-update-closure.md).
