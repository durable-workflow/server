# Avro JSON for workflow workers (design)

**Status:** design for Server
[#1598](https://github.com/durable-workflow/server/issues/1598). W1 is
implemented; its contract is the
[workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission),
which replaces the W1 sections below. W2 is implemented; its contract is
[Avro JSON workflow-task responses](avro-json-workflow-task-responses.md),
which replaces the W2 sections below. W3 is implemented; its contract is
[strict-mode phase 2](avro-json-strict-mode.md#phase-2-workflow-workers),
which replaces the W3 section below.

A workflow worker reads more payloads than an activity worker. It replays
history, answers queries and validates updates, and its writes carry
commands with their own payloads. The
[activity-poll contract](avro-json-activity-poll.md) and the
[activity-worker input admission](avro-json-ingress.md#activity-worker-input-admission)
cover only an activity worker's one argument and its three writes. This
design covers every payload a workflow worker receives or sends. Strict
workflow workers, which never receive binary, depend on it and are the
third gate ([strict-mode phase 2](avro-json-strict-mode.md#phase-2-workflow-workers)).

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
   `registration_token`. That covers polls, history pages and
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
| `POST /api/worker/workflow-tasks/poll` | `history_events[*]` (below) |
| `POST /api/worker/workflow-tasks/{task_id}/history` | `history_events[*]` |
| `POST /api/worker/activity-tasks/{task_id}/complete` with a carried workflow poll | `workflow_poll.answer.task`, as for a workflow poll |
| `POST /api/worker/activity-tasks/{task_id}/continuation/history` (v1) | `history_events[*]` |
| `POST /api/worker/activity-tasks/{task_id}/continuation/complete` (v1 and v2) | `continuation_tail.history_events[*]`, and on a decline the carried `workflow_poll.answer.task` |
| `POST /api/worker/query-tasks/poll` | `workflow_arguments`, `query_arguments`, `history_events[*]` |
| `POST /api/worker/update-validation-tasks/poll` | `workflow_arguments`, `update_arguments`, `history_events[*]` |
| `POST /api/worker/query-tasks/{task_id}/history` | `history_events[*]` |
| `POST /api/worker/update-validation-tasks/{task_id}/history` | `history_events[*]` |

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

Implemented. The
[workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission)
lists the routes and members. It differs from this design in two places:

- It also admits the cancellation-scope checkpoint
  (`…/cancellation-scopes/checkpoint`), whose commands are applied as a
  completion applies them. A strict worker that checkpoints a side effect
  would otherwise have to write binary.
- On query completion it admits `result_envelope`, the query's Avro payload.
  The `result` member is plain JSON that the caller receives as sent, and it
  was never binary.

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

Implemented as the
[workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission).
The rules are the activity-worker admission's, applied to every member of
the request before the task is read. Request digests, including the
continuation `request_hash`, are taken over the converted body.
Conversion writes each map's entries in the order of its JSON members
([map order](avro-json-ingress.md#map-order),
[#1794](https://github.com/durable-workflow/server/issues/1794)), so the
stored order is the writer's in either encoding. Up to Native 3.56.0 it
wrote UTF-8 key order. Values Native builds itself are canonical: since
[#1767](https://github.com/durable-workflow/server/issues/1767) its encoder
writes UTF-8 key order. One difference from this design: a resend that
carries the same bytes in the other encoding is the same request, not
`409 conflicting_completion`. Only a resend whose values or bytes differ
conflicts, and that includes a map in another order.

## Response rules (W2)

Implemented as [Avro JSON workflow-task responses](avro-json-workflow-task-responses.md).
Deviations from the rules below:

- **Generic conversion.** Every `{"codec":"avro","blob":…}` envelope outside
  `server_capabilities` and a carried activity poll is converted, not a fixed
  member list, so a payload added later is converted too. A bare frame in a
  payload member is converted as well. For example, an `ActivityFailed`
  event's `activity.exception.details` is stored bare. A bare frame anywhere
  else sends the response binary.
- **Completions are surfaces.** A completion that carries a workflow poll or
  a `continuation_tail` is projected as one response.
- **Shrinking.** It applies to every first page, carried ones included, and
  to `…/history` pages. It does not apply to a workflow-turn sticky suffix,
  which falls back.
- **Authority.** It is the registration row (flag, fresh, active token), read
  before and after conversion. It is not a claim-time capability snapshot.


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

## Strict workflow workers (W3)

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
  cannot negotiate carried activity polls that would deliver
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
