# Avro JSON workflow-task responses

Gate W2 of the [workflow-worker design](avro-json-workflow-workers.md)
([Server #1598](https://github.com/durable-workflow/server/issues/1598)).
A workflow worker that opts in receives every payload of a workflow-task
response as Avro JSON. If the response cannot be converted, it receives the
ordinary binary response. Binary Avro remains the default, and storage,
receipts and history stay binary.

## Switch and discovery

`DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` defaults to on when
`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` is on, follows that setting when
unset, and accepts `true`, `false`, `1` or `0`. Any other value refuses
startup. So does explicit `true` without
`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED`, because a worker
that reads Avro JSON must be able to write it
([workflow-worker input admission](avro-json-ingress.md#workflow-worker-input-admission)).

The profile is advertised only when the switch is on **and** worker
authentication is enforced. It is never advertised under the `none` driver.
When it is advertised, `GET /api/cluster/info` lists it under
`worker_protocol.server_capabilities`, and so does every successful worker
reply's `server_capabilities`:

```json
{
  "avro_json_workflow_task_responses_v1": {"supported": true, "version": 1},
  "avro_json_workflow_task_responses_v2": {"supported": true, "version": 2}
}
```

Both descriptors name the same projection. Version 2, since
[#1794](https://github.com/durable-workflow/server/issues/1794), is the
promise that maps arrive in their stored order ([map order](#map-order)). A
worker that relies on that order checks for version 2. Version 1 stays
advertised for workers that already list it.

Each descriptor follows the rules of `avro_json_activity_arguments_v1` (see
[activity polls](avro-json-activity-poll.md#discovery)): a worker checks
`supported` and the exact `version` of the member it uses. An absent or
malformed member means the profile is unavailable. The profile is part of
the common capabilities digest, and that digest changes when the profile is
withdrawn.

## Registration and requests

A worker opts in by listing `avro_json_workflow_task_responses_v2`, or
`avro_json_workflow_task_responses_v1`, in the flat `capabilities` array of
`POST /api/worker/register`. Either flag grants the same projection. List
version 2 only when its descriptor is advertised: a server that does not
know it ignores it and sends binary. It then sends that
registration's `registration_token` in the JSON body of each request whose
answer can carry payloads:

- the workflow-task, query-task and update-validation polls;
- `…/workflow-tasks/{id}/history`;
- `…/workflow-tasks/{id}/complete`, `…/activity-tasks/{id}/complete` and
  `…/activity-tasks/{id}/continuation/complete`, for their carried workflow
  poll and `continuation_tail`;
- `…/activity-tasks/{id}/continuation/history`.

The registration is named by the request's `worker_id`, or else its
`lease_owner`. For each response the server checks three things, once before
conversion and again after it:

- the registration carries the flag;
- it is active and fresh;
- the token is its active incarnation.

A request without a token receives the ordinary binary answer, and no
fallback is counted.

## What is converted

Every `{"codec":"avro","blob":…}` envelope in the response becomes
`{"codec":"avro-json","value":…}`. The `value` is one datum of the
[Value schema](../../schema/durable_workflow.protocol.Value.v1.avsc), written
as the [activity-poll contract](avro-json-activity-poll.md#reply-interpretation)
describes, with each map's members in stored order ([map order](#map-order)).

Two members are skipped and keep their own contracts:

- `server_capabilities`;
- a carried `activity_poll`, which belongs to `avro_json_activity_arguments_v1`.

This covers, among others:

- `task.arguments`, the start input;
- every payload in `history_events`: activity arguments, results and failure
  details, signal arguments, update arguments and results, child output,
  side effects, memo `entries`, and continue-as-new arguments;
- the query task's `workflow_arguments` and `query_arguments`;
- the update-validation task's `workflow_arguments` and `update_arguments`;
- the v2 `continuation_tail.history_events`;
- the continuation v1 history's `arguments` and `history_events`.

A test walks every response of a run that writes each of these rows. It fails
on any binary envelope or bare binary frame left in a response the worker was
granted, so a payload added later is not left behind unnoticed. Members that
are already plain JSON stay plain JSON: the start memo, search attributes and
failure messages.

## Map order

Each map's members are written in the order of the stored binary's entries,
at every depth. The stored order is the writer's: a binary blob is stored as
sent, and Avro JSON input is stored in its member order
([ingress map order](avro-json-ingress.md#map-order)). So a payload written
as `{"b":1,"a":2}` arrives with `b` first, for every payload in the response:
side-effect and local-activity results, activity results, signal arguments
and the rest.

A worker that converts the Avro JSON back to binary, writing the members in
the order received, gets the stored bytes back. A worker that decodes the
members into an ordered map sees what a binary worker sees for the same
history. A run can therefore move between an Avro JSON worker and a binary
worker, and replay sees one order. That covers a mixed fleet and a rollback
that turns this projection off.

A stored map that repeats a key is read as binary readers that keep order
read it: the key at its first position, with its last value. Avro JSON cannot
repeat a member, so converting it back gives the map without the repeat.

Native has projected maps in stored order since this projection shipped
(Native 3.55.0). Until #1794 this contract said UTF-8 key order, which the
projection never wrote. Version 2 records the promise. Native writes in
UTF-8 key order only the values it builds itself, such as memos and failure
records.

## One codec per response

A response converts whole or not at all. If any payload is an external
reference, an Avro envelope that is not exactly `codec` plus `blob`, or a
bare binary frame, the whole response is sent binary. The same applies to an
invalid Value or a bound that is not met. Each poll, history page, query
task, update-validation task and completion is decided on its own, so one
page can be Avro JSON and the next binary.

A retried poll with the same `poll_request_id` replays its stored binary
answer, and that answer is projected again under the current authority.

## Bounds

| Bound | Limit |
| --- | --- |
| Each payload's binary, before expansion | 64 levels, 16,384 Values |
| Each payload's base64 text and its Avro JSON envelope | `DW_MAX_PAYLOAD_BYTES`, lowered by any `DW_V2_LIMIT_PAYLOAD_SIZE_BYTES` |
| The whole uncompressed response | `DW_MAX_PAYLOAD_BYTES`, less room for one capabilities-digest member per capabilities copy |

### History pages shrink to fit

The bound can be exceeded by one of these pages:

- a workflow poll's or offer's first page;
- a `…/history` page;
- the first page of a workflow poll carried by a completion.

Such a page is read again with fewer events, down to one, until it fits. Its
`next_history_page_token`, and in workflow-turn mode its
`workflow_task_turns` and `workflow_task_turn_inputs`, come from that shorter
read. The worker follows the token as it would for any other page. A poll
that asked for the whole history can therefore receive a page with a next
token.

The page falls back to binary only when one event does not fit alone, or
after eight shorter reads. It also falls back when it is the sticky suffix of
a workflow-turn history, because no history request can name that start.
Continuation v1 history, the v2 tail, query tasks and update-validation tasks
are not paged, so they fall back whole.

Conversion runs before history compression. A worker that accepts `gzip` or
`deflate` receives a `history_events_compressed` page whose events are Avro
JSON.

## Fallback

For an opted-in worker that presented a token, each of these sends the
ordinary binary response:

- missing or stale authority;
- an invalid or non-inline payload;
- a bound that cannot be met;
- an unavailable codec permit or page read.

No task is released, retried or failed. Each case is counted:

```
dw_avro_json_workflow_task_fallbacks_total{surface,reason}
```

| Label | Values |
| --- | --- |
| `surface` | `workflow_poll`, `history`, `completion`, `continuation_history`, `query`, `update_validation` |
| `reason` | `authority`, `not_inline`, `not_value`, `payload_over_budget`, `response_over_budget`, `unavailable` |

The metric is exposed on `GET /metrics` while the switch is on.

## Rollback

Restart with the switch off. The rows need no change. Workers receive binary
again, discovery and replies withdraw both descriptors, and registrations
that still list either flag are inert. The binary blobs carry the same map
order the projection showed. An older server ignores the flag and sends
binary, which an opted-in worker must still accept.
