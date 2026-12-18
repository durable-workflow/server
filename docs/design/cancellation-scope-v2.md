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

The next section decides the first three.

## Remaining gaps: selection pairs, scoped abandon, child context

After waits and selection handles shipped (Native 3.63.0), three gaps were
left on Server #1808. This section decides each one. The workflow engine
(the PHP `workflow` package behind the archived Laravel Server) is the
reference where it had the behaviour.

| Gap | Engine | Native decision | Version |
| --- | --- | --- | --- |
| Selection pairs | Any mix of activity, child, timer, signal, condition and group members, any count | Add child/timer, group/timer and timer/condition now. Other shapes later, one at a time | Additive. New `selection_member_pairs` list |
| Scoped `abandon` activity | Supported for a remote activity with a schedule-to-close deadline | Supported, as the engine does it | Additive within `cancellation_scopes` v1. `abandon` joins `activity_cancellation_policies` |
| Child `cancellation-context/v2` | Sent to every scoped child | Not supported, permanently. Children keep v1 | None. `child_request_context` stays v1 |

### Selection pairs

**Today.** Native admits a selection of exactly two members, in one of six
pairs: activity/timer, child/signal, child/condition, group/signal,
group/condition and signal/signal. A group is an `all()` group of
children. Any other shape is refused with 422
`development_selection_shape_unqualified`. So a child, scoped or not,
cannot race a timer, and a timer cannot race a condition.

**Engine.** `SelectCall` accepts any number of activity, child, timer,
signal, condition and nested group members, in any mix
(`AllCall::supports`). The worker command normalizer accepts the same
member kinds.

**Decision.** Native adds three pairs now:

- child and timer;
- group (of children) and timer;
- timer and condition.

These are the races Server #1808 names, and they need no new history. Every
member kind already resolves a selection the same way: its terminal event
records `SelectionResolved` if the selection has no winner yet
(`resolve_selection`). The timer fire, the child close and the condition
outcome each already do this for their existing pairs. The loser keeps
running, as a losing child or wait does today, and its later outcome is
recorded without changing the winner.

Two rules carry over from the existing pairs:

- **Loser cancellation.** `cancel_selection_operation` cancels a losing
  activity or timer. A timer may now lose to a child, a group or a
  condition, and the command finds the loser at the selection's first or
  last sequence (a group member makes the selection longer than two). A
  losing child or condition wait is not cancelled by this command, as
  before.
- **Receipt-ordered conditions.** When a condition member uses
  `condition_wait_input_order: durable_receipt_order`, a racing child's
  close is only a `SelectionCandidateReady`: the condition decides first,
  over the inputs received before the close. A racing timer's fire is
  treated the same way. The worker then resolves the condition as satisfied
  (the condition wins) or not, naming the timer's `TimerFired` as the
  competing resolution (the timer wins). Without this, a signal received
  just before the timer could lose to it.

The other shapes stay refused for now: activity with child, signal or
condition; timer with signal or timer; two children; more than two
members; and groups of anything other than children. Each needs its own
loser and ordering rules (for example an activity racing a receipt-ordered
condition, or the signal buffering rules when a timer beats a signal
wait). They stay on Server #1808 and are added one pair at a time.

**Scopes.** Nothing scope-specific is needed. Each member joins its scope
with `cancellation_scope_id` as usual. Delivery fences each member, and the
selection handle is already a delivery boundary.

**History and contract.** No new events or fields. The selection is still
`parallel_group_kind: mixed`. `SelectionCandidateReady` can now name a
timer.

**Capability.** Worker `server_capabilities` adds
`selection_member_pairs`, a list of two-kind arrays, each pair in either
order:

```json
"selection_member_pairs": [["activity", "timer"], ["child", "signal"], ["child", "condition"],
  ["group", "signal"], ["group", "condition"], ["signal", "signal"],
  ["child", "timer"], ["group", "timer"], ["timer", "condition"]]
```

`activity_timer_selection: 1` is unchanged. This is not part of
`cancellation_scopes`, so it needs no version.

**SDKs.** An SDK lets workflow code author a two-member selection only when
`selection_member_pairs` lists the pair. A server without the list admits
only the first six. Today Go hard-codes the six pairs, and PHP, Python and
Rust send any shape and leave the refusal to the server; they gain the new
pairs without a change. Go needs to read the list. Go also refuses a
selection inside a scope, which this change makes worth lifting.

### Scoped `abandon` activities

**Today.** A scoped `schedule_activity` with `cancellation_policy: abandon`
is refused at completion with 409
`cancellation_scope_activity_abandon_not_supported`.

**Engine.** Supported. `ScopedActivityCancellation::fence` returns
`fenced: false`, `abandoned: true`, `waiting_for_stop: false` and
`history_event_id: null` for an `abandon` member, and writes nothing.
`ScopedActivityDeliveryPolicy::assertReady` treats it as ready at once. It
requires a remote activity (not local) with a recorded
`schedule_to_close_deadline_at`, and no `ActivityCancelled` for it.

**Decision.** Native supports it the same way:

- Admission drops the refusal. The existing rule for every `abandon`
  activity still applies: it needs a finite `schedule_to_close_timeout`
  (422 otherwise). Prepared local activities still cannot use `abandon`.
- Preparation freezes it as an ordinary activity member, with its policy
  already part of the descriptor hash.
- Delivery writes nothing for it and answers the engine's receipt. The
  member is ready at once.
- The activity is never asked to stop. It keeps running until its own
  schedule-to-close deadline, and its outcome is recorded as usual.
- A repeated or fresh delivery rebuilds the same receipt from history.

One deliberate difference: the engine refuses delivery when an `abandon`
member already has an `ActivityCancelled`, for example from a group's
`cancel_remaining`. Native keeps that cancellation as the member's outcome
and delivers. It refuses only a history in which a scope fenced an
`abandon` member, or one with no schedule-to-close deadline, with
`cancellation_scope_activity_abandon_not_supported`.

**What the workflow observes.** As for other members, the cancellation is
raised at the delivery boundary. The SDK rule for an await of the
abandoned activity: if its outcome is in history before
`CancellationScopeDelivered`, the await returns that outcome; otherwise it
raises the scoped cancellation, and an outcome recorded later never
changes what replay returns. The later outcome still wakes the run, as
any activity outcome does, and the replay finds nothing new to do. If the
run closes while the activity runs, the run's close rules apply: only a
cooperative-cancellation close leaves an `abandon` activity running
(Server #971); any other close settles it with the run's open work.

**Version.** Additive within `cancellation_scopes` version 1. The v1 design
listed `abandon` as refused and said a later version may add policies.
`activity_cancellation_policies` adds `abandon`. No history shape changes:
an SDK that reads v1 history never sees an abandoned member unless it
authored one.

**SDKs.** An SDK puts an `abandon` activity in a scope only when
`activity_cancellation_policies` lists `abandon`. PHP already decides from
that list. Go, Python and Rust refuse it before they read the list, so
each must drop that hard-coded check. No SDK reads `activity_cancellations`
receipts today, so delivery needs no change; each SDK adds the await rule
above.

### `cancellation-context/v2` for children

**Today.** A child that a scope cancels receives a
`durable-workflow.cancellation-context/v1` on its
`CooperativeCancellationRequested`, as a child of a whole-run cancellation
does. Its root is the scope request's root, its lineage has one entry per
run, and its deadline is the earlier of the scope's deadline and the
preparation's authority.

**Engine.** Sends `cancellation-context/v2`: the same fields plus
`scope_origin` (the parent's full scoped context) and
`scope_authority_deadline_at`, with `parent_request_id` set to the scope
request.

**Decision.** Native does not send v2, and will not. Children keep v1.

The reasons, in plain terms:

- **The child may run on a different SDK.** The context is written into
  the child's own history, which the child's worker replays. The child can
  be written in another language than its parent. The Go SDK accepts only
  v1 there (`workflow cancellation has an invalid recorded context`). A v2
  record would make that child's history fail to replay, and history
  cannot be rewritten.
- **The child does not need the scope origin to clean up.** v1 already
  gives it the root request, the reason, the requester, the lineage and a
  deadline capped by the scope's authority.
- **The origin is not lost.** The parent's `ChildCancellationRequested`
  records the full scope origin (`scoped-child-cancellation/v1`), so
  inspection and support tools can see which scope cancelled the child.

What guides can say: on Native, a child cancelled by its parent's scope
sees an ordinary cancellation context, and its `scope_origin` is always
empty. To find the scope, read the parent's `ChildCancellationRequested`.

**Version and detection.** No change.
`cancellation_scopes.child_request_context` stays
`durable-workflow.cancellation-context/v1`, and SDKs read it to know what a
child receives. A server that ever sent v2 would have to change this field
first.

### Qualification

Execution tests on SQLite, and on PostgreSQL and MySQL:

- `selection_pairs`: the capability list and refusals of other pairs; a
  timer beating a child that keeps running; a child and a group beating a
  timer, then cancelling it; a timer beating a condition; a timer racing a
  receipt-ordered condition, both outcomes; and a scoped child racing a
  scoped timer, delivered at the selection handle.
- `scope_execution`: an abandoned scoped activity left running, its
  receipt, a repeated delivery, its heartbeat and its later result; the
  schedule-to-close admission rule; the capability.

The worker OpenAPI document moves to version 100.
