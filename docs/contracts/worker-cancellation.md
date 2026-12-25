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
  activity has ended, or when its worker confirms that the code has stopped.
  Every worker confirms it as soon as the code has ended. The wait lasts at most
  until the end of the cleanup time.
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
