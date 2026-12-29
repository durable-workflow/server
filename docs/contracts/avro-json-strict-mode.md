# Avro JSON strict mode

Server [#1598](https://github.com/durable-workflow/server/issues/1598)
delivers Avro JSON to workers with a binary fallback. The
[activity-poll contract](avro-json-activity-poll.md) returns the original
binary response on any authority mismatch, budget overrun or codec contention,
so an opted-in worker must still decode binary Avro. Strict mode is for a
worker that cannot. **The server never sends a strict worker binary Avro.**
It sends Avro JSON, or it sends nothing.

This contract defines strict mode in two phases. Phase 1 covers activity-only
workers. Phase 2 covers workflow workers, which read every workflow-task
surface as Avro JSON.

## Capability and authority

A worker opts in with the flat registration capability
**`avro_json_strict_v1`** in `POST /api/worker/register`. Strict mode exists
for a registration only when all three gates hold, as for every other Avro
JSON projection:

1. **Server switch.** `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` (phase 1)
   is a Native startup setting and defaults on when its prerequisites are on
   (following them when unset). Phase 2 has its own switch,
   described [below](#phase-2-workflow-workers). It accepts `true`, `false`, `1` or
   `0`. Other values refuse startup. Turning it on also requires
   `DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` and
   `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`. Native refuses to start with
   the strict switch explicitly `true` and either of them off.
2. **Authenticated worker route.** The worker authenticates with a worker,
   operator or admin credential. The `none` auth driver cannot register a
   strict worker.
3. **Persisted registration capability.** The registration row stores
   `avro_json_strict_v1` for the current incarnation, and every activity poll
   carries that incarnation's `registration_token`.

A request header, discovery, a saved poll receipt or a capabilities digest
creates no strict authority. Strict mode has no discovery member:
registration is the negotiation, and its reply is the only answer a worker
relies on.

## Registration

A strict registration is accepted only when the server can keep the "never
binary" promise for every route that worker kind uses. Otherwise
`POST /api/worker/register` refuses it with `409` and
`reason: "avro_json_strict_unavailable"`, writes no registration, and names
the unmet condition in `detail`:

| `detail` | Condition |
| --- | --- |
| `strict_switch_off` | The switch of a phase the registration needs is off: phase 1 for a registration that lists activity types or no workflow types, phase 2 for one that lists workflow types. With both off, every strict registration gets this. |
| `identity_required` | The `none` auth driver. |
| `workflow_phase_reserved` | The registration lists workflow types and phase 2 is off. |
| `missing_capability` | The registration needs phase 1 and its flags omit `activity_delivery_release_v1` or both versions of the activity-argument flag, `avro_json_activity_arguments_v1` and `_v2` (strict delivery uses the provisional-delivery projection only), or it lists workflow types and its flags omit both `avro_json_workflow_task_responses_v1` and `_v2`. |
| `worker_sessions_unsupported` | The manifest declares `worker_sessions` supported. Session-bound delivery has no Avro JSON projection. |

The ingress requirement is checked at startup, not per registration: the
strict switch cannot be on unless `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`
admits Avro JSON on every route an activity worker writes (`result`,
`failure.details` and heartbeat `details`), and
`DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` projects the one payload it reads
(`task.arguments`).

An accepted strict registration reply carries the confirmation
`"avro_json_strict": {"capability": "avro_json_strict_v1", "version": 1,
"phase": "activity"}`. With phase 2 on, the confirmation is version 2 and
names the registration's phase and every phase the server serves:
`{"capability": "avro_json_strict_v1", "version": 2, "phase": "workflow",
"phases": ["activity", "workflow"]}`. `phase` is `workflow` when the
registration lists workflow types, otherwise `activity`.

**A strict client must not poll unless its registration reply carries this
confirmation** with `capability` equal to `avro_json_strict_v1`. The reply's
`capabilities` list is not a confirmation: every server echoes the flags it
stored, including a server that has never heard of strict mode and would
send binary. A server older than this contract sends no `avro_json_strict`
member, so a client that follows this rule stops before any binary payload
can arrive. This holds on every registration, including a re-registration
after a server restart or a rolling deployment.

## Never binary (phase 1)

Every activity poll from a strict registration follows these rules. They
replace the binary fallback of the activity-poll contract for that worker
only. Other workers on the same queue are unchanged.

### Delivered

A leased, provisional delivery whose arguments project within every bound is
returned with `task.arguments` as `{"codec":"avro-json","value":…}`. The
bounds, authority reads and reply shape are the activity-poll contract's. A
standalone activity that was started without input has no `arguments`.

An activity in the cleanup of a cancelled run is delivered in the same way.
The reservation and the lease after `/admit` then last at most 60 seconds, so
the worker renews the lease while the activity runs.

### Transient failure: not leased, stays available

Codec contention, an authority read that times out or fails, a registration
replaced between claim and encoding, or any other condition that a later
poll may not repeat:

- The server releases the provisional delivery, exactly as
  `POST /api/worker/activity-tasks/{task_id}/release` does. No application
  attempt is spent and the task is ready again for any eligible worker.
- The poll's receipt is discarded, so a retry with the same
  `poll_request_id` is a fresh poll.
- The poll stays open, as any long poll does. It claims again, skipping
  marked tasks, until a task this worker can take is delivered or the poll's
  own wait (`timeout_seconds`, or the server default) ends, and then answers
  as an ordinary empty poll. After a transient decline the server waits
  briefly before it claims again, so a busy codec is not retried in a tight
  loop. Nothing in any answer is binary.

If the release itself cannot commit (for example the registration was
replaced), the poll still answers empty. The delivery then returns to the
queue when its provisional lease expires, as an abandoned delivery does
today.

### Deterministic failure: never offered to strict workers

A payload that cannot be projected for reasons that will not change on retry:

| `reason` | Cause |
| --- | --- |
| `arguments_not_inline` | The arguments are an external payload reference or another non-inline envelope. |
| `arguments_not_value` | The binary is not a complete inline Value, for example a protected frame. |
| `arguments_over_budget` | The binary or the Avro JSON envelope exceeds the inline bound, or the response exceeds `DW_MAX_PAYLOAD_BYTES`. Raise `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` or `DW_MAX_PAYLOAD_BYTES`. |
| `response_over_budget` | The response fits `DW_MAX_PAYLOAD_BYTES` but not the room left after the worker's capability-digest headers. Raise `DW_MAX_PAYLOAD_BYTES`, or have the worker send smaller digest headers. |

- The poll releases the delivery and stays open, as for a transient
  failure.
- The task is marked strict-ineligible with its `reason`. Later strict polls
  skip it before claiming, so it is never offered to a strict worker again.
- The task stays pending and ready for any binary-capable worker on the
  queue. Its attempts, deadlines and retry policy are unchanged.
- A budget mark (`arguments_over_budget` or `response_over_budget`) records
  the bounds it was measured against. After an
  operator raises `DW_MAX_PAYLOAD_BYTES` or `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES`,
  strict workers are offered the task again. If it still does not fit, it
  is declined and marked again with the new bounds.

**Strict mode never fails user work.** It refuses delivery. It does not drop,
time out, retry, fail or downgrade a task. The task's ordinary deadlines still
apply, as they would to a task no worker polls.

### Visibility

A strict-ineligible task is visible in three places:

- **Describe.** The activity's entry in
  `GET /api/workflows/{id}/runs/{runId}/activities` carries
  `"avro_json_strict": {"eligible": false, "reason": "…"}`.
- **Task-queue diagnostics.** With the switch on,
  `GET /api/task-queues/{name}` carries `avro_json_strict` with the count of
  strict-ineligible ready activity tasks by `reason`.
- **Metric.** With the switch on, `GET /metrics` carries the counter
  `dw_avro_json_strict_declines_total{reason}` for every strict decline,
  transient (`reason="transient"`) or deterministic.

### Routing

Strict mode adds no queue and no routing key. A strict-ineligible task is
claimed by the next binary-capable poll on its queue. If the queue has only
strict workers, the task waits, visibly, until a binary-capable worker polls
or an operator raises the limits. Operators who mix payload sizes should keep
at least one binary-capable worker on each queue that strict workers serve.

### Routes a strict worker cannot use

- Any claim for a strict registration that does not come from a strict activity
  poll, such as a carried poll, is refused with `409 avro_json_strict_route_unsupported`, and
  nothing is delivered.
- A strict poll without the registration's `registration_token` is refused
  with `422 avro_json_strict_registration_token_required` before any claim.

### Writes

A strict worker writes Avro JSON through the
[activity-worker input admission](avro-json-ingress.md#activity-worker-input-admission):
completion `result`, failure `failure.details` and heartbeat `details`. It
may also send plain JSON heartbeat details, which are not a binary payload.

### Client rules

- Do not poll unless the registration reply carries the `avro_json_strict`
  confirmation for `avro_json_strict_v1`, checked on every registration.
- Treat an empty answer as an ordinary empty poll. The server holds a strict
  poll for its wait, declines included, so an empty answer never means
  "poll again at once".
- Read `codec` on every delivered payload. If a payload is ever binary, for
  example from an older server after a downgrade, do not decode it: release
  the delivery with `POST …/release`, which needs no payload, and stop
  polling.

## Map order

A strict worker reads and writes only Avro JSON, so map order is the order
of JSON members both ways
([#1794](https://github.com/durable-workflow/server/issues/1794)). Its writes
are stored in their member order, and every projection writes each map's
members in stored order
([ingress](avro-json-ingress.md#map-order),
[responses](avro-json-workflow-task-responses.md#map-order)). A strict
worker whose maps keep insertion order therefore replays a side-effect or
local-activity result in the order it first saw, and it sees the same order
as a binary worker of the same run.

Strict mode adds no version of its own for this. Its confirmation stays
version 1 (activity phase) or 2 (workflow phase). A strict worker that
relies on the order lists the version 2 projection flags and checks that the
registration reply's `server_capabilities` advertise them. A server older
than #1794 does not know those flags: it refuses a strict registration that
lists only them with `missing_capability`, so the worker never polls it.

## Rollout and rollback

- Default on (follows its prerequisites when unset; set to `false` to disable).
  With the switch off, a registration that asks for strict mode
  is refused with `avro_json_strict_unavailable` (`strict_switch_off`), and a
  poll from a stored strict registration is refused with `409` and the same
  reason before any claim. A strict worker therefore receives nothing, never
  binary.
- Roll back by restarting with the switch off on the same rows. Stored
  strict registrations become inert refusals as above. Strict-ineligible
  marks stay on their tasks and are ignored. Binary workers claim every task,
  including marked ones, exactly as before.
- A server older than this contract does not know the flag and would deliver
  binary, but it sends no `avro_json_strict` confirmation, so a client that
  follows the registration rule never polls it. Releasing any binary
  delivery and stopping (the last client rule) covers a client that does
  not check.

## Phase 2: workflow workers

`DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` serves a strict registration
that lists workflow types. It defaults on when its prerequisites are on
(following them when unset) and accepts `true`, `false`, `1` or `0`. Native
refuses to start with it explicitly `true` unless
`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` admits Avro JSON on every
workflow-worker write and `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED`
projects every workflow-task response. The
[workflow-task response contract](avro-json-workflow-task-responses.md) and the
[workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission)
define those encodings. Phase 2 replaces their binary fallback for a strict
registration only.

A phase 2 registration carries `avro_json_strict_v1` and
`avro_json_workflow_task_responses_v2` (or `_v1`). If it also lists activity types, it
needs phase 1 and that phase's flags too. It is confirmed with version 2 and
`phase: "workflow"`, and the phase 1 client rule applies unchanged: do not
poll without the confirmation.

### Admission

Every workflow, update-validation and query poll from a phase 2 registration
is admitted before any claim:

- With phase 2 off: `409 avro_json_strict_unavailable`, `detail:
  "strict_switch_off"`.
- Without a `registration_token`: `422
  avro_json_strict_registration_token_required`.
- With a token that is not the registration's active one: `409`, as for any
  stale registration.

History, completion and continuation requests carry the same token, as in the
workflow-task response contract.

### Checked at claim

A workflow task is checked when it is claimed for a strict worker, before the
lease is returned. The check reads the run's history through the task's last
history sequence, page by page, and asks of every payload in it whether it
converts to Avro JSON within the inline bound. A strict worker therefore never
holds a lease whose later history page it cannot read. The server remembers,
per run and per set of bounds, the highest history sequence already checked,
so a later claim on the same run reads only the new events. That record is
held in memory: after a restart the first claim on a run checks its whole
history again.

Query and update-validation tasks are checked the same way at claim, with
their own arguments added. A history check that fails deterministically marks
the workflow task:

| `reason` | Cause |
| --- | --- |
| `history_not_inline` | A history payload is an external payload reference or another non-inline envelope. |
| `history_not_value` | A history payload is not a complete inline Value, for example a protected frame. |
| `history_over_budget` | A history payload, or one history event, exceeds the inline bound or the history page budget. |
| `arguments_not_inline`, `arguments_not_value`, `arguments_over_budget` | The same causes in a query's or update's arguments. |
| `response_over_budget` | The poll answer, shortened to its smallest first page, still exceeds `DW_MAX_PAYLOAD_BYTES`. |

### Declining

- **Deterministic, at claim.** The workflow task is marked strict-ineligible
  with its `reason`, its sticky binding is cleared, and the claim moves on to
  the next task. Nothing is leased and no attempt is spent. Later strict
  claims skip it. It stays ready for any binary-capable workflow worker on the
  queue, which claims it as its next ordinary attempt. Budget marks lapse
  when an operator raises the bounds, as in phase 1.
- **Queries and update validations** that fail the check are skipped and
  counted, with no mark: each is short-lived and is answered by a
  binary-capable worker or ends at its own deadline, which is its ordinary
  outcome with no worker to serve it.
- **After the claim.** If the leased answer cannot be projected (codec
  contention, a registration replaced during encoding, or a response over
  budget), the lease is returned with its attempt count restored and no lost
  lease counted. A deterministic reason also marks the task.
- **The poll stays open.** As in phase 1, a declined strict poll claims again,
  skipping marked tasks, until it delivers a task or its own wait ends, and
  waits briefly after a transient decline. Nothing in any answer is binary.

### Other surfaces

- **History pages.** A strict worker's `…/history` page is shortened to fit,
  as for any opted-in worker. If it still cannot be projected, the request is
  refused with `503 avro_json_strict_unavailable` (`detail:
  "projection_unavailable"`) and the worker retries the page. The claim-time
  check makes this a transient condition.
- **Completions.** The completion commits first. If its carried
  `workflow_poll` answer cannot be projected, that task is returned as above
  and the reply is sent without `workflow_poll`; the worker polls as usual.
- **Continuation v1 history.** A history that cannot be projected answers
  `{"continuation": {"version": 1, "eligible": false, "reason":
  "avro_json_projection"}}`, and the worker resumes through an ordinary poll.
- **Continuation completion (v1 and v2).** If the resumed run's workflow task
  was marked by the carried claim, the continuation declines with reason
  `avro_json_projection` inside its write transaction, and the activity result
  is recorded as usual. This happens, for example, when the activity's own
  result fits the inline bound as binary but not as Avro JSON.
- **The v2 boundary.** A strict worker cannot carry an activity poll on a
  completion, and admitting its activity records `ActivityStarted` after any
  tail it cached. Before a v2 continuation it reads `history_through_sequence`
  and `history_last_event_id` from the continuation history, which is sent as
  Avro JSON. A v2 request with the cached boundary declines `history_changed`.
- **Sessions** are refused at registration, as in phase 1.

### Visibility

- **Describe.** `GET /api/workflows/{id}/runs/{runId}` carries
  `"avro_json_strict": {"workflow_task": {"eligible": false, "reason": "…",
  "task_id": "…"}}` for a marked ready workflow task.
- **Task-queue diagnostics.** `GET /api/task-queues/{name}` adds
  `ineligible_ready_workflow_tasks` and counts their reasons with the activity
  reasons.
- **Metric.** `dw_avro_json_strict_declines_total{reason}` counts every phase
  2 decline, including skipped queries and update validations. It is shown
  when either phase's switch is on.

### Writes

A strict workflow worker writes Avro JSON through the
[workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission).
Stored rows, receipts and history stay binary.

### Rollback

Restart with `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` off on the same
rows. A stored phase 2 registration's polls are refused with
`strict_switch_off` before any claim. Marks stay on their tasks and are
ignored, so binary workers claim every task as before. A new phase 2
registration is refused with `workflow_phase_reserved`, or `strict_switch_off`
when phase 1 is also off.
