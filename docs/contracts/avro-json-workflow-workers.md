# Avro JSON for workflow workers (design)

**Status:** design for Server
[#1598](https://github.com/durable-workflow/server/issues/1598). Nothing here
is implemented. It fixes the names, authority, bounds and failure rules before
the work is scheduled, so each gate below can be built and merged on its own.

A workflow worker reads more payloads than an activity worker. It replays
history, answers queries and validates updates, and its writes carry
commands with their own payloads. The
[activity-poll contract](avro-json-activity-poll.md) and the
[activity-worker input admission](avro-json-ingress.md#activity-worker-input-admission)
cover only an activity worker's one argument and its three writes. This
design covers every payload a workflow worker receives or sends. Strict
workflow workers, which never receive binary, depend on it and are the
reserved third gate ([strict-mode phase 2](avro-json-strict-mode.md#phase-2-workflow-workers-reserved)).

## Gates

The work ships in three gates. Each one has its own startup switch, defaults
off, and leaves the earlier gates unchanged.

| Gate | Switch | Negotiation | What it adds |
| --- | --- | --- | --- |
| W1. Workflow-worker input | `DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` | Discovery member `avro_json_workflow_worker_input_v1` | Avro JSON admitted in every payload member a workflow worker writes. |
| W2. Workflow-task responses | `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` | Registration flag `avro_json_workflow_task_responses_v1` | Avro JSON in every payload member a workflow worker receives, with a binary fallback. |
| W3. Strict workflow workers (reserved) | `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` | `avro_json_strict_v1` version 2, `phase: "workflow"` | W2 with the fallback replaced by the never-binary rules. |

W1 comes first. A worker that receives Avro JSON must be able to answer in Avro
JSON. W3 needs both, so its switch refuses startup unless W1 and W2 are on.
This matches the activity phase, where the strict switch requires the argument
and worker-input switches.

## Authority

Every gate uses the same three-gate authority as the existing Avro JSON
surfaces. A projection or admission exists for a request only when all three
hold.

1. **Server switch.** The gate's switch is a Native startup setting. It
   accepts `true`, `false`, `1` or `0`, and any other value refuses startup.
2. **Authenticated worker route.** The request passes the worker-plane guard
   with a worker, operator or admin credential. With the `none` auth driver,
   ingress answers `403 avro_json_requires_identity` and egress stays binary.
3. **Persisted registration capability.** For egress, the worker's
   registration row stores the gate's flag for the current incarnation. Every
   request that receives payloads carries that incarnation's
   `registration_token`. That covers polls, offers, history pages and
   continuation requests. Ingress has no registration requirement. The attempt
   or lease fence decides who may write, as it does for activity-worker
   input.

A request header, discovery, a saved poll receipt or a capabilities digest
grants no authority. The server checks the registration at claim time and
again before it returns the response, as the activity-poll contract does.

## Surfaces

### What a workflow worker receives (W2)

| Route | Payload members |
| --- | --- |
| `POST /api/worker/workflow-tasks/poll` and `…/offers` | `history_events[*]` (below) |
| `POST /api/worker/workflow-tasks/{task_id}/history` | `history_events[*]` |
| `POST /api/worker/activity-tasks/{task_id}/complete` with a carried workflow poll | `workflow_poll.answer.task`, as for a workflow poll |
| `POST /api/worker/activity-tasks/{task_id}/continuation/history` (v1) | `history_events[*]` |
| `POST /api/worker/activity-tasks/{task_id}/continuation/complete` (v1 and v2) | `continuation_tail.history_events[*]`, and on a decline the carried `workflow_poll.answer.task` |
| `POST /api/worker/query-tasks/poll` and `…/offers` | `workflow_arguments`, `query_arguments`, `history_events[*]` |
| `POST /api/worker/update-validation-tasks/poll` and `…/offers` | `workflow_arguments`, `update_arguments`, `history_events[*]` |

Within a history event, the members projected are exactly the ones
`history_presentation::payload` presents as `{"codec":"avro","blob":…}`
envelopes. PHP-written bare strings are wrapped first and then projected the
same way. By event type:

| Payload | Event and member |
| --- | --- |
| Start input | `WorkflowStarted.arguments` |
| Activity results | `ActivityCompleted.result`, `activity.result` |
| Activity failure details | `ActivityFailed.exception.details` |
| Activity arguments in history | `ActivityScheduled.arguments`, `activity.arguments` |
| Signals | `SignalReceived` and `SignalApplied` `arguments`, `command.payload` |
| Updates | `UpdateAccepted` and `UpdateApplied` `arguments`, `UpdateCompleted.result` |
| Children | `ChildRunCompleted` `output` or `result`, `ChildRunFailed.exception.details` |
| Side effects | `SideEffectRecorded.result` |
| Memo | `MemoUpserted` `entries` and `merged` (Avro map envelopes) |
| Continue-as-new | `WorkflowContinuedAsNew.arguments` |

The following are already plain JSON and are not projected. A test pins that
they stay that way:

- The start memo on `WorkflowStarted`, which is admitted as JSON.
- Search attributes, both `upsert_search_attributes` and their history
  events, which are typed JSON values.
- `fail_workflow`, `fail_update` and failure messages.

Payloads that cannot be projected keep the existing rules:

- **External payload references** stay references. The object they point to
  is binary Avro.
- **Protected frames** stay opaque.

For an opted-in, non-strict worker, either one makes the whole response fall
back to binary. For a strict worker it is a decline (see the strict-gate
section below).

### What a workflow worker sends (W1)

| Route | Payload members |
| --- | --- |
| `POST /api/worker/workflow-tasks/{task_id}/complete` | `commands[*]` members below |
| `POST /api/worker/activity-tasks/{task_id}/continuation/complete` (v1 and v2) | `result`, and `commands[*]` members below |
| `POST /api/worker/query-tasks/{task_id}/complete` | `result` |

The command members are the `command_payloads::FIELDS` list:

| Command | Members |
| --- | --- |
| `complete_workflow` | `result` |
| `schedule_activity` | `arguments` |
| `start_child_workflow` | `arguments` |
| `continue_as_new` | `arguments` |
| `complete_update` | `result` |
| `record_side_effect` | `result` |
| `record_local_activity` | `arguments`, `result` |
| `start_service_operation` | `request_payload` |
| `upsert_memo` | `entries` |
| `signal_external_workflow` | `arguments` |

The continuation routes belong here, not to activity-worker input, because
they carry workflow commands. That section of the ingress contract says so,
and W1 is the gate it reserves.

### Keeping the list complete

A list typed by hand goes stale when a new event or command gains a payload.
Each gate therefore ships an inventory test as its acceptance check:

- One execution test drives a run through every row above: start input,
  activity result and failure, signal, update accept and complete, child
  complete and fail, side effect, memo upsert, search attributes,
  continue-as-new, a query, an update validation, and continuation v1 and v2.
- For W2, the test walks every response an opted-in worker receives. It fails
  on any `{"codec":"avro"}` envelope, or any bare string, in a payload member.
- For W1, the test sends every write member as Avro JSON. It then compares
  the stored rows with the same run driven by a binary worker.
- A new payload member that is not covered fails the test.

## Ingress rules (W1)

W1 reuses the activity-worker admission unchanged in everything but its
member list:

- The worker-plane guard runs first.
- Each member on the path to an envelope must occur once. The envelope is
  exactly `codec` and `value`.
- The datum is checked against the fixed Value schema with the 64-level and
  16,384-Value limits.
- A binary form over `DW_MAX_PAYLOAD_BYTES` is
  `413 avro_json_payload_too_large`.
- Codec unavailability is `503 avro_json_codec_unavailable`.
- Every refusal happens before the task is read, so it records nothing and
  leaves the lease unchanged.

After conversion, each member is the padded single-object binary with UTF-8
map key order, and the request follows the binary path unchanged. That
includes the command normalizer, the payload checks and the continuation
prefix proof.

Retries need two more rules:

- **Digests are computed after conversion.** Continuation receipts store
  `request_hash` over the whole body. W1 computes it, and every other request
  digest, over the converted binary body. Conversion is canonical, so an
  identical Avro JSON resend matches its first send. A resend that switches
  encoding is a different request and gets `409 conflicting_completion`, as
  any changed body does today.
- **Canonical conversion.** Conversion writes every map's entries in UTF-8
  key order, so the same value always converts to the same bytes. Since
  [#1767](https://github.com/durable-workflow/server/issues/1767), every
  Native encoder does: before it, `encode` wrote maps in a different order on
  each call, which would have made a retried conversion hash differently.

With the switch off, every listed member refuses an `avro-json` envelope with
`422 unsupported_payload_codec` and writes nothing. The worker can resend the
same outcome as binary under the same fence. Discovery publishes
`avro_json_workflow_worker_input_v1` under `capabilities` only while the
switch is on and authentication is enforced. Version 1 covers exactly the
members above and never widens. A new member needs version 2.

## Response rules (W2)

### Registration

A worker opts in with the flat registration flag
`avro_json_workflow_task_responses_v1`. Registration and discovery advertise
the profile under `server_capabilities` as
`{"avro_json_workflow_task_responses_v1": {"supported": true, "version": 1}}`,
in the same way and with the same digest rules as
`avro_json_activity_arguments_v1`.

### One codec per response

A response is projected whole or not at all. Every payload member in it is
Avro JSON, or every one keeps its binary envelope. The rules:

- A worker still reads `codec` on every payload. All-or-nothing keeps one
  history page decodable by one code path. It also keeps the fallback a single
  decision with a single metric label.
- History pages, query tasks and update-validation tasks are projected
  independently. One page can be Avro JSON and the next binary, if the next
  page's projection fails.
- A retried poll with the same `poll_request_id` replays the stored binary
  answer, which is projected again under the current authority. Receipts and
  storage stay binary.

### Bounds

The bounds are the activity-poll contract's, applied per payload and per
response:

| Bound | Limit |
| --- | --- |
| Validation of each payload's binary before expansion | 64 levels, 16,384 Values |
| Each payload's binary and Avro JSON envelope | `DW_MAX_PAYLOAD_BYTES` and any `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` |
| The whole uncompressed response, after room for capabilities-digest growth | `DW_MAX_PAYLOAD_BYTES` |

History pages add one rule. The page size is already the server's choice,
bounded by `history_page_size` and `DW_HISTORY_PAGE_SIZE_MAX`. A projected page
that would exceed the response bound is shortened, never below one event, and
its next-page token moves accordingly. Only an event that does not fit alone
makes the page fall back. Projection runs before history compression, so a
`history_events_compressed` page holds Avro JSON events.

### Fallback

For an opted-in, non-strict worker, the following all return the ordinary
binary response:

- missing or stale registration authority;
- a payload that is not inline or not a Value;
- a bound that cannot be met;
- an unavailable codec or authority read.

`dw_avro_json_workflow_task_fallbacks_total{surface,reason}` counts them. A
binary-capable worker never loses a task to projection.

## Never-fail rule

Nothing in any gate fails, retries, times out or drops user work:

- **W1** refuses a write before reading the task. The worker resends it,
  either corrected or as binary.
- **W2** falls back to binary.
- **W3** declines delivery. It never fails anything.

## Strict workflow workers (W3, reserved)

W3 is specified when it is scheduled, after W1 and W2 merge. These constraints
are fixed now so that W1 and W2 do not preclude it:

- **Version 2 of the existing capability.** W3 extends `avro_json_strict_v1`
  to version 2 with `phase: "workflow"`. It does not add a new flag. The
  confirmation member then names `"phases": ["activity", "workflow"]`. The
  phase 1 client rule still applies: do not poll without the confirmation.
- **Declining a workflow task.** A workflow task that cannot be projected is
  released with no workflow-task attempt spent and no lost lease counted. It
  is marked strict-ineligible with a reason (`history_not_inline`,
  `history_not_value`, `history_over_budget`, `response_over_budget`) and left
  ready for a binary-capable workflow worker on its queue. A sticky task that
  is marked returns to the run's normal queue. The strict poll is held until
  its wait ends, as in phase 1.
- **Checked at claim.** Eligibility is checked when the task is claimed, not
  page by page after delivery. A strict worker must never hold a lease whose
  later history page it cannot read. A per-run watermark records the highest
  history sequence already checked, so a claim checks only new events.
- **Queries and update validations.** These are declined the same way. A
  query that only strict workers could serve ends at its own query deadline,
  as it would with no worker polling. That is the query's ordinary outcome,
  not a failure of the run.
- **Continuation.** v2 adds the decline reason `avro_json_projection`, which
  is checked inside the write transaction before commit. The carried workflow
  poll then follows the strict workflow-poll rules. A strict registration
  cannot negotiate offers or carried activity polls that would deliver
  binary, as in phase 1.
- **Until W3 ships,** a strict registration that lists workflow types is
  still refused with `workflow_phase_reserved`.

## Rollout and rollback

Each switch is read at startup. To roll back, restart with it off on the
same rows:

- **W1:** stored payloads are already binary, so no data changes.
- **W2:** workers receive binary again. A discovery-driven worker sees the
  descriptor withdrawn. Registrations need no change.
- **W3:** strict workflow registrations become inert refusals and the marks
  are ignored, as in phase 1.

An older server has none of these switches. It refuses W1 envelopes with
`422` and sends W2 workers binary, which they must still accept. It sends no
W3 confirmation.

## Qualification per gate

Each gate merges with:

- the inventory test on SQLite, PostgreSQL, MySQL and MariaDB;
- mutation checks on its authority and bound decisions;
- a live run against the built binary with a worker that has no binary Avro
  decoder (W2 and W3) or no binary Avro encoder (W1);
- the regression-corpus validator.

The gate's contract section then replaces the matching part of this design.
