# Cancellation in a worker

A cancelled workflow gets time to clean up. This works in every SDK with a
worker as it is: there is no setting to turn it on.

## What every worker does

- **It says that it can.** Every registration has the capability
  `cooperative_cancellation`. A worker with workflows also has
  `timeout_cleanup`, for runs that end at their time limit. A worker with
  activities only must not name it: the Server would accept a start with
  `timeout_cleanup_seconds` although nobody can do that cleanup.
- **It raises the cancellation in the workflow** at the next call that waits,
  or at the call that the workflow waits in. That needs no separate process and
  nothing from the operating system. The workflow can catch the cancellation,
  clean up and close.
- **It never leaves the request to the time limit.** A worker that gets a
  `cancellation_request` with a task delivers it, or answers that the workflow
  waits on inside a shielded scope.
- **It never gives a task up without a word.** The answer to a heartbeat of the
  task has the `cancellation_request`, too, if the request came later than the
  task. Read the history again and deliver the cancellation with the same task.
  If the worker says nothing, the run waits until the task's lease ends: up to
  15 seconds for a task from before the request, and for a later one as long as
  for an [activity of the cleanup](#activities).

Which call gets the cancellation: whatever ended before the request has passed.
So has a condition that the worker found true, and the race that the condition
won, even if the request arrived while the worker still had that task. You
recognize such a `ConditionWaitSatisfied` by its `history_sequence`. The same
goes for a local activity, because it runs inside the task. The cancellation
then goes to the next call. Any other step that ends behind the request gets the
cancellation itself.

A worker reports a local activity only when its task ends, and may not know of
the request by then. If the step after the activity can't follow the request,
the Server answers `409 task_not_leased`, as for any such task. It still records
the commands up to the last local activity. So the next task has the outcome,
and the activity doesn't run again. A worker that knows of the request can also
end the task right behind the activity.

## How a cleanup ends

- **With a result, or with the cancellation itself:** the run closes as
  `cancelled`, and its cleanup counts as completed. When the cancellation leaves
  the workflow uncaught, the worker sends `fail_workflow` with
  `"failure": {"interruption": "cancellation"}`. The Server answers
  `409 cancellation_interruption_not_active` if nobody cancelled the run.
- **With any other error:** the run closes as `cancelled` with the reason
  `cleanup_failed`. Its `WorkflowCancelled` event has the error in
  `cancellation_cleanup.failure`, and `GET /api/workflows/{id}` in
  `cleanup_failure`: `type`, `message`, and the activity that it came from.
- **How much the cleanup did:** `cancellation_cleanup.steps` in the closing event
  is the number of steps that the run recorded after its workflow first got the
  cancellation, in a scope or outside. `GET /api/workflows/{id}` has it in
  `cleanup_steps`, and `timeout_cleanup.steps` says the same for a run that ended
  at its time limit. Zero isn't an error: many workflows have nothing to clean
  up. The outcome `not_delivered` means that the workflow never got the
  cancellation, not even in a scope. Then there is no number.

**A cancellation that comes too late changes nothing about how the run ends**
([Server #2233](https://github.com/durable-workflow/server/issues/2233)). What
counts is whether the workflow has been given the cancellation. If it completes
or fails before that, the run is `completed` with its result or `failed` with
its error. This is also so if its last task already carried the request, but the
workflow had no step left at which it could get it. A parent gets that result
or error of a child that it cancelled in the same moment.

The history keeps the `CooperativeCancellationRequested` event, and the closing
event says in `cancellation_too_late` which request came too late: `request_id`,
`requested_at` and `reason`. `GET /api/workflows/{id}` has the same field with
`requested_at` and `reason`. A run whose time limit has passed times out, also
beside a cancellation.

**If you write your own worker, send the marker.** The Server doesn't guess from
the name of an error whether it's the cancellation, because every language has
its own. A `fail_workflow` without the marker is recorded as it was reported: as
the error that ended the cleanup, with the reason `cleanup_failed`. Don't send
the marker if a step of the cleanup failed, even if the error has the
cancellation as its cause. Otherwise nobody sees that a refund is missing.

## How long a cancellation waits

An activity or a child workflow with the policy `wait_cancellation_completed`
holds the cancellation until it has stopped. Its worker can be gone, or never
notice. So the wait always ends, and what comes first counts:

1. **It has stopped.** The worker confirms it, the activity's result or error
   arrives late, or the child has closed.
2. **The activity's lease or one of its time limits ends:** the heartbeat timeout,
   the start-to-close or the schedule-to-close timeout. No new attempt follows.
3. **The limit of the wait.** For the cancellation of a run, that is a third of the
   time that is left for the cleanup when the step is asked to stop. It's at least
   15 seconds, but never more than half of that time: 200 seconds of 10 minutes,
   20 of a minute, 15 of 30 seconds. A scope that is cancelled by itself waits as
   long as its cleanup time lasts. In a cancelled run, a scope waits no longer
   than the run.

The rule is the same for runs and scopes, and for local activities.

- **While an activity is still stopping,** its worker can go on with heartbeats and
  renewals. They extend the lease, and heartbeats the heartbeat timeout too. The
  answer still says `cancel_requested`, and nothing is recorded.
- **In cases 2 and 3 the step may still be running** while the workflow cleans up.
  If the cleanup must not overlap with it, let the activity send heartbeats and
  give it a heartbeat timeout: then the wait ends only when its worker is silent,
  or at the limit. A child goes on with its own cleanup.
- **History says why the wait for an activity ended.** The Server records
  `ActivityCancellationAcknowledged` before the workflow gets its cancellation.
  `evidence_source` is `activity_worker`, `workflow_worker` or `activity_result`
  in case 1, `lease_expired`, `heartbeat_timeout`, `start_to_close_timeout` or
  `schedule_to_close_timeout` in case 2, and `wait_limit` in case 3. For a child
  that is still open there is no event: `CooperativeCancellationDelivered` or
  `CancellationScopeDelivered` follows its `ChildCancellationRequested` without a
  `ChildCancellationResolved`. A worker has to accept that in a replay.
- **What the worker says after the end of the wait changes nothing.** A
  confirmation gets `duplicate: true`, a result `409 stale_attempt`.

## Where a scope ends

A run can be cancelled while its workflow waits in a cancellation scope. The
scope gets the cancellation first. **The run's own cancellation is delivered
where the scope's error leaves the outermost scope.** The code there gets one
error for both, and its next step is a normal step of the cleanup:

```
try {
  scope { wait }
} catch (cancelled) {
  await cleanup1      // starts
  await cleanup2      // starts
  rethrow
}
```

The worker calls `deliver-cancellation` with `call_kind: "cancellation_scope"`.

- **The sequence is the run's next one.** The workflow makes no call there, so
  the first step of the cleanup has the one after it. Steps that the worker
  hasn't sent yet go first. There is no `sequence_span` and no operation range.
- **A scope of the run must have received the run's request:** history has its
  `CancellationScopeDelivered`. A scope that the workflow cancelled itself, or
  one that still waits for a step to stop, isn't enough.
- **It happens once per run.** The same request again gets the same answer.

| Refused with 409 | When |
| --- | --- |
| `cancellation_delivery_not_eligible` | No scope has received the run's request |
| `cancellation_delivery_sequence_mismatch` | It isn't the next sequence |
| `cancellation_delivery_mismatch` | The run's cancellation was delivered somewhere else |

If the workflow handles the scope's error inside the scope, nothing leaves it.
The run's cancellation then arrives at the next step outside.

## Awaiting several steps without a group

When a workflow awaits several recorded root-scope steps at once without
wrapping them in a parallel group (for example, `Promise.all` over plain steps),
`POST /api/worker/workflow-tasks/{task_id}/deliver-cancellation` takes an
optional `awaited` field: a sorted list without duplicates of every recorded
step sequence the workflow awaits at that moment
([Server #2215](https://github.com/durable-workflow/server/issues/2215)).

- `sequence`, `call_kind`, `sequence_span`, `operation_sequence`, and
  `operation_sequence_span` keep their meaning and name the first awaited step
  or group; `awaited` must include that full range and be at most the command
  batch limit (1,000 entries).
- Every sequence in `awaited` must name an already-recorded root-scope step
  (a step in another cancellation scope is refused with
  `409 cancellation_delivery_requires_scope`, an unrecorded sequence with
  `409 cancellation_delivery_sequence_mismatch`, a service operation alongside
  another step with `409 cancellation_delivery_shape_mismatch`, and a step that
  ended before the cancellation request with
  `409 cancellation_delivery_not_eligible`).
- Each still-open step in `awaited` is cancelled in sequence order by its own
  `cancellation_policy`, in one transaction, before recording
  `CooperativeCancellationDelivered` with `awaited` in its payload. A step that
  ended between the request and the delivery is left as it is.
- Repeating the delivery with the same `awaited` returns the original answer;
  a different `awaited` (or omitting it when the first delivery included it) is
  refused with `409 cancellation_delivery_mismatch`. Without `awaited`,
  `deliver-cancellation` behaves exactly as before.

## Per-operation delivery receipts

When `deliver-cancellation` returns `delivered: true` (both on the first
delivery and on any repeated idempotent delivery), the response includes the
recorded delivery's history position and per-operation receipts for every
scheduled operation at the boundary
([Server #2062](https://github.com/durable-workflow/server/issues/2062)):

- `delivery_history_sequence`: the history event `sequence` of the recorded
  `CooperativeCancellationDelivered` event. Any operation whose outcome appears
  before this sequence finished before delivery.
- `activity_cancellations`: one entry per scheduled activity at the boundary
  (`sequence`, `activity_execution_id`, `fenced`, `abandoned`,
  `waiting_for_stop`, `history_event_id`). An activity that finished before
  delivery or ran with policy `abandon` has `fenced: false`.
- `timer_cancellations`: one entry per scheduled timer at the boundary
  (`sequence`, `timer_id`, `fenced`, `history_event_id`). A timer that fired
  before delivery has `fenced: false`.
- `wait_cancellations`: one entry per opened signal or condition wait at the
  boundary (`kind`, `sequence`, `wait_id`, `cancelled`, `history_event_id`). A
  wait that resolved before delivery has `cancelled: false` and names its
  natural outcome event; one ended by delivery has `cancelled: true` and names
  the `CooperativeCancellationDelivered` event.
- `child_cancellations`: one entry per scheduled child workflow at the boundary
  (`sequence`, `child_call_id`, `child_workflow_run_id`, `cancelled`,
  `history_event_id`, `resolution_history_event_id`, `request_id`, `policy`,
  `ready`). A child that finished before delivery or ran with policy `abandon`
  has `cancelled: false`.

Receipts are rebuilt strictly from history events before
`delivery_history_sequence`, so repeating `deliver-cancellation` always returns
the exact same receipts even if an abandoned or later operation records events
afterward.

## What a cleanup can do

Everything a workflow can do otherwise: parallel groups, races, child
workflows, waits for a signal or a condition, scopes. The time for the cleanup
is the only limit, and the cancellation that started it reaches nothing that it
starts.

- **When the time is over**, the Server cancels the activities and timers that
  are still open and closes the run with `cleanup_timed_out`. Every child
  workflow follows its `parent_close_policy`. Without one it goes on.
- **`continue_as_new` ends the cleanup.** The run closes as `cancelled` and no
  new run starts.
- **A history of more than 10,000 events leaves no room for a cleanup.** The run
  then closes at once: as `cancelled`, with `not_delivered` in
  `cancellation_cleanup.outcome`, or as timed out if its time limit asked for the
  cleanup. The message says why. A cleanup that itself crosses this number can't
  go on, and the run closes with `cleanup_timed_out` when its time is over
  ([Server #2091](https://github.com/durable-workflow/server/issues/2091)).
- **An update that arrives during the cleanup isn't handled.** It closes with
  the run. To let somebody decide something during the cleanup, wait for a
  signal.

## Activities

Cancellation changes nothing about where and how an activity runs, and nothing
about the lease of an activity that a worker already has. That holds for one that
is being cancelled, too, so that no step runs twice. The price: if its worker is
lost, the Server learns it only when the ordinary lease ends (300 seconds unless
`DW_ACTIVITY_TASK_TIMEOUT` says otherwise), as without a cancellation.

An activity that a worker takes after the request, such as a step of the cleanup,
has a shorter lease, so that another worker can still finish the cleanup if this
one is lost: at most 60 seconds, and if less than three minutes are left for the
cleanup, a third of that. It's never shorter than 15 seconds unless the cleanup
time ends before. A claim, an admission, a heartbeat and a renewal all give the
same one. A worker renews it while the activity runs, with
`POST /api/worker/activity-tasks/{task_id}/renew-lease` or a heartbeat, best
after a third of the lease that the last answer gave. If it doesn't, the Server
gives the activity to another worker when the lease ends. So a step of a cleanup
that takes longer than its lease needs a worker that renews.

**An activity that hasn't started yet** waits until the workflow has answered the
cancellation with its next task, because the cancellation may end it. That takes
only a moment if a worker is free for that task, and otherwise until one is. One in
a shielded scope, or with the `abandon` policy, starts at any time.

**A shield alone isn't a shielded scope, except in Go.** The shields of the other
SDKs are known only to the worker: `cancellationShield()` in PHP and TypeScript,
`cancellation_shield()` in Python and Rust. An activity in one of them that has no
shielded scope waits like any other. If it has to start at once, open a shielded
scope for it:

| SDK | A shielded scope |
|---|---|
| Go | `workflow.CancellationScopeOptions{Shielded: true}` |
| PHP | `$context->cancellationScope($body, shieldParent: true)` |
| Python | `yield from ctx.cancellation_scope(body, shield_parent=True)` |
| Rust | `ctx.cancellation_scope(true, body).await` |
| TypeScript | `ctx.cancellationScope(body, { shieldParent: true })` |

- **A running activity learns of the cancellation through its heartbeat.** The
  SDK tells it there in the way that's usual in its language, with an error or
  through its context. An activity that doesn't look at its heartbeat, or in Go
  at its context, runs to its end.
- **`try_cancel`, the default:** the workflow doesn't wait for the activity.
- **`wait_cancellation_completed`:** the workflow gets the cancellation when the
  activity has stopped, or when [the wait for that](#how-long-a-cancellation-waits)
  ends. Every worker confirms the stop as soon as the code has ended.
- **`abandon`:** the activity is independent of the cancellation and hears
  nothing. It needs a schedule-to-close timeout, and a local activity can't use
  it.

An activity with `abandon` has a life of its own up to its schedule-to-close
timeout. Whether it runs doesn't depend on a worker being free at the moment of
the cancellation:

| When the run closes, the activity | Closed by its cancellation | Terminated, failed, completed or closed in another way |
| --- | --- | --- |
| has started | It finishes, retries included. Its outcome is recorded in the closed run | It's cancelled |
| waits in its queue | A worker gets it, and it starts | It's cancelled |
| is reserved, but its worker hasn't confirmed it | That worker may start it, or give it back for another one | It's cancelled |

Nothing continues the closed run. An activity without `abandon` never starts in
a run that its cancellation has closed.

Stopping an activity by force is a separate setting of the worker, because it
changes how every activity runs. In PHP and Python, each activity then has its
own process (`activityProcesses`, `activity_processes`). In Rust, the worker
drops the activity's future (`drop_cancelled_activities`). It's off unless you
turn it on. With it, an activity that doesn't look stops too.

A worker that runs one task at a time, like PHP's, can't take the workflow's
task while its own activity runs. The workflow then gets its cancellation from
another worker, or when the activity ends. So such an activity should send
heartbeats, or run in a worker of its own.
