# The late `workflow_sequence` on a worker's `SignalReceived`

Server [#1878](https://github.com/durable-workflow/server/issues/1878) asked
why a `SignalReceived` event can read differently before and after its signal
is applied. This page defines that difference.

## The recorded event never changes

Native records `SignalReceived` once, when the signal is accepted. Its stored
payload is never rewritten. The run's history route
(`GET /api/workflows/{id}/runs/{runId}/history`) and the history export
(`history_events` in `GET .../history/export`) show the event exactly as it
was recorded, before and after the signal is applied.

The export's `signals` section is different: it lists the signal records, which
are mutable state, not history. A signal record's `workflow_sequence` is null
until the signal is applied, so an export taken before the application differs
from one taken after it in that section only.

## What a worker reads

The history a workflow worker reads can carry one more payload member on
`SignalReceived`: `workflow_sequence`, the sequence of the wait that consumed
the signal. This is the only difference from the recorded event. It is read
from the signal record and added when the history is presented. It is never
stored in the event.

- **Where.** Workflow-task polls, workflow-task history pages, tracked turn
  history pages and their refreshes, continuation tails, the history of an
  activity workflow continuation, and the history of query and
  update-validation tasks.
- **When.** It is absent until the view holds the signal's application. On a
  tracked turn page, the application must be a turn input at or before the
  page's snapshot. A refresh after a checkpoint that applied the signal can
  therefore add it within one claim. In query and update-validation task
  history, the application must be among the events the task delivers: the
  `SignalApplied` naming the signal, the `ConditionWaitSatisfied` naming it,
  or the `MessageCursorAdvanced` that moved the instance's message cursor to
  the signal's position. The transaction that applies a signal always writes
  that cursor advance. Depending on what took the signal, it can also write
  `SignalApplied` or `ConditionWaitSatisfied`. A query
  whose history cutoff comes before that transaction therefore shows no
  member, even when the signal has been applied by the time the query is
  claimed.
- **Value.** Where the history holds the event that applied the signal, the
  value equals that event's `sequence`: the `SignalApplied` with the same
  `signal_id`, or the `ConditionWaitSatisfied` whose `workflow_signal_id` is
  the signal's ID.
- **Stability.** Once present, the value never changes and the member never
  goes away.

## Why it stays in the payload

- **PHP compatibility.** Published PHP Server 2.0 and later added the member
  the same way (`WorkflowTaskPoller::historyEventsWithSignalArgumentEnvelopes`).
  The Workflow engine's embedded bridge did too
  (`DefaultWorkflowTaskBridge::workerHistoryEventPayload`). Neither stored it
  in the event. Native ported that presentation on 2026-10-23.
- **Query and validation history.** Published PHP Server also added the member
  to query-task and update-validation-task history
  (`WorkflowQueryTaskBroker::historyEventsWithSignalArgumentEnvelopes`, since
  PHP Server #1196). It read the signal's record without checking the query's
  history cutoff, so a query could show a signal as applied by a workflow task
  that completed after the cutoff. Native added the member on 2026-12-18
  (Server [#1922](https://github.com/durable-workflow/server/issues/1922)) and
  shows it only where the delivered history holds the application. Before
  that, Native's query and validation history showed `SignalReceived` as
  recorded.
- **Released SDKs read it.**
  - The PHP SDK's `AppliedSignals` counts a signal as applied when its
    `SignalReceived` carries the member. Its query handlers and update
    validators read a `QueryContext`, which does not read the member.
  - The Python SDK uses it to bind a received signal to a selection-group
    condition wait. Its query and validation worker also fills the member from
    the signal record in an attached `history_export`, and keeps an integer
    the event already carries.
  - The Rust SDK exposes it on `QuerySignal`, from query history or else from
    an attached `history_export`.
  - The Go SDK reads it only to compare a retained `SignalReceived` with a
    fresh read.

  Moving the member to a page-level field would break the PHP and Python
  readers. Writing it into the stored event at apply time would rewrite
  recorded history. An event read before the apply would still lack it.

## What an SDK must do

A retained copy of a `SignalReceived` that lacks `workflow_sequence` and a
later copy that has it are the same event. An SDK that compares retained
history with a fresh read must accept exactly this difference and keep the
later copy. Any other difference is still a changed history. The Go SDK's
`sameSignalReceiptIgnoringLateSequence` implements this rule.

A sticky history suffix or a continuation tail starts after the events the
worker already holds. A cached `SignalReceived` therefore keeps its earlier
form after the signal is applied. An SDK that reads the member must fill in the
cached copy, for example from the applying `SignalApplied` or
`ConditionWaitSatisfied` when it arrives. Otherwise a sticky replay can
differ from a cold replay.
