# Cancellation scopes: waits and selection handles

Design for the remaining part of
[Server #1808](https://github.com/durable-workflow/server/issues/1808). It
follows `docs/design/cancellation-scope-execution.md` (v1, Server #1800) and
`docs/design/cancellation-scope-cleanup-and-local-members.md` (prepared local
activities, shipped in Native 3.60.1). Source references are to
`src/runtime/` on `main`.

## Summary

- `open_signal_wait` and `open_condition_wait` can join a cancellation scope
  with `cancellation_scope_id`. A scope's cancellation closes its open waits
  with `SignalWaitCancelled` or `ConditionWaitCancelled`, and fences their
  timeout timers in the same transaction.
- Scope delivery accepts a `selection_handle` boundary: the handle awaited at
  the next sequence over a selection already authored below it.
- Both are additive. Native keeps `cancellation_scopes` at version 1. It
  lists `signal_wait` and `condition_wait` in `member_kinds`, empties
  `refused_member_kinds`, and adds `delivery_call_kinds`.
- Native ports the workflow engine's `ScopedWaitCancellation` rather than
  inventing a shape. The PHP, Python and Rust scope previews already
  recompute and validate this history, so they need no new parser.

## Why version 1 still fits

The v1 design says a later version may add member kinds, policies or
delivery points, and that only a change to the meaning of version 1 needs
version 2. Nothing here changes v1 history:

- Every v1 preparation already carries `wait_members`. Native wrote it
  empty, and the engine's shape (`kind`, `sequence`, `wait_id`, `timer_id`,
  `descriptor_hash`) is what the previews already parse.
- A scoped wait's timeout timer joins `timer_members` by the existing timer
  rule, because its `TimerScheduled` now names the scope.
- `wait_cancellations` is already part of the `deliver` response schema in
  the worker OpenAPI document. Native answered it as an empty list.
- An SDK that implements version 1 refuses a member kind the capability does
  not list. It authors no scoped wait against an older server, and an older
  SDK never sees a non-empty `wait_members` in its own runs.

`delivery_call_kinds` is a new field. An SDK that finds no such field must
assume the earlier set: every call kind except `selection_handle`.

## Admission

`cancellation_scope_id` on `open_signal_wait` and `open_condition_wait` follows
the rules for the other members:

| Condition | Answer |
| --- | --- |
| Protocol below 1.20 | 409 `cancellation_scope_membership_unavailable` |
| The scope is unknown, or opened at or after the command's sequence | 409 `operation_scope_not_recorded` |
| The scope, or an unshielded ancestor, has a prepared delivery | 409 `operation_scope_cancellation_prepared` |
| An undelivered preparation reserves the command's position | 409 `operation_cancellation_delivery_reserved` |

A refusal records nothing. Waits still close a turn, so they still cannot be
part of a scope prefix checkpoint. Two existing condition-wait features stay
limited to unscoped waits, because their resolution path does not check a
scope: the task-start resolution clock policy
(`invalid_condition_wait_resolution_clock_policy`) and update settlement of a
condition wait.

## History

**Opening.** `SignalWaitOpened` and `ConditionWaitOpened` carry the flat
`cancellation_scope_id`. A timed wait's timeout `TimerScheduled` and its timer
task carry it too, including a zero timeout that fires in the same
completion. An untimed wait has no timer.

**Condition occurrences.** Each opening of an occurrence is its own wait, with
its own id and sequence. Two rules keep an occurrence from crossing scopes:

- Every opening of one `condition_wait_occurrence_id` names the same scope.
  A reopen that names another scope is refused with 409
  `condition_wait_occurrence_mismatch`.
- An occurrence whose wait a scope cancelled is closed. A reopen of it is
  refused with 409 `condition_wait_occurrence_cancelled`. After a
  cancellation, workflow code that waits again starts a new occurrence.

**Preparation.** `wait_members` lists each `SignalWaitOpened` and
`ConditionWaitOpened` of the scope itself, in history order, including waits
that already resolved. As in the engine's `ScopedWaitCancellation::members`:

- `kind` is `signal` or `condition`, and `wait_id` is the opening's
  `signal_wait_id` or `condition_wait_id`.
- `timer_id` is the timer id of the one timeout `TimerScheduled` that names
  the wait, or null.
- `descriptor_hash` is SHA-256 over PHP's `json_encode` of `[scope_id,
  opening event id, kind, sequence, wait_id, timer event id, timer_id,
  timeout_seconds, signal_name, condition_wait_occurrence_id, condition_key,
  condition_definition_fingerprint, parallel group path]`.
- A repeated wait id, or a timeout that is not the wait's kind, sequence or
  scope, or that precedes the opening, is refused with
  `cancellation_scope_wait_history_invalid`.

Descendant entries carry their own `wait_members`.

**Delivery.** For each frozen scope, wait members are fenced first, then
timers, activities and children, in the engine's order. One fence:

1. Finds the wait's first outcome in history. For a signal wait that is
   `SignalReceived`, `SignalApplied`, `SignalWaitCancelled`, or its
   timeout's `TimerFired` or `TimerCancelled`. For a condition wait it is
   `ConditionWaitSatisfied`, `ConditionWaitTimedOut`,
   `ConditionWaitCancelled` or its timeout's `TimerFired`. A
   `SelectionOperationCancelled` that covers the wait's sequence also counts.
2. With no outcome, records `SignalWaitCancelled` or
   `ConditionWaitCancelled`. The event copies the opening's identity fields
   (`signal_name`, the wait id, `condition_wait_occurrence_id`,
   `condition_key`, `condition_definition_fingerprint`, `sequence`,
   `timeout_seconds`) and group path, and adds `timer_id`, `cancelled_at`
   and a `cancellation_scope` block of schema
   `durable-workflow.scoped-wait-cancellation/v1`: `workflow_run_id`,
   `scope_id`, `request_id`, `request_history_event_id`,
   `preparation_history_event_id`, `cancellation` and
   `authority_deadline_at`.
3. If the timeout timer is still pending, records `TimerCancelled` with the
   scoped timer block (`scoped-timer-cancellation/v1`) and cancels the timer
   row and its task, in the same transaction.
4. With an earlier outcome, keeps it. The receipt says `cancelled: false`.

The timer member loop hands a wait's timeout to the wait's fence, so the
wait and its timer always commit together. A timer cancelled without a scope
block (for example by the signal that resolved its wait) is accepted when
its wait has an outcome.

`deliver` answers `wait_cancellations`, one per frozen wait: `kind`,
`wait_id`, `sequence`, `cancelled` and `history_event_id` (the outcome
event). The barrier needs every wait to have an outcome, and a scope
cancellation to carry this preparation's block. A repeated delivery answers
the same receipts from history.

## What the workflow observes

- The delivery boundary is where the SDK raises the scoped cancellation, as
  in v1. When the workflow is blocked on the scoped wait, the boundary is the
  wait itself (`call_kind: signal` or `condition` at the wait's sequence),
  and the await raises the cancellation.
- When the boundary is elsewhere (a parallel group or selection that holds
  the wait, or a later await), the wait is still fenced. A later await on it
  raises the same scoped cancellation, because its outcome is a scope
  cancellation.
- A wait that resolved before its fence keeps its result, like an activity
  that completed first. The delivery still raises the cancellation at the
  boundary.

## Signals around a cancellation

- **Before the fence.** A signal recorded for the wait before the fence
  (`SignalReceived` naming it) is the wait's outcome. The fence reports
  `cancelled: false`, and the signal is applied to that wait on its own task
  as usual. The workflow still observes the cancellation at the boundary.
- **After the fence.** A cancelled wait is never open again. A later signal
  of the same name does not reserve it. It is buffered with its bytes, as a
  signal that arrives with no open wait is, and the next wait of that name
  (or a declared handler) takes it. A received signal that named the wait
  before it was cancelled is never applied to it
  (`ScopedWaitCancellation::cancelled`).
- **During cleanup.** A prepared scope admits no new member
  (`operation_scope_cancellation_prepared`), and no new scope opens under
  it, so cleanup code opens its waits outside the cancelled scope, in an
  ancestor or the root. A signal that arrives then follows the rules above
  for that new wait.

## Timeouts

The fence and the timeout's fire are serialized by the transition lock:

- **Timeout first.** `TimerFired` is the wait's outcome. The wait keeps its
  timeout result, the fence reports `cancelled: false`, and the timer
  receipt says `fenced: false`. A boundary at the wait's own sequence is not
  eligible once its timeout fired before the request
  (`cancellation_delivery_not_eligible`); the SDK delivers at its next await.
- **Cancellation first.** `TimerCancelled` and the cancelled timer task commit
  with the wait's cancellation. The timeout never fires.

## Replay determinism

- The opening's `cancellation_scope_id`, and the timeout's, are recorded with
  the command, so replay recomputes `wait_members` and their hashes from the
  history prefix before the preparation, as for the other members.
- `SignalWaitCancelled` and `ConditionWaitCancelled` are not step events.
  They take no authored sequence, so the next authored sequence is unchanged.
- The wait's outcome is the first matching event in history. A scope
  cancellation together with a natural outcome for the same wait is invalid
  history (`cancellation_scope_wait_history_invalid`).
- A fresh claim reconstructs every receipt from history and writes nothing
  new.

## Continue-as-new, run cancellation and groups

- Scopes belong to one run. A scoped wait still open when the run continues
  as new closes with the run, as any wait does. The new run starts with no
  scopes.
- Run cancellation fans out to scopes as in v1. Root delivery already refuses
  a range that holds a scoped operation (`cancellation_delivery_requires_scope`),
  so a scoped wait is always cancelled by its scope's delivery.
- A condition wait cancelled by a failed `all()` group carries the group
  cause, not a scope block. It counts as an outcome that the fence keeps.

## Selection handles

Scope delivery accepts `call_kind: selection_handle` as
`CooperativeCancellationDelivery::validateCallBoundary` does:

- `sequence` is the next authored sequence, where the handle is awaited.
- `operation_sequence` and `operation_sequence_span` name a range already
  authored below it, with an operation at its start.
- A range of more than one operation must be one group, checked as a
  `parallel` boundary is (`parallelEligibility`). A range of one is eligible
  unless it resolved before the request.
- The range must touch the scope's unshielded subtree, as for other
  boundaries.

Otherwise the answer is `cancellation_delivery_sequence_mismatch`,
`cancellation_delivery_shape_mismatch` or `cancellation_delivery_not_eligible`.
The preparation reserves the next sequence until delivery, as for any
boundary there. Members are still frozen and fenced by scope, not by range.

This is small enough to ship with the waits. It removes the separate wait
that Python needs after `scope.cancel()` and lets Go allow groups inside a
scope.

## Capability

```json
"cancellation_scopes": {
  "supported": true,
  "version": 1,
  "minimum_protocol_version": "1.20",
  "worker_capability": "cooperative_cancellation",
  "request_command": "request_scope_cancellation",
  "routes": ["open", "checkpoint", "prepare", "deliver"],
  "member_kinds": ["activity", "timer", "child_workflow", "local_activity", "signal_wait", "condition_wait"],
  "refused_member_kinds": [],
  "delivery_call_kinds": ["activity", "local_activity", "timer", "condition", "signal", "child", "parallel", "selection_handle"],
  "activity_cancellation_policies": ["try_cancel", "wait_cancellation_completed"],
  "child_cancellation_policies": ["try_cancel", "wait_cancellation_completed", "abandon"],
  "child_request_context": "durable-workflow.cancellation-context/v1",
  "competing_roots": "conflict_recorded"
}
```

The worker OpenAPI document advances by one version. The contract
`docs/contracts/cancellation-scope-execution.md` describes the waits and the
selection boundary.

## Qualification

Execution tests on SQLite, and on PostgreSQL and MySQL in CI, cover:

- a scoped untimed signal wait cancelled while the workflow waits on it, a
  signal sent afterwards that stays buffered, and the parent continuing at
  its next sequence;
- a timed condition wait whose cancellation fences its timeout, one whose
  timeout fired first, and a signal wait whose signal arrived first, each
  keeping its outcome;
- a repeated and a fresh-runtime delivery that answer the same receipts and
  write nothing, and `wait_members` hashes recomputed from history;
- admission refusals, and the occurrence rules;
- delivery at a selection handle over a scoped selection.

## Out of scope

These stay on Server #1808 or move to their own issues:

- New selection pairs (`selections.rs` `pair_kind`), such as a child racing a
  timer.
- Scoped `abandon` activities.
- `cancellation-context/v2` for children.
- SDK adoption. Each SDK lifts its refusal of scoped waits and selection
  handles in its own issue once Native ships this.
