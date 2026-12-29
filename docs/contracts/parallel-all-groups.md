# Activity and timer all-groups

This records the published `all()/parallel()` service contract for the native
implementation under Server #325. It adds no Workflow API, schema or frozen tuple.

A barrier may contain activities, timers, or nested barriers of those operations.
Published `AllCall::leafDescriptors` assigns every leaf a full
`parallel_group_path`; top-level parallel fields repeat the innermost entry.
Each entry keeps its canonical kind/id, positive authored base and size, and
zero-based leaf offset. Activity-only, timer-only and mixed IDs respectively use
`parallel-activities`, `parallel-timers` and `parallel-calls`. The default mode
is `all` and its normalized history omits that mode and selection-only fields.
The existing command-batch limit applies to the flattened leaves.

All new leaves are admitted atomically in authored order. Every represented group
must be complete, with each physical leaf occupying its original sequence.
Malformed paths, incomplete groups, conflicting identities and sequence mismatch
must preserve the original history and lease. Nested paths retain every ancestor;
normalization must not flatten away the worker's replay structure.

Each activity/timer retains its own durable identity, original arguments, attempt,
queue, deadlines and full group path throughout scheduling and resolution.
An all-group emits no `SelectionResolved`: its worker evaluates the barrier from
actual member outcomes. As in published PHP
(`ParallelChildGroup::shouldWakeParentOn*Closure`, and Server's
`ServiceModeParallelChildBarrierContractTest`), a member that closes
successfully resumes the worker only once every member of every enclosing group
has closed successfully. A member that fails or times out resumes it at once,
and the group's later successful closures do not resume it again. Ready wakeups
may coalesce, while a later completion must retain a wakeup when an earlier worker
snapshot is leased. A waiting acknowledgment must not discard that later work.
The workflow cannot complete while any durable member is still pending.

Activity retry keeps the original physical activity and path, with a new fenced
attempt/task and authored backoff. Retry alone does not resume the workflow.
Terminal activity failure and timeout are actual member outcomes, not selection
winners. Completion, retry, failure, timeout and cancellation retain their existing
receipt, fencing and transaction rules. Cold reopens and competing nodes must not
lose members or commit duplicate outcomes.

Observation retains all individual waits in published order. An authoritative
open activity takes liveness precedence over timers, followed by the selected
workflow task. Replay/lease problems retain their existing precedence. Reads do
not repair projections. Group metadata and fan-out counts come from typed history,
without creating a selection result. Projection/history failures roll back the
whole transition.

Published wait ordering compares rounded millisecond opening timestamps
(`Carbon::getTimestampMs`), then the original wait ID. Native microsecond ordering
is a contract disagreement when multiple members open in the same millisecond.
Correct the ordering key without changing any stored timestamp or identity.
An activity wait uses the actual canonical scheduled-event clock, or its latest
started-event clock after a claim. The earlier scheduling clock still owns its
authored deadlines and is not substituted for the history event's opening time.

Source qualification for this component covers activity/timer all-groups. Child,
signal and condition leaves, groups inside select, named activity/timer admission,
installed consumers and whole-source acceptance remain separate gates. They are
not silently reinterpreted as the supported shapes.

Child members (Server #1826, #2244). A child workflow is admitted as a member
of a child-only barrier (`parallel-children`), including nested child-only
barriers, of a mixed group (`parallel-calls`, kind `mixed`), or of a child-only
barrier nested in mixed groups. Every frame on its path is distinct, and a
child-only group cannot enclose a mixed group; any other shape, a
committed-start handle (`await: started`) and a cancellation scope on a grouped
child stay refused with `development_parallel_group_unqualified`. A child
member follows
the barrier rules above: a completed child resumes the parent only once every
member of every enclosing group has closed successfully, a failed, cancelled or
terminated child resumes it at once (after every outcome under `settle`), and
`cancel_remaining` requests cancellation of an open child sibling whose
`cancellation_policy` is `try_cancel`.

Cancellation of a run at a group (Server #2049). A cancellation is delivered at a
group or a race as at a lone step, and with the same check as in a cancellation
scope. It ends everything there that is still open, whatever its kind: timers,
activities, child workflows, and condition and signal waits with their time
limits. A race that ends this way has no winner, and history has no
`SelectionResolved` for it. A member with the `cancellation_policy`
`wait_cancellation_completed` holds the delivery until it has ended. A child
workflow's end then wakes the workflow at once, also if the child completed. The
delivery is refused with `cancellation_delivery_not_eligible` if the group was
decided before the cancellation was requested. Steps outside the group stay open
until the run closes.

When a group is decided (Server #2252):

| Group | It still takes the cancellation |
| --- | --- |
| `settle` | while a member is open, whatever became of the others |
| `propagate`, `cancel_remaining` or no policy | while a member is open and none has failed |
| selection | while a member is open and none has completed |

A failed, timed-out, cancelled or terminated member counts as failed. A member of a
selection that is itself a group counts by its own row. History doesn't say
whether a selection whose member has failed is a race, which is decided, or waits
for the first success. The worker decides that by naming the group. If its claim is
older than the failure, the delivery is refused, and its next claim shows it.

Cancellation before the group is scheduled (Server #2050). A run can be
cancelled before it schedules a group. The delivery then names the whole group
in `sequence_span`, but history has no members. The next command's sequence
depends on how the worker's SDK replays such a group:

| Runtime of the worker that holds the workflow task | Next sequence |
| --- | --- |
| PHP, Python, Rust | the delivery's sequence plus `sequence_span` |
| Go | the delivery's sequence plus 1 |
| TypeScript and any other runtime, including a new SDK | the delivery's sequence plus 1 |

Only the first command after the delivery depends on the runtime. Once a member
or a command is recorded, the next sequence is the highest recorded one plus 1,
for every runtime. Released Servers up to 3.74.0 always add 1. A PHP, Python or
Rust run that recorded a cleanup step that way can't replay it, and ends at its
cleanup deadline.

References: published Workflow `AllCall`, `ParallelChildGroup`,
`DefaultWorkflowTaskBridge::normalizeParallelCommandMetadata`,
`parallelCommandsMatchSequences`, `RunActivityView`, `RunTimerView`,
`RunWaitView` and `RunSummaryProjector`.
