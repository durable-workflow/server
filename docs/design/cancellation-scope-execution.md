# Cancellation scope execution

Design for [Server #1800](https://github.com/durable-workflow/server/issues/1800).
It unblocks Go cancellation scopes ([sdk-go#284](https://github.com/durable-workflow/sdk-go/issues/284))
and the PHP, Python and Rust scope previews. Source references are to
`src/runtime/` on `main` at `ea192b51`.

## Summary

- Workflow code can open a cancellation scope, request its cancellation, and
  have that cancellation reach the scope's activities, timers and child
  workflows. The enclosing workflow keeps running.
- Native already serves most of this. It mounts the scope routes (`open`,
  `checkpoint`, `prepare`, `deliver`) and records the scope history. It
  delivers activity and timer members when a whole-run cancellation reaches a
  scope. Three pieces are missing:
  1. Workflow code has no way to request a scope's cancellation. The engine
     can only record a scope request as part of a whole-run request.
  2. Child workflows cannot join a scope. Native refuses a scoped
     `start_child_workflow`, and preparation refuses a scope that holds a
     child.
  3. A second root for the same scope fails the whole-run request with
     `cancellation_scope_request_conflict_unavailable`. A scope that workflow
     code cancelled therefore blocks a later run cancellation.
- This design adds a workflow-task command, `request_scope_cancellation`. It
  qualifies child members in preparation and delivery, and records competing
  roots as `CancellationScopeRequestConflicted`, as the PHP engine does.
- Delivery stays the existing `prepare`/`deliver` protocol. The PHP, Python
  and Rust SDKs already implement it behind preview flags, including direct
  requests. An SDK adopts scopes by authoring the new command and enabling
  that code once Native advertises the capability.
- Native advertises `server_capabilities.cancellation_scopes` version 1. It
  does so only in the final implementation PR, once the feature works end to
  end. Signal and condition waits stay refused as scope members, and so do
  local activities.

## What exists

| Surface | Today |
| --- | --- |
| `POST …/workflow-tasks/{id}/cancellation-scopes/open` | Records `CancellationScopeOpened` at the next authored sequence, under the live cooperative claim. Duplicate-safe on replay. |
| `POST …/cancellation-scopes/checkpoint` | Commits the turn's earlier commands under the claim before an opening. |
| `POST …/cancellation-scopes/prepare` | Freezes the scope's members and unshielded descendants in `CancellationScopeDeliveryPrepared` (schema `…-preparation/v5`). It also records the descendants' inherited requests. |
| `POST …/cancellation-scopes/deliver` | Fences each frozen member, then records `CancellationScopeDelivered`. |
| `cancellation_scope_id` on `schedule_activity`, `start_timer` | Admitted from protocol 1.20, for a scope opened before the command. |
| `cancellation_scope_id` on `start_child_workflow`, `open_signal_wait`, `open_condition_wait` | Refused (field rule). |
| Run cancellation | `CooperativeCancellationRequested`, then `CancellationScopeRequested` for each unshielded scope under root. |
| Discovery | None. The worker-protocol contract says `scope_execution_capability: false`. |

The engine is a port of the PHP `workflow` package's
`CancellationScopeRequests`, `CancellationScopeDelivery`,
`ScopedActivityCancellation` and `ScopedTimerCancellation`. That package
records a *direct* request (`parent_scope_id: null`) only from tests. It has
no public entry point. The SDK previews already replay and deliver direct
requests. The SDK integration suites inject them with a PHP fixture
(`sdk-php/tests/Integration/native-scope-request.php`).

## Authoring model

1. **Open.** The worker calls `…/cancellation-scopes/open` with the next
   authored `sequence`, `parent_scope_id` (default `root`) and
   `shield_parent`. The receipt names the scope. Replay returns the same
   scope. This route is unchanged.
2. **Join.** Commands carry `cancellation_scope_id`. Members are activities,
   timers and, new in this design, child workflows.
3. **Request.** Workflow code requests a scope's cancellation with the new
   command (below). The request is recorded when the turn completes. The
   completion leaves a workflow task, so the workflow resumes promptly.
4. **Deliver.** On that later task the SDK replays, sees the pending request
   for a scope its code is inside, and runs the existing protocol: `prepare`
   at the interrupted await (the boundary), replay, `deliver`, replay. On a
   committed delivery the SDK raises the scoped cancellation in the call at
   the boundary. The workflow can catch it, and the scope closes.

The request is a command rather than a route for two reasons. It takes an
authored sequence, so replay matches it like any other step. And it commits
atomically with the rest of the turn, so a lost claim never leaves a request
that workflow code did not make.

## The `request_scope_cancellation` command

```json
{
  "type": "request_scope_cancellation",
  "scope_id": "01JB…",
  "reason": "customer withdrew the order",
  "cleanup_timeout_seconds": 30
}
```

- `scope_id` (required): a scope opened in this run before the command's
  sequence. It cannot be `root`, which is run cancellation.
- `reason` (optional): a string of at most 1000 characters, or null.
- `cleanup_timeout_seconds` (optional): an integer from 1 to 3600. The
  default is 30, as in the engine's `CancellationScopeRequests::request`.
  The request's cleanup deadline is the request time plus this budget. The
  run's execution and run deadlines still cap its authority.

Admission happens before any write:

| Condition | Answer |
| --- | --- |
| Another field, or a field of the wrong type or range | 422 `invalid_scope_cancellation_request` |
| The command also names `cancellation_scope_id` | 409 `invalid_cancellation_scope_command` |
| Request protocol below 1.20, or a claim without `cooperative_cancellation` | 409 `cancellation_scope_membership_unavailable` |
| `scope_id` is `root` | 409 `root_scope_requires_run_cancellation` |
| The scope is unknown, or opened at or after the command's sequence | 409 `operation_scope_not_recorded` |
| The run's or an ancestor's authority has expired | 409 `cancellation_scope_authority_expired` |
| Inside a scope prefix checkpoint | 409 `invalid_cancellation_scope_checkpoint_commands` |

A refusal records nothing, as for every other completion refusal. The
command is not a scope member and not a parallel-group leaf.

The command takes the next authored sequence, like a side effect or a
version marker. The completion appends, in order:

1. The scope's accepted request, but only if it has none yet:
   `CancellationScopeRequested` with `parent_scope_id: null` and a direct
   `durable-workflow.scoped-cancellation-context/v1`. Its `root_context` is a
   `cancellation-context/v1` whose request and root are a new id. Its
   `requester` is `{type: "workflow", id: <instance>, label: "Workflow"}`, its
   `source` is `workflow`, and it carries `reason`, `requested_at` and
   `cleanup_deadline_at`. The single lineage entry adds `scope_id`. This is
   the engine's `directContext`, with the workflow as requester.
2. `ScopeCancellationRequested` at the command's `sequence`, with schema
   `durable-workflow.scope-cancellation-request/v1`. It carries
   `workflow_run_id`, `sequence`, `scope_id`, `request_outcome`
   (`accepted`, or `existing` when the scope already held a request),
   `request_id`, `request_history_event_id`, `reason`,
   `cleanup_timeout_seconds` and the completing `task` snapshot.

Native keeps one accepted request per scope. An `existing` outcome points at
the request the scope already holds: a run cancellation's inherited request,
an earlier direct request, or a timeout-cleanup request. It writes nothing
else. That keeps the step deterministic: replay always finds one
`ScopeCancellationRequested` at the sequence, whatever raced the turn.

Acceptance also does what the engine's request does. It raises the run's
`cancellation_scope_recovery_until` and bounds live workflow leases to the
cleanup lease. If the completion leaves the run open with no ready or leased
workflow task, it creates one with `resume_source_kind:
cancellation_scope_request`, `resume_source_id` (the request event),
`workflow_command_id` (the request id) and `scope_id`. That task is reported
in `created_task_ids`. A batch that also closes the run, or continues it as
new, records the request and creates no task.

## History events

| Event | Writer | Notes |
| --- | --- | --- |
| `CancellationScopeOpened` | `open` route | Unchanged. Takes an authored sequence. |
| `ScopeCancellationRequested` | `request_scope_cancellation` | **New.** A step event at its sequence. It counts toward the next authored sequence and is a scope step event. |
| `CancellationScopeRequested` | Command, run cancellation, timeout cleanup, preparation | Unchanged shape. A direct request has `parent_scope_id: null`. |
| `CancellationScopeRequestConflicted` | Propagation into a scope that holds another root | **Now written by Native.** The shape matches the engine: `schema` `…-request/v1`, `workflow_run_id`, `scope_id`, `parent_scope_id`, `reason: cancellation_root_conflict`, `accepted_cancellation`, `incoming_cancellation`. A retry with the same incoming root returns the first conflict. |
| `CancellationScopeDeliveryPrepared` | `prepare` | `child_members` is no longer always empty. `wait_members` stays empty. |
| `CancellationScopeDelivered` | `deliver` | Unchanged. |
| `ActivityCancelled`, `TimerCancelled` | `deliver` | Unchanged scoped fences (`activity-scope-cancellation/v1`, `scoped-timer-cancellation/v1`). |
| `ChildCancellationRequested`, `ChildCancellationResolved` | `deliver` | **New for scopes.** Parent receipts with a `cancellation_scope` block of schema `durable-workflow.scoped-child-cancellation/v1` and no `workflow_command_id`. |

## Membership and propagation

Membership is the operation's own `cancellation_scope_id`. Descendants are
found through recorded parent links. A shielded scope (`shield_parent:
true`) and everything under it are outside the propagation of an inherited
request. A direct request to a shielded scope still reaches it, as the engine
specifies.

**Activities.** Preparation freezes each scoped activity with its descriptor
hash. Delivery fences it with `ActivityCancelled`, which carries the
scope snapshot. It cancels the execution, its live attempt and the attempt's
task.
- `try_cancel` (the default) is ready as soon as the fence commits.
- `wait_cancellation_completed` keeps the delivery answering
  `cancellation_scope_activity_stop_not_acknowledged` (200) until the
  original owner's `ActivityCancellationAcknowledged` arrives.
- `abandon` is refused. Delivery already refuses it with
  `cancellation_scope_activity_abandon_not_supported`. This design moves the
  refusal to admission: a scoped `schedule_activity` with `abandon` is
  refused at completion with that reason, so an SDK learns it before the
  activity exists.
- **Provisional delivery.** An activity can be leased with
  `admission_required` and not yet admitted. Its execution is then still
  `pending`, with no attempt. The fence cancels it and its leased task, and
  records `ActivityCancelled` with a null attempt. A later `admit` or
  `release` with that attempt is refused because the task is no longer
  leased. No `ActivityStarted` is ever recorded, and the member counts as
  resolved (fenced before any attempt started).
- A running activity learns of the fence on its next heartbeat or lease
  renewal (`cancel_requested: true`). Its outcome report is refused as stale.

**Timers.** Delivery records `TimerCancelled` with the scope snapshot. It
marks the timer row and its timer task cancelled. A timer that already fired
keeps `TimerFired` and is reported `fenced: false`.

**Child workflows** (new):
- Admission accepts `cancellation_scope_id` on `start_child_workflow`.
  `ChildWorkflowScheduled` and `ChildRunStarted` record it as a flat field.
- Preparation freezes each child as the engine's
  `ScopedChildCancellation::members` does. The fields are `sequence`,
  `child_call_id`, `child_workflow_instance_id`, the child run from the
  latest `ChildRunStarted` before preparation, `cancellation_policy`, and a
  `descriptor_hash`. The hash covers the scope, event id, sequence, call,
  instance, run, policy, parent-close policy, workflow type, last started
  event id and group path. The SDK previews recompute exactly this.
- Delivery runs the engine's `ScopedChildCancellationDelivery` actor once
  per child:
  - `try_cancel` and `wait_cancellation_completed` ask an open child to
    cancel cooperatively. The child records `CooperativeCancellationRequested`
    from a parent-sourced `request_cancellation` command, and gets a workflow
    task if it has none. The parent records `ChildCancellationRequested`
    with `request_outcome: accepted`. A child that has already closed gets
    `already_terminal` instead.
  - `abandon` records `request_outcome: abandoned` and leaves the child
    running.
  - Once the child has closed, the parent records
    `ChildCancellationResolved` with the child's terminal event.
  - `try_cancel` and `abandon` are ready as soon as the receipt is recorded.
    `wait_cancellation_completed` and `already_terminal` need the resolution.
    Until then delivery answers `cancellation_scope_child_completion_not_established`
    (409, delivered false). The child's close resolves the parent's child call
    and wakes the parent. The SDK delivers again on that task, and the
    actor records the resolution.
- **Child context.** The engine sends the child a
  `cancellation-context/v2` with the full scope origin. Native sends a
  `cancellation-context/v1` instead. Its root is the scope request's
  `root_context`, its lineage adds the child run, and its cleanup deadline
  is the earlier of the scope's accepted deadline and the preparation's
  authority deadline. Every SDK already reads v1 from the whole-run
  cooperative contract, while v2 is parsed only by previews. The parent
  receipt keeps the scope origin, so nothing is lost for inspection. This
  is a recorded Native divergence.
- The parent's child call still resolves only when the child closes, with
  the child's own outcome (`ChildRunCancelled` when it honoured the
  request). The scoped cancellation the workflow catches comes from the
  delivery, not from that event.

**Waits and local activities** stay refused as members. Signal and condition
waits keep their field refusal at admission, and preparation keeps refusing a
scope that holds one with `cancellation_scope_delivery_unavailable` (only
PHP-written history can have one). Native serves no prepared local
activities. `record_local_activity` cannot name a scope
(`invalid_cancellation_scope_command`).

**Parallel and selection boundaries.** These are unchanged. A `parallel`
boundary is accepted at the next authored sequence. A parallel or selection
boundary below it is refused with `cancellation_scope_delivery_unavailable`.
Scoped members of a group are still frozen and fenced individually.

## Nested scopes and competing roots

A request on scope `S` reaches the unshielded descendants of `S` when `S` is
prepared. Preparation records their inherited requests in the same
transaction. Each descendant's context appends to `S`'s lineage and keeps its
root and deadline.

A descendant `D` may already hold a request under another root. That happens
when workflow code cancelled `D` directly before cancelling `S`, or before a
run cancellation. Native now follows the engine here:
- `D` keeps its accepted request and deadline.
- Propagation records `CancellationScopeRequestConflicted` once and does not
  fail. The whole-run request in `cooperative.rs` no longer fails with
  `cancellation_scope_request_conflict_unavailable`.
- `S`'s frozen `descendant_members` entry for `D` names the conflict event
  as its `propagation_history_event_id` and carries `D`'s own context. `D`'s
  descendants inherit `D`'s root.
- If `D` has an earlier unfinished preparation, delivering `S` answers
  `cancellation_scope_descendant_delivery_pending` until `D` is delivered.
  The earlier boundary owns `D`'s members. A finished earlier delivery is
  reconciled from its own receipts without running any actor again.

A direct request on a scope whose ancestor already holds a request is
accepted too. The ancestor's later preparation treats it as above.

## Workflow cancellation, timeouts and continue-as-new

- **Run cancellation.** A cooperative run request still fans out to every
  unshielded scope under root. A scope cancelled directly keeps its request
  and gets a conflict record instead. Root delivery still uses the existing
  run boundary (`deliver-cancellation`). Whole-run cancellation keeps its
  authority over scopes. Every scope's authority is capped by the run
  request's deadline and the run's execution and run deadlines.
- **Terminal cancel and terminate** close the run as today. Open scoped work
  is settled with the run's other open work.
- **Timeout cleanup** fans out to scopes as run cancellation does, with the
  same conflict handling.
- **Continue-as-new.** Scopes belong to one run. A batch that requests a
  scope and continues as new records the request and creates no resume
  task. The new run starts with no scopes. Open scoped activities, timers and
  children follow the existing continue-as-new rules, and children follow
  their parent-close policies.
- **Opening after run cancellation.** A scope opens while the run's
  cancellation is requested, until it is delivered or its cleanup time ends
  (Server #2056). An unshielded scope whose parents hold the request takes it
  at once. After the delivery, opening is refused
  (`cancellation_scope_run_not_active`).

## Update handlers and queries

- An update handler may request a scope's cancellation. The command rides in
  the same completion as `complete_update` or `fail_update`, and takes its
  sequence in batch order. Delivery happens on a later workflow task, never
  on an update-only claim.
- A query replays history and cannot author the command.

## Replay determinism

Everything an SDK needs is in history, at positions the SDK already uses:
- `CancellationScopeOpened` at the opening's sequence gives the scope's
  identity, parent and shield.
- `ScopeCancellationRequested` at the command's sequence matches the
  workflow's `request` call. A changed scope id is a nondeterminism failure.
  The outcome (`accepted` or `existing`) never changes what workflow code
  sees.
- `CancellationScopeRequested` and `CancellationScopeRequestConflicted` give
  each scope's accepted context. The previews already validate them.
- `CancellationScopeDeliveryPrepared` freezes members. SDKs recompute them
  from the history prefix and compare. The new `child_members` matches the
  engine's computation byte for byte. Its `descriptor_hash` uses PHP's
  `json_encode`, as the existing activity and timer hashes do.
- `CancellationScopeDelivered` fixes the boundary where the cancellation is
  raised. Replay raises it there even when later results exist.
- Member terminal events and child receipts are ordinary history.

The SDK must not raise the cancellation when it authors the request. It
raises it only at the recorded delivery. A member that finished before
preparation keeps its outcome: an activity's result, `TimerFired`, or a
closed child.

## Capability and contract version

`GET /api/cluster/info` and every worker-protocol envelope advertise this
under `server_capabilities`:

```json
"cancellation_scopes": {
  "supported": true,
  "version": 1,
  "minimum_protocol_version": "1.20",
  "worker_capability": "cooperative_cancellation",
  "request_command": "request_scope_cancellation",
  "routes": ["open", "checkpoint", "prepare", "deliver"],
  "member_kinds": ["activity", "timer", "child_workflow"],
  "refused_member_kinds": ["signal_wait", "condition_wait", "local_activity"],
  "activity_cancellation_policies": ["try_cancel", "wait_cancellation_completed"],
  "child_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
  "child_request_context": "durable-workflow.cancellation-context/v1",
  "competing_roots": "conflict_recorded"
}
```

`supported_workflow_task_commands` also lists `request_scope_cancellation`.
An SDK enables scope authoring only when it finds `cancellation_scopes` with
`supported: true` and a version it implements. It must also refuse a scoped
operation kind or policy that the object does not list. A later version may
add kinds or policies. A change to the meaning of version 1 would need
version 2.

The worker protocol stays at 1.20, which every scope route already requires.
The OpenAPI document version advances by one. A new
`x-durable-workflow-cancellation-scope-execution` block states this contract.
The existing admission and opening blocks change `scope_execution_capability`
from `false` to `cancellation_scopes`. The contract is written up in
`docs/contracts/cancellation-scope-execution.md`.

## Rollout

1. This design note.
2. Implementation, default off. The request command, conflict recording, the
   admission refusal for scoped `abandon` activities, and scoped children in
   admission, preparation and delivery. A debug-only runtime switch
   (`Runtime::with_cancellation_scope_execution`) turns it on for the
   execution tests. With it off, the command is `unsupported_workflow_command`
   and scoped children keep their field refusal. Conflict recording is a fix
   and is not behind the switch.
3. The final PR removes the switch and advertises the capability. It also
   adds the contract and reference docs. Docs-site changes ship separately.

No release is cut for this. It ships in the next Native release.

## Qualification

- Execution tests on SQLite, PostgreSQL, MySQL and MariaDB. They cover:
  the command and its refusals; resume tasks; an activity (try-cancel,
  wait-stop, provisional delivery), a timer and a child (each policy) in one
  scope; nested and shielded scopes; direct-then-run and run-then-direct
  conflicts; continue-as-new and update batches; and replay of the delivered
  history from a fresh claim.
- Mutation checks on the new decision points: the outcome choice, the resume
  task, member freezing and hashing, child readiness, and conflict
  recording.
- The regression-corpus check (`scripts/ci/validate-regression-corpus.py`).
  No wire codec changes are expected.
- A live check against a compiled `durable-workflow-server` binary. A
  raw-HTTP worker opens a scope and starts an activity, a timer and a child
  in it. It requests the scope's cancellation and delivers it. The parent
  then completes successfully, and a fresh claim replays the full history to
  the same commands.

## Out of scope

- Signal and condition waits as scope members, and prepared local
  activities.
- Parallel or selection boundaries below the next authored sequence.
- Scoped `abandon` activities.
- Sending `cancellation-context/v2` to children.
- SDK work. Each SDK adopts scopes in its own issue, ranked in
  [Server #1722](https://github.com/durable-workflow/server/issues/1722).
