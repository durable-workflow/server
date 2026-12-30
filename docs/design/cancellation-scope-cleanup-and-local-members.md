# Scoped cleanup, local members and group boundaries

Design for the first part of [Server #1808](https://github.com/durable-workflow/server/issues/1808).
It unblocks advertising prepared local activities
([Server #1827](https://github.com/durable-workflow/server/issues/1827)).
Source references are to `src/runtime/` on `main`.

## Why now

sdk-php's connected cooperative lane runs
`testRunCancellationResumesInheritedScopedCleanupBeforeRootDelivery` once a
Server advertises `prepared_local_activities`. A run cancellation reaches a
scope. The scope delivers. Then workflow code runs shielded cleanup inside
the delivered scope before the root delivery. With #1827 phase 3 in place,
this scenario fails on Native in three ways:

| Lane cases | Failure | Cause |
|---|---|---|
| `timer-*`, `cleanup-timer-*` | The run stays `waiting`. | Native refuses cleanup inside a delivered scope. A prepared local activity with a non-root `cancellation_scope_id` is refused with `local_activity_scope_not_recorded`. A `start_timer` with `cancellation_cleanup` fails `admission_refusal` with `operation_scope_cancellation_prepared`. |
| `local-*` | The SDK refuses a local activity in a scope. | `cancellation_scopes.member_kinds` lacks `local_activity`, and the contract lists it under `refused_member_kinds`. |
| `group-cleanup-timer-*` | `409 cancellation_scope_delivery_unavailable` | Scope delivery refuses a `parallel` boundary below the next sequence (`cancellation_scopes.rs::call_boundary`). |

Advertising `prepared_local_activities` waits until all three pass.
Otherwise the next Native release would fail qualification.

## 1. Cleanup inside a delivered scope (v1 fix)

The completion rules already accept the proof on `start_timer`:
`cancellation_cleanup: {scope_id, request_id, delivery_history_event_id}`.
Their message says "Shielded scoped timers require the original scope,
request and delivery identities". Nothing admits that proof yet. This part
follows PHP's `PortableLocalActivityCleanup::scopedSnapshot` and
`CancellationScopeDelivery::admissionRefusal`. It changes no v1 meaning, so
it ships in version 1.

- **Snapshot.** A proof is valid when all of these hold:
  - the scope's `CancellationScopeDelivered` has the proof's id and
    `request_id`;
  - the operation scope's preparation reference (`reference` with that
    delivery's `preparation_history_event_id`) has the same `root_context`;
  - the cleanup's sequence is at or after the delivery boundary's end.

  The snapshot records `scope_id`, `operation_scope_id`, `request_id`,
  `root_request_id`, `delivery_history_event_id`,
  `preparation_history_event_id`, `cleanup_deadline_at` (the delivered
  context's deadline) and `authority_deadline_at` (the preparation's).
- **Admission.** `admission_refusal` takes the proof. A valid snapshot for
  the prepared scope admits the command, subject only to the position
  reservation, as in PHP.
- **Timers.** `TimerScheduled` stores the snapshot as `cancellation_cleanup`.
  Scope inventories already skip such timers.
- **Prepared local activities.** `prepare` accepts the scoped proof and
  stores the snapshot in `activity_options.cancellation_cleanup` and
  `local_preparation.cancellation_cleanup`. Its deadlines are bounded by the
  earlier of `cleanup_deadline_at` and `authority_deadline_at`, and by the
  operation scope's current authority (`currentDeadline`). A pending run
  cancellation admits a scoped cleanup whoever cancelled its scope: the
  cleanup belongs to the scope and ends with the run's cleanup time at the
  latest. The refusals are
  `local_activity_cleanup_deadline_expired` and
  `local_activity_cleanup_authority_expired`.

## 2. Prepared local activities as scope members (additive)

- `member_kinds` adds `local_activity` and `refused_member_kinds` drops it,
  but only while Native advertises `prepared_local_activities`. The
  older recorded path (`record_local_activity`) never joins a scope.
- Preparation freezes a scoped prepared local execution as an activity
  member, with its `execution_mode`. Delivery fences it as run cancellation
  does (`cancellation_fence`). A `wait_cancellation_completed` member holds
  delivery until the hosting worker's stop receipt.
- `acknowledge-cancellation` accepts a scope request id as well as the run
  request id. This matches PHP's `recordLocalStopped`, which resumes the held
  scope delivery.

## 3. Parallel boundaries below the next sequence (additive)

Scope delivery accepts `parallel` with `sequence_span` greater than 1 below
the next sequence. Each member position is checked and fenced as in
`cooperative.rs`, which already serves run delivery at `parallel`
boundaries. `selection_handle` stays refused.

## Out of scope here

These remain in #1808: signal and condition wait members, selection pairs,
scoped `abandon`, and `cancellation-context/v2` for children.

## Order and verification

Each part lands as its own PR, with execution tests and contract updates:
1, then 2, then 3. The test of record is the local connected lane: the
`general-s1824` harness running sdk-php's `CooperativeCancellationTest`
against a build that advertises `prepared_local_activities`. The capability
is advertised in the PR after the lane's scoped scenario passes.
