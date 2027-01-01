# Cancellation scope execution

Workflow code can open a cancellation scope, request its cancellation, and
have the cancellation reach the scope's activities, timers, child workflows,
local activities and signal and condition waits while the workflow keeps
running (Server #1800, #1808). The design notes are
`docs/design/cancellation-scope-execution.md` and
`docs/design/cancellation-scope-v2.md`. This contract describes what Native
serves and advertises.

## Discovery

Worker `server_capabilities` carry this block: registration, poll and
worker-route envelopes, and cluster info `worker_protocol.server_capabilities`.
Cluster info also sets the flag `capabilities.cancellation_scopes: true`.

```json
"cancellation_scopes": {
  "supported": true,
  "version": 1,
  "minimum_protocol_version": "1.20",
  "worker_capability": "cooperative_cancellation",
  "request_command": "request_scope_cancellation",
  "routes": ["open", "checkpoint", "prepare", "deliver"],
  "checkpoint_local_activities": true,
  "late_delivery": true,
  "member_kinds": ["activity", "timer", "child_workflow", "local_activity", "signal_wait", "condition_wait"],
  "refused_member_kinds": [],
  "delivery_call_kinds": ["activity", "local_activity", "timer", "condition", "signal", "child", "parallel", "selection_handle"],
  "activity_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
  "child_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
  "child_request_context": "durable-workflow.cancellation-context/v1",
  "competing_roots": "conflict_recorded"
}
```

`request_scope_cancellation` is also listed in
`supported_workflow_task_commands`. A server without this block refuses the
command with `unsupported_workflow_command` and refuses a scoped
`start_child_workflow`. An SDK checks the block before it lets workflow code
cancel a scope or start a child inside one. It puts a signal or condition
wait in a scope only when `member_kinds` lists `signal_wait` or
`condition_wait`, and delivers at a selection handle only when
`delivery_call_kinds` lists `selection_handle`. A server whose block has no
`delivery_call_kinds` delivers at every kind except `selection_handle`. It
puts an `abandon` activity in a scope only when
`activity_cancellation_policies` lists `abandon`. Every route and command below
needs worker protocol 1.20 and a claim from a worker that registered
`cooperative_cancellation`.

## Scopes and members

- `POST /api/worker/workflow-tasks/{task}/cancellation-scopes/open` records
  `CancellationScopeOpened` at the next authored sequence, with
  `parent_scope_id` (default `root`) and `shield_parent`. Replay returns the
  same scope. A scope also opens while the run's cancellation is requested and
  not yet delivered (Server #2056). Unless it is shielded, or a parent does
  not hold the request, it takes the request at once: `CancellationScopeRequested`
  follows its `CancellationScopeOpened`, and the first wait inside the scope is
  where the workflow sees the cancellation. The cleanup can open scopes too
  (Server #2073). The run's request doesn't reach them, shielded or not: they
  start open, and the workflow can cancel them with
  `request_scope_cancellation`. Once the cleanup time is over, opening is
  refused with `cancellation_scope_run_not_active`.
- `cancellation-scopes/checkpoint` and `local-activities/checkpoint` record a
  task's earlier steps before a scope opens or a local activity starts. While
  the run's cancellation is requested and not yet delivered, they accept the
  steps a completion accepts then (Server #2085). Other steps, and after the
  delivery everything that isn't cleanup, are refused with
  `cancellation_requested`.
- With `checkpoint_local_activities: true`, the scope checkpoint also takes
  `record_local_activity`, whatever the local activity's outcome (Server
  #2101). A worker sends the report there when workflow code opens a scope
  right after a local activity. An identical retry records it once. Without
  the member, the checkpoint refuses the report with
  `invalid_cancellation_scope_checkpoint_commands`.
- With `checkpoint_waits: true` in the `server_capabilities`, both checkpoints
  also take `open_signal_wait` and `open_condition_wait`, with or without a
  time limit. A workflow can start a wait, go on, and open a scope while the
  wait is open. What the wait gets while the task still runs is delivered in the
  next one. The `message_stream_waits` of a wait for a stream go with the
  completion. Without the member, a checkpoint refuses an open wait with
  `invalid_cancellation_scope_checkpoint_commands` or
  `invalid_local_activity_checkpoint_commands`.
- Both checkpoints take every other step that a completion takes, except the
  end of the run. Only `local-activities/checkpoint` refuses
  `record_local_activity`. So a worker can record everything that stands before a local
  activity, and then nothing can end differently while the activity runs. What
  a step brings at once is in the history after the checkpoint: the outcome of
  `signal_external_workflow`, the admission of a service call, the start of a
  child with `await: "started"`. The next workflow task that such a step or
  `request_scope_cancellation` asks for comes when this task ends, with a
  completion or while it waits for history. If the worker has gone on already,
  that task brings nothing new.
- A checkpoint's `next_sequence` is the sequence of the workflow's next step.
  `complete_update`, `fail_update`, `resolve_condition_wait` and
  `cancel_selection_operation` take no sequence. Every other command takes one.
- `schedule_activity`, `start_timer`, `start_child_workflow`,
  `open_signal_wait` and `open_condition_wait` join a scope through
  `cancellation_scope_id`. The scope must be opened before the
  command's sequence (`operation_scope_not_recorded`).
- A scoped remote activity may use `cancellation_policy: abandon` (Server
  #1808). As for any abandoned activity, it needs a finite
  `schedule_to_close_timeout` (422 otherwise). A prepared local activity
  cannot use `abandon`.
- A scoped child records the scope on `ChildWorkflowScheduled` and
  `ChildRunStarted`. Its `cancellation_policy` (default `abandon`) decides
  what the scope's cancellation does to it.
- A scoped wait records `cancellation_scope_id` on `SignalWaitOpened` or
  `ConditionWaitOpened`, and its timeout records it on `TimerScheduled` and
  on the timer task.
- A recorded local activity
  (`record_local_activity`) cannot name one
  (`invalid_cancellation_scope_command`). A scope's shielded cleanup may
  still record a local activity, outside the scope, including while the run
  holds a cancellation request (Server #1821).
- A prepared local activity joins a scope through the descriptor's
  `cancellation_scope_id` when `member_kinds` lists `local_activity`. It
  does whenever Native advertises `prepared_local_activities`, as it now does
  (Server #1827); otherwise `refused_member_kinds` lists it. The scope must be recorded before the
  member's sequence (`local_activity_scope_not_recorded`), and a scope whose
  delivery is prepared admits no new member
  (`operation_scope_cancellation_prepared`).
- Once the member's scope holds a request, the member's `control` and
  `heartbeat` routes stop the member under the scope's request, on the
  hosting claim and without renewing it. The answer is 200 with
  `reason: cancellation_scope_requested`
  (`cancellation_scope_deadline_expired` after `authority_deadline_at`),
  `fenced: true`, the `cancellation_scope` snapshot and the
  `cancellation_history_event_id`. An outcome or a recovery that meets the
  request stops the member in the same way.
- Stopping a member prepares no delivery. Only the worker knows where its
  workflow waits: at the member, at a group with the member,
  or at a later step if a failure had already ended the group and the workflow
  caught it. The worker calls `prepare` there. Until then the scope takes new
  steps, as before any other delivery. So the `ActivityCancelled` of a local
  activity can stand before `CancellationScopeDeliveryPrepared`. If the worker
  is lost in between, the next one finds the request in history and delivers.
- A `wait_cancellation_completed` member holds the scope's delivery
  (`cancellation_scope_activity_stop_not_acknowledged`) until
  `acknowledge-cancellation` names the scope's request, or until
  [the wait ends](worker-cancellation.md#how-long-a-cancellation-waits)
  (Server #2095). When the run is
  waiting with no workflow task open, because the delivering task ended
  before the acknowledgement, the acknowledgement leaves one workflow task
  (`resume_source_kind: activity_cancellation_acknowledged`) once the
  delivery is ready, so the worker delivers again (Server #1946). An
  acknowledgement recorded while the delivering claim is leased does the
  same when that claim then completes or waits for history without
  delivering, because the claim may have asked before it arrived
  (Server #1990).
- An activity that finishes before it observes the cancellation reports a
  result instead of an acknowledgement. Its `complete` or `fail` still
  answers 409 `stale_attempt` and records no outcome. When it comes from the
  attempt's original owner, with that owner's lease credential, it also
  records the stop: `ActivityCancellationAcknowledged` with
  `evidence_source: activity_result` (`activity_worker` for an
  acknowledgement), `callback_state: stopped` and the same fence fields. It
  then wakes the held delivery as an acknowledgement would. The stop is
  recorded once per fence. A repeated result records nothing, and a later
  `acknowledge-cancellation` returns the existing receipt with
  `duplicate: true`. A worker that cannot acknowledge, or never saw the
  cancellation, therefore still releases its scope (Server #1991). The same
  holds for the cancellation of a whole run (Server #2165).
  An activity that waits for its next attempt has no worker that could report
  a stop, so its cancellation is final at once.
- When the wait for an activity ends without a word from its worker, the Server
  records the stop itself, with the reason in `evidence_source`, and wakes the
  run as an acknowledgement would. When it ends for an open child, one workflow
  task is left with `resume_source_kind: cancellation_scope_cleanup_ended`,
  `resume_source_id` (the `CancellationScopeDeliveryPrepared` event) and
  `scope_id`, and the worker delivers. Each preparation gets at most one such
  task (Server #1991, #2054, #2095).
- Shielded cleanup inside a delivered scope (a timer, or a prepared local
  activity) proves that delivery with `cancellation_cleanup` `{scope_id,
  request_id, delivery_history_event_id}` and is not a member
  (Server #1808).
- In the cleanup of a cancelled run, a prepared local activity may leave
  `cancellation_cleanup` out, alone or in a group. The Server then takes the
  delivery from history, so that the run's cancellation doesn't stop it. The
  other members of its group can be of any kind (Server #2073).
- A shield holds the run's cancellation back from everything inside it. A
  prepared local activity in a shield, alone or in a group, therefore runs in
  a cancelled run without a proof, before the delivery and after it, until the
  cleanup time is over or the workflow cancels the scope itself (Server #2195).

### Which steps a shield keeps

**The Server knows a shield only as a scope.** A step keeps running when a scope around
it is cancelled if it belongs to a scope with `shield_parent: true` inside that scope.
There is no other mark, neither on a command nor in history. All other open steps of the
cancelled scope stop with the delivery, also one that the workflow started while a
function like `cancellation_shield()` ran.

Such a function only says when the cancellation arrives:

- While the workflow waits in it, the worker doesn't deliver, even if other steps of the
  scope are open. The delivery comes with the first wait after it.
- A step that history records in the scope stays a member of it in every replay, wherever
  the workflow awaits it.

## The `request_scope_cancellation` command

```json
{"type": "request_scope_cancellation", "scope_id": "01JB…", "reason": "customer withdrew", "cleanup_timeout_seconds": 30}
```

| Field | Rule |
| --- | --- |
| `scope_id` | Required. A scope of this run opened before the batch. Not `root`. |
| `reason` | Optional string of at most 1000 characters, or null. |
| `cleanup_timeout_seconds` | Optional integer from 1 to 3600. Default 30. |
| `update_id` | Set if an update's handler asks, and only then: the update's ID, as in `UpdateAccepted`. The update has to be applied and unanswered before the commands of the request. They may answer it. |

Refusals record nothing:

| Condition | Answer |
| --- | --- |
| Another field, or a field of the wrong type or range | 422 `invalid_scope_cancellation_request` |
| The command also names `cancellation_scope_id` | 409 `invalid_cancellation_scope_command` |
| Protocol below 1.20, or a claim without `cooperative_cancellation` | 409 `cancellation_scope_membership_unavailable` |
| `scope_id` is `root` | 409 `root_scope_requires_run_cancellation` |
| The scope is unknown or not yet opened | 409 `operation_scope_not_recorded` |
| The scope's or the run's authority has expired | 409 `cancellation_scope_authority_expired` |
| `update_id` names no applied and unanswered update of this run | 409 `scope_cancellation_update_not_open` |

The command takes the next authored sequence. The completion appends:

1. `CancellationScopeRequested` (schema
   `durable-workflow.cancellation-scope-request/v1`), only if the scope holds
   no request yet. Its `parent_scope_id` is null and its `cancellation` is a
   `durable-workflow.scoped-cancellation-context/v1`. The root context is a
   new `cancellation-context/v1` whose requester is
   `{"type": "workflow", "id": <instance id>, "label": "Workflow"}` and
   whose source is `workflow`.
2. `ScopeCancellationRequested` (schema
   `durable-workflow.scope-cancellation-request/v1`) at the command's
   `sequence`. It carries `workflow_run_id`, `scope_id`, `request_outcome`
   (`accepted`, or `existing` when the scope already held a request),
   `request_id`, `request_history_event_id`, `reason`,
   `cleanup_timeout_seconds`, the command's `update_id` if it has one, and the
   completing `task` snapshot.

An accepted request raises the run's scope recovery horizon. After an accepted
or an `existing` request, if the run stays open with no ready or leased workflow
task, the completion creates one with
`resume_source_kind: "cancellation_scope_request"`, `resume_source_id` (the
request event), `workflow_command_id` (the request id) and `scope_id`, and
lists it in `created_task_ids`. A batch that also closes the run or continues
it as new creates no task.

Replay matches the command to `ScopeCancellationRequested` at its sequence. A
different scope at that sequence is a nondeterminism error. `update_id` says whose
request it is: with it, the handler of that update asked, and without it the
workflow's own code. The place in history doesn't say so, because one task can
answer an update and also cancel a scope itself.

## Delivery

Delivery is the existing protocol. On a later task the SDK calls `prepare` at
the await the cancellation interrupts, with the scope's `request_id`, and
then `deliver` at the same boundary.

- **Boundary.** `call_kind` is one of `delivery_call_kinds`. A
  `selection_handle` boundary sits at the next authored sequence and names
  an `operation_sequence` and `operation_sequence_span` already authored
  below it. A span of one must not have resolved before the request; a
  wider span is checked as a `parallel` boundary. The step may belong to
  the run or to any other scope. If the cancellation doesn't reach that
  scope, the step goes on and keeps its own outcome. At every other kind,
  a recorded step has to belong to the cancelled scope or to an unshielded
  one inside it.
- **Preparation** (`CancellationScopeDeliveryPrepared`,
  `…-preparation/v5`) freezes `activity_members`, `timer_members`,
  `wait_members`, `child_members` and the unshielded `descendant_members`.
  Each wait member is `kind` (`signal` or `condition`), `sequence`,
  `wait_id`, `timer_id` (its timeout, or null) and `descriptor_hash`, as in
  the engine's `ScopedWaitCancellation::members`. A wait's timeout is also a
  timer member. Each child member
  is `sequence`, `child_call_id`, `child_workflow_instance_id`,
  `child_workflow_run_id` (from the latest `ChildRunStarted`),
  `cancellation_policy` and `descriptor_hash`. The hash is SHA-256 over PHP's
  `json_encode` of `[scope_id, ChildWorkflowScheduled event id, sequence,
  child_call_id, child instance, child run, policy, parent_close_policy,
  child_workflow_type, last ChildRunStarted event id, parallel group path]`,
  as in the engine's `ScopedChildCancellation::members`.
- **Waits** are fenced first. An open wait is cancelled with
  `SignalWaitCancelled` or `ConditionWaitCancelled`, carrying the opening's
  identity fields, `timer_id`, `cancelled_at` and a `cancellation_scope`
  block of schema `durable-workflow.scoped-wait-cancellation/v1` that names
  the request and the preparation. Its pending timeout is fenced with a
  scoped `TimerCancelled` in the same transaction. A wait that already has
  an outcome (a received or applied signal, a satisfied or timed-out
  condition, a fired timeout, or a cancelled selection) keeps it. The
  workflow observes the cancellation at its await. A signal that is not yet
  applied when the scope's cancellation is delivered, or that arrives later,
  is not applied to the cancelled wait. The next wait of the same name takes
  it.
- **Activities** are fenced with `ActivityCancelled`
  (`activity-scope-cancellation/v1`). An activity leased for provisional
  delivery and not yet admitted is cancelled with a null attempt. Its admit
  or release is then refused. An `abandon` activity is not fenced: delivery
  writes nothing for it, and its receipt is `fenced: false`, `abandoned:
  true`, `waiting_for_stop: false`, `history_event_id: null`. It is ready at
  once. The activity is not asked to stop, keeps running until its own
  schedule-to-close deadline, and its outcome is recorded as usual. A
  history in which a scope fenced an `abandon` activity, or one without a
  schedule-to-close deadline, fails delivery with
  `cancellation_scope_activity_abandon_not_supported`.
- **Timers** are fenced with `TimerCancelled`
  (`scoped-timer-cancellation/v1`). A timer that has already fired is
  reported with `fenced: false`.
- **Finished activities.** An activity that completed, failed or timed out
  before the delivery keeps that outcome and is reported with `fenced:
  false`.
- **Members the run already cancelled.** A failed `cancel_remaining` group
  and a resolved selection cancel activities and timers themselves. Such an
  `ActivityCancelled` or `TimerCancelled` has no `cancellation_scope` block
  and no `workflow_command_id`. It is the member's outcome: delivery writes
  nothing for it, reports it with `fenced: false` and `history_event_id:
  null`, and counts it as ready. This also holds if it was recorded after
  the preparation.
- **Children.** The parent records `ChildCancellationRequested` once per
  child, with no `workflow_command_id` and a `cancellation_scope` block of
  schema `durable-workflow.scoped-child-cancellation/v1` that names the
  preparation and the frozen member. `request_outcome` is one of:
  - `accepted`: `try_cancel` or `wait_cancellation_completed` with an open
    child. The child records `CooperativeCancellationRequested` from a
    workflow-sourced `request_cancellation` command, and gets a workflow
    task if it has none.
  - `already_terminal`: the child had closed.
  - `abandoned`: the `abandon` policy. The child keeps running.

  A child that is already being cancelled keeps that request, with its own
  root and deadline. It can come from a failed `cancel_remaining` group of
  this run, or from an operator. The receipt is `accepted` and names that
  request. Once
  the child has closed, the parent records `ChildCancellationResolved` with
  `child_status`, `child_terminal_history_event_id` and
  `child_terminal_event_type`.
- **Child context.** The child receives a `cancellation-context/v1`. Its
  root is the scope request's root, and its lineage is the scope lineage's
  first entry per run, followed by the child. Its cleanup deadline is the end
  of the scope's cleanup time. A child that is asked only after that, because
  the delivery was interrupted, gets the full cleanup time from then on. The
  engine sent a v2 context with the scope origin instead. Native always
  sends v1 and will not send v2: the child's history can be replayed by a
  worker in another language than the parent's, and some SDKs read only v1.
  The parent's receipt keeps the full scope origin.
- **Barrier.** `CancellationScopeDelivered` is recorded once every member
  is ready. `try_cancel` and `abandon` children are ready when their receipt
  is recorded. A `wait_cancellation_completed` child, or one that was
  `already_terminal`, needs its resolution. In a cancelled run, an open child
  holds the scope only until
  [the wait ends](worker-cancellation.md#how-long-a-cancellation-waits); its
  `ready` then stays false. Until then `deliver` answers 409
  with `delivered: false` and `reason:
  "cancellation_scope_child_completion_not_established"`, with the receipts
  recorded so far. The child's close resolves the parent's child call and
  wakes the parent, and the SDK delivers again.
- The `deliver` response lists `wait_cancellations`, one per frozen wait:
  `kind`, `wait_id`, `sequence`, `cancelled` (false when the wait kept its
  own outcome) and `history_event_id` (the outcome's event).
- The `deliver` response lists `child_cancellations`, one per frozen child:
  `child_call_id`, `child_workflow_run_id`, `history_event_id`,
  `resolution_history_event_id`, `request_id`, `policy` and `ready`. A
  repeated delivery answers the same receipts from history.

## The cleanup time

A delivery is never too late (Server #2054). A worker can be away for longer
than the scope's cleanup time and still deliver the cancellation.

- **It starts with `prepare`** and lasts for the `cleanup_timeout_seconds` of
  the scope's request, which `CancellationScopeRequested` records. The run's own
  deadlines and its own cancellation can end it earlier. A scope inside the
  cancelled one has the same cleanup time. For a local activity that was
  stopped before `prepare`, the wait counts from its `ActivityCancelled`.
- **Only the Server applies it,** in two places: as the cleanup deadline of the
  child workflows that the scope cancels, and as the limit of the wait for a
  `wait_cancellation_completed` activity to stop. It limits neither the delivery
  nor any step in the scope's cleanup.
- **`cleanup_ends_at` is its end.** It is in the answers of `prepare` and
  `deliver`, in `CancellationScopeDeliveryPrepared` and in
  `CancellationScopeDelivered`, but only if the request says
  `accepts_cleanup_ends_at: true`. An SDK reads it from
  `CancellationScopeDelivered`.
- **`cleanup_deadline_at` in the scope's request and `authority_deadline_at` in
  its other events are not its end.** They are the run's own deadline, or one
  year if it has none. Released SDKs send no delivery after that date. A request
  from a Server before 3.79.0 has the old, short date; the delivery is accepted
  after it all the same.
- **An activity's stop receipt** (`cancellation_acknowledgement` in the status
  and heartbeat answers) has the real end in `cleanup_deadline_at`, for every
  SDK. `received_after_deadline` is measured against it, too.

`cancellation_scope_authority_expired` is the answer only when the run's own
time is over.

## Nested scopes and competing roots

Preparing a scope requests every unshielded descendant scope that has no
request, under the prepared scope's root. A descendant that already holds a
request under another root keeps it. The server records
`CancellationScopeRequestConflicted` once (`reason:
"cancellation_root_conflict"`, `accepted_cancellation`,
`incoming_cancellation`), and the descendant entry names that event as its
`propagation_history_event_id`. Run cancellation and deadline-triggered
timeout cleanup reach scopes the same way, so a scope that workflow code
already cancelled no longer fails a run cancellation.

## Continue-as-new, updates and run cancellation

- Scopes belong to one run. A continued run starts with none.
- An update handler may request a scope's cancellation in the completion
  that carries its `complete_update` or `fail_update`.
- While a scope's delivery waits, a task with an open update can go back
  ([Server #2306](https://github.com/durable-workflow/server/issues/2306)):
  [An update while a scope's delivery waits](workflow-messages.md#an-update-while-a-scopes-delivery-waits).
- Run cancellation keeps its authority over every scope. The run's
  execution and run deadlines cap every scope request.

### A cancelled run that continues as new

A run can be cancelled while a worker runs one of its tasks. If that task ends
in `continue_as_new`, what counts is whether the workflow has seen the request
(Server #2088).

- **Not delivered yet:** the run continues, and the new run takes the request
  along. Its first task already carries `cancellation_request`. This is also so
  when the task that continues the run carried the request itself.
- **Delivered**, to the run or inside one of its scopes: only cleanup is left,
  so `continue_as_new` ends it. The run closes as `cancelled`, no new run
  starts, and the message in `WorkflowCancelled` says that a cancelled workflow
  can't continue as new (Server #2073).

The new run has a request of its own with a new `request_id`. It keeps the
`root_request_id` and the `cleanup_deadline_at` of the first request, and its
`lineage` lists every run from the first to the current one. The deadline never
moves, so a workflow that continues as new again and again without a wait still
ends at that deadline, with `cancellation_cleanup.outcome: "deadline_expired"`.

**For a caller that asked to cancel run A, which continued as run B:**

| The caller reads or asks | Answer |
| --- | --- |
| The history of A | `CooperativeCancellationRequested`, then `WorkflowContinuedAsNew`. Its `continued_to_run_id` is B. A is closed as continued and has no `WorkflowCancelled`. |
| The history of B | `CooperativeCancellationRequested` with A's request as `root_request_id`, then the outcome: `WorkflowCancelled`, or how the workflow ended otherwise. |
| The debug view of A or B | `cancellation_cascade.runs` lists the whole chain. |
| Cancel the workflow ID again | `200` with `duplicate: true`, the `run_id` of B, and B's request with the same deadline. |
| Cancel run A by its run ID again | `409 selected_run_not_current` |

**Every way in.** A run can be cancelled by a client, a schedule's overlap
policy, its own time limit, its parent, its parent's close policy, a cancelled
scope of its parent, or a service call. Each of them records
`CooperativeCancellationRequested` and, in the same transaction, requests every
open scope that isn't shielded, so a workflow that waits inside a scope gets
the cancellation there (Server #2195).

**Children.** A parent's cancellation goes to the current run of its child, also
when that child continued as new or was retried. The parent records the
request it made once, in `ChildCancellationRequested`. If the child then
continues as new, `ChildCancellationResolved` names the same request, although
the child's last run has one derived from it. A child whose cancellation is
requested isn't retried when it fails. Activities in its cleanup keep their
retry policy.

A workflow without a parent has no retry policy, so nothing starts it again
after its cancellation.

## Versioning

This is `cancellation_scopes` version 1. Wait members, `wait_cancellations`,
`delivery_call_kinds`, selection-handle delivery and `abandon` in
`activity_cancellation_policies` are additive within it (Server #1808): an
SDK reads `member_kinds`, `delivery_call_kinds` and the policy lists rather
than the version. The worker protocol stays 1.20. The
worker OpenAPI document declares it in
`x-durable-workflow-cancellation-scope-execution`.
