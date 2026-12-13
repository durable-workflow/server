# Avro JSON strict mode

Server [#1598](https://github.com/durable-workflow/server/issues/1598)
delivers Avro JSON to workers with a binary fallback. The
[activity-poll contract](avro-json-activity-poll.md) returns the original
binary response on any authority mismatch, budget overrun or codec contention,
so an opted-in worker must still decode binary Avro. Strict mode is for a
worker that cannot. **The server never sends a strict worker binary Avro.**
It sends Avro JSON, or it sends nothing.

This contract defines strict mode in two phases. Phase 1 covers activity-only
workers. Phase 2, workflow workers, is reserved: it needs Avro JSON responses
on every workflow-task surface first.

## Capability and authority

A worker opts in with the flat registration capability
**`avro_json_strict_v1`** in `POST /api/worker/register`. Strict mode exists
for a registration only when all three gates hold, as for every other Avro
JSON projection:

1. **Server switch.** `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` is a
   Native startup setting and defaults off. It accepts `true`, `false`, `1` or
   `0`. Other values refuse startup. Turning it on also requires
   `DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` and
   `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`. Native refuses to start with
   the strict switch on and either of them off.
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
| `strict_switch_off` | `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` is off. |
| `identity_required` | The `none` auth driver. |
| `workflow_phase_reserved` | The registration lists workflow types. Phase 2 is not available. |
| `missing_capability` | The flags omit `avro_json_activity_arguments_v1` or `activity_delivery_release_v1`. Strict delivery uses the provisional-delivery projection only. |
| `task_delivery_offers_unsupported` | The flags include `task_delivery_offers`. Offer delivery sends binary. |
| `worker_sessions_unsupported` | The manifest declares `worker_sessions` supported. Session-bound delivery has no Avro JSON projection. |

The ingress requirement is checked at startup, not per registration: the
strict switch cannot be on unless `DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED`
admits Avro JSON on every route an activity worker writes (`result`,
`failure.details` and heartbeat `details`), and
`DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED` projects the one payload it reads
(`task.arguments`).

An accepted strict registration reply carries the confirmation
`"avro_json_strict": {"capability": "avro_json_strict_v1", "version": 1,
"phase": "activity"}`.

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
bounds, authority reads and reply shape are the activity-poll contract's.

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

- `POST /api/worker/activity-tasks/offers` delivers binary, so a strict
  registration cannot negotiate offers. Any claim for a strict registration
  that does not come from a strict activity poll, such as an offer or a
  carried poll, is refused with `409 avro_json_strict_route_unsupported`, and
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

## Rollout and rollback

- Default off. With the switch off, a registration that asks for strict mode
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

## Phase 2: workflow workers (reserved)

A strict workflow worker would read history pages (start input, activity
results, signal, update and child payloads, memo), query and update
arguments, and would write workflow-task completions. Each surface needs its
own Avro JSON response encoding and ingress gate first. Until then a strict
registration that lists workflow types is refused with
`workflow_phase_reserved`, and the name
`DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` is reserved for that phase.
The [workflow-worker design](avro-json-workflow-workers.md) defines
those gates and the constraints phase 2 keeps. Version 1 of `avro_json_strict_v1` covers activity workers only. Phase 2 will
extend the same capability with a new version, so a worker can tell which
phases the server supports from the registration reply.
