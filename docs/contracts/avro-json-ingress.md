# Avro JSON ingress retry contract

Server [#1598](https://github.com/durable-workflow/server/issues/1598) tracks review before this format can be admitted over HTTP. The first ingress qualification covers stream appends, workflow-task completions, keyed signals, and keyed updates.

A selected payload field can carry the exact envelope `{"codec":"avro-json","value":<Value datum>}`. The reader takes the envelope and datum from the original JSON so duplicate fields and exact number spellings are visible. It checks the fixed Value schema and existing depth, count, and byte limits. It then replaces the envelope with `{"codec":"avro","blob":"…"}`, using padded single-object binary with each map's entries in the order of its JSON members ([map order](#map-order)). HTTP integration must preserve the existing authentication and route ownership checks. The full conversion must succeed before payload validation, receipt lookup and durable application. Binary inputs retain their supplied blob strings.

| Route | Identity after conversion | Retry with an equal map in a different order, in either encoding |
| --- | --- | --- |
| Stream append | The existing stream and message ID compare the exact codec and blob. | Conflicts unless the bytes match the first append. The original position and delivery stay bound. |
| Workflow-task completion | The existing claim receipt compares the fully normalized request, including its exact payload strings. | Follows the existing nonmatching-receipt response. The original completion stays recorded once. |
| Keyed plain signal | The existing typed intent includes the signal name, target and decoded argument Values. | Returns the original receipt and keeps its original stored arguments. |
| Keyed plain update | The existing typed intent includes the update name, target and decoded argument Values. | Returns the original receipt and keeps its original stored arguments. |

Avro JSON and binary with the same map order are the same bytes, so they interoperate on all four routes. Changing a typed argument, including its numeric branch, double bits or Unicode code points, changes the typed intent. Protected frames and existing external references keep their existing rules.

The storage, history, export and replay paths see binary Avro. The conversion reads no historical payloads and rebuilds no historical receipt digests. Worker response negotiation and its projected byte limits have a separate review gate.

## Map order

Since [#1794](https://github.com/durable-workflow/server/issues/1794), the
stored order of a map is the order its writer sent, in either encoding:

- **Binary.** The blob is stored as sent, so its map entries keep the order
  the writer wrote them in.
- **Avro JSON.** The conversion writes each map's entries in the order of the
  JSON object's members, at every depth. `{"b":…,"a":…}` is stored as the
  bytes of a binary writer that wrote `b` first. A repeated member is still
  refused.
- **Responses.** The Avro JSON response projections write each map's members
  in the order of the stored binary's entries
  ([workflow-task responses](avro-json-workflow-task-responses.md#map-order),
  [activity arguments](avro-json-activity-poll.md#map-order)).

A writer whose language keeps map order, such as a Python `dict` or a PHP
array, therefore reads back the order it wrote, in either encoding and on
every replay. Earlier servers, up to Native 3.56.0, wrote Avro JSON maps in
UTF-8 key order. Payloads they stored keep those bytes.

Every identity that compares bytes compares the stored bytes. Avro JSON and
binary with the same map order are one request, and the same map in another
order is a different one, in either encoding. Typed intents (keyed signals,
signal-with-start and updates) compare decoded values, so they ignore map
order and keep the first request's stored bytes.

When Native builds a payload from a caller's arguments, it keeps the caller's
order inside each argument: a signal's or update's value and command record,
and the argument list of a map-rooted request, whose values stay in key order.
Memo `entries` and `merged` are the exception: Native merges memos and
writes them in UTF-8 key order.

## Keyed current-run signal admission

`DW_AVRO_JSON_SIGNAL_INPUT_ENABLED` is a Native startup setting. It defaults
off. Unset, `false`, or `0` keeps the ordinary request parser, which refuses
an `avro-json` envelope. Explicit `true` or `1` admits Avro JSON on one route
only: `POST /api/workflows/{workflow_id}/signal/{signal_name}`. Native refuses
invalid values at startup.

When enabled, the route accepts this body:

```json
{
  "request_id": "order-42-shipped",
  "input": {"codec": "avro-json", "value": {"value": {"durable_workflow.protocol.ArrayValue": {"items": []}}}}
}
```

- The caller must authenticate as an operator or admin through the existing
  route guard. The `none` auth driver gets `403 avro_json_requires_identity`
  before any conversion.
- `request_id` is required. The keyed signal row in the table above decides
  retries.
- `input` must be exactly `codec` and `value`. The datum is checked against the
  fixed Value schema and the depth, count and byte limits. A refusal happens
  before the signal transition, so it writes no receipt, command, signal or
  history row.
- The response is the ordinary signal response. It contains no payload.

This switch admits no other route. The selected-run signal route,
signal-with-start, the activity-worker write routes and the workflow-worker
write routes each have their own switch, described below. Every other route,
including updates and stream appends, keeps its existing parser, which refuses
the `avro-json` codec.

Restart with the switch off to roll back. Stored signals are already binary,
so no data changes. A binary retry with the same typed arguments under the
same `request_id` returns the original receipt.

### Discovery

Native 3.53.0 admits the route but does not advertise it. From 3.54.0,
an instance with the switch on and authentication enforced publishes this
member under `capabilities` in `GET /api/cluster/info`:

```json
{
  "avro_json_signal_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. The member is not part of
`worker_protocol.server_capabilities`, so it does not change worker
registration replies or the worker capabilities digest.

Version 1 covers only the keyed current-run route above. It does not cover
selected-run signals, signal-with-start or any other route. Those routes need
their own reviewed admission and their own discovery member. This member never
widens to cover them.

A client treats an absent or malformed member, a `supported` value other than
literal `true`, or an unknown version as unavailable, and sends binary Avro.
This applies to every Avro JSON ingress member below.
Discovery describes the instance that answered. During a rollout or rollback,
another instance can still refuse with `422 unsupported_payload_codec`. That
refusal writes nothing, so the client can resend the same signal as binary
Avro under the same `request_id`. If an earlier Avro JSON attempt was
admitted, the binary retry with the same typed arguments returns its original
receipt.

The member describes a request format only. Discovery does not grant
authority: the signal route still requires an operator or admin credential,
and the namespace and the `request_id` rules above apply unchanged.

## Selected-run signal admission

`DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED` is a separate Native startup
setting. It defaults off and accepts the same values as the keyed switch.
Explicit `true` or `1` admits Avro JSON on one route only:
`POST /api/workflows/{workflow_id}/runs/{run_id}/signal/{signal_name}`.
Native refuses invalid values at startup. The two signal switches are
independent: neither one admits Avro JSON on the other's route.

The body, ordering and refusals are the keyed current-run rules above:

- The caller must authenticate as an operator or admin through the existing
  route guard. The `none` auth driver gets `403 avro_json_requires_identity`
  before any conversion.
- `request_id` is required.
- `input` must be exactly `codec` and `value`, and the datum is checked
  against the fixed Value schema and the depth, count and byte limits.
- Conversion completes before the signal transition, so a refusal writes no
  receipt, command, signal or history row.
- The response is the ordinary signal response. It contains no payload.

The existing run gate is unchanged. When `{run_id}` is not the instance's
current run, the converted request is refused with
`409 historical_run_command_rejected` and writes nothing.

The typed intent for this route also names the selected run, as it does for
binary input. A retry on the same route with an equal typed value, whether
Avro JSON in another member order or binary, returns the
original receipt. A changed typed value under the same `request_id` is
`409 request_id_conflict`. Reusing that `request_id` on the keyed current-run
route is also `409 request_id_conflict`, because that request names no run.
Once the key is retained, the receipt is returned before the run gate, so a
retry after the run continues as new still returns it.

Restart with the switch off to roll back. Stored signals are already binary,
so no data changes, and a binary retry under the same `request_id` returns
the original receipt.

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_selected_run_signal_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. Like the keyed member, it is not part of
`worker_protocol.server_capabilities` and does not change the worker
capabilities digest.

Version 1 covers only the selected-run route above, and it never widens.
`avro_json_signal_input_v1` does not cover this route, and this member does
not cover the keyed current-run route. A client that wants either route checks
that route's own member.

The rollout and authority rules of the keyed member apply unchanged. An
instance without the switch refuses with `422 unsupported_payload_codec` and
writes nothing, so the client can resend as binary Avro under the same
`request_id`. Discovery grants no authority.

## Signal-with-start admission

`DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED` is a separate Native startup
setting. It defaults off and accepts the same values as the other signal
switches. Explicit `true` or `1` admits Avro JSON in one body member of one
route: `signal_input` on
`POST /api/workflows/{workflow_id}/signal-with-start/{signal_name}`. Native
refuses invalid values at startup. The three signal switches are independent:
none of them admits Avro JSON on another switch's route.

### Which payloads version 1 admits

A signal-with-start request carries two payloads: the start `input` and the
signal's `signal_input`. Version 1 admits Avro JSON in `signal_input` only.
This is the payload that the reviewed keyed-signal boundary covers. Start
input has no reviewed Avro JSON boundary yet. The start route itself refuses
the codec. Its retry rules also differ (see below).

The start `input`, `memo` and every other start field keep the ordinary
parser. An Avro JSON start `input` is refused with `422`, whether or not
`signal_input` is Avro JSON, and nothing starts. On this route the refusal is
`reason: validation_failed` with an `unsupported_payload_codec` message. A later version can admit start input only under a new
member.

When enabled, the route accepts this body:

```json
{
  "request_id": "order-42-created",
  "workflow_type": "orders.entity",
  "task_queue": "orders",
  "input": {"codec": "avro", "blob": "…"},
  "signal_input": {"codec": "avro-json", "value": {"value": {"durable_workflow.protocol.ArrayValue": {"items": []}}}}
}
```

- The caller must authenticate as an operator or admin through the existing
  route guard. The `none` auth driver gets `403 avro_json_requires_identity`
  before any conversion.
- `request_id` is required when `signal_input` is Avro JSON. It stays
  optional for binary intakes.
- `signal_input` must be exactly `codec` and `value`. The datum is checked
  against the fixed Value schema and the depth, count and byte limits.
- Conversion completes before the intake transaction. A refusal therefore
  starts no run, reserves no workflow or run ID, and writes no receipt,
  command, signal or history row.
- The response is the ordinary signal-with-start response, with both
  receipts. It contains no payload.

### Idempotency across start and signal

The existing intake key decides retries, unchanged. It binds the signal name,
the typed signal arguments and the workflow type. The intent digest also
names the signal-with-start operation.

- A retry with equal typed signal arguments returns the original pair of
  start and signal receipts, with `retained: true` and the original status
  code. The arguments can be Avro JSON in another member order or binary.
  The retry starts nothing, before any run gate.
- A retry with a changed typed signal value is
  `409 request_id_conflict` with `conflict: ["arguments"]`. This includes a
  changed numeric branch, double bits or Unicode code points. A changed
  signal name or workflow type is also `409 request_id_conflict`.
- The start half is not part of the key. This is the existing
  signal-with-start rule for binary intakes. A retry with a different start
  `input`, `task_queue`, timeouts or policies returns the original receipts,
  unchanged. A client that needs a different start must use a new
  `request_id`.
- A plain signal's key is never an intake's key, and the reverse also holds.
  Reusing the `request_id` on the keyed signal route is
  `409 request_id_conflict`.

#### Why the start half stays outside the key

Server #1598 reviewed whether the key should also bind the start input. It
should not, for plain intakes, in either encoding:

- **It is the binary rule.** The signal-with-start route (Server #1133) keys
  plain intakes on the signal name, the typed signal arguments and the
  workflow type. `request_id` is the signal's command key (Server #934). The
  start is the condition for admitting that signal, not a second keyed
  command.
- **It is the embedded rule.** Embedded `WorkflowStub::signalWithStart`
  compares a plain retained intake by its signal intent only. It uses its
  atomic digest, which includes the start arguments and options, only for
  protected intakes. Native matches both cases: a protected intake also binds
  the start frame by its bytes.
- **It is what the SDKs document.** The PHP, Python and Rust clients each say
  that a retry with the same key, signal name, arguments and workflow type
  returns the original receipt. Each generates the key once per call, so its
  own retries resend the same start half. The Go SDK has no signal-with-start
  client.
- **The start half often does not apply.** Under `use-existing`, the
  default, an open run ignores the start input and records
  `returned_existing_active`. A retry is also answered before any run gate,
  so a key that also bound the start input would decide nothing that the
  original admission used.
- **Retained digests stay valid.** Binding the start input now would change
  the digest of every intake admitted before the change. Their binary retries
  would then conflict. Existing identities are never reinterpreted.

The answer shows when a retry's start half was not applied. It carries
`retained: true` with the original `start_command_id` and `start_outcome`,
and the run keeps the start input of the first request. Because the start
half is outside the key, the digest is the same in both encodings: an Avro
JSON intake and a binary intake with equal typed signal arguments record the
same intent digest, whatever their start inputs.

Restart with the switch off to roll back. Stored signals and start inputs are
already binary, so no data changes. A binary retry with the same typed signal
arguments under the same `request_id` returns the original receipts.

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_signal_with_start_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. Like the other signal members, it is not
part of `worker_protocol.server_capabilities`. It does not change the worker
capabilities digest.

Version 1 covers only `signal_input` on the signal-with-start route, and it
never widens. It does not cover the start `input`. It does not cover the
keyed or selected-run signal routes. Their members do not cover this route.

The rollout and authority rules of the keyed member apply unchanged. An
instance without the switch refuses with the same `422`
`unsupported_payload_codec` validation failure and starts nothing. The client can then resend `signal_input` as binary Avro
under the same `request_id`. Discovery grants no authority.

## Update admission

`DW_AVRO_JSON_UPDATE_INPUT_ENABLED` is a separate Native startup setting. It
defaults off and accepts the same values as the signal switches. Native
refuses invalid values at startup. Explicit `true` or `1` admits Avro JSON in
one body member, `input`, on both update routes:

- `POST /api/workflows/{workflow_id}/update/{update_name}`
- `POST /api/workflows/{workflow_id}/runs/{run_id}/update/{update_name}`

One switch covers both routes because they are one command with one intent
rule: the selected run is part of the typed intent, as it is for binary
input. No signal switch admits an update route, and this switch admits no
signal route. Native has no update-with-start route, so there is nothing
else to cover.

When enabled, the routes accept this body:

```json
{
  "request_id": "order-42-approve",
  "wait_for": "accepted",
  "input": {"codec": "avro-json", "value": {"value": {"durable_workflow.protocol.ArrayValue": {"items": []}}}}
}
```

### Ordering and refusals

The keyed signal boundary applies unchanged:

- The caller must authenticate as an operator or admin through the existing
  route guard. The `none` auth driver gets `403 avro_json_requires_identity`
  before any conversion.
- `request_id` is required when `input` is Avro JSON
  (`422`, "Avro JSON updates require a request ID."). It stays optional for
  binary updates.
- `input` must occur once and must be exactly `codec` and `value`. A
  repeated `input` member is `422 invalid_avro_json_request`. The datum is
  read with duplicate names visible and checked against the fixed Value
  schema and the depth, count and byte limits. A duplicate map key, a wrong
  numeric branch or an extra envelope member is a `422` refusal.
- Conversion completes before the update transaction. A refusal therefore
  writes no command, update, intent, validation task or history row.
- After conversion, the ordinary update path runs on the binary envelope:
  the update contract check, validators, the run gate
  (`409 historical_run_command_rejected` for a non-current `{run_id}`) and
  `wait_for`.
- The response is the ordinary update response. It never echoes the
  supplied datum. A completed update's `result_envelope` stays binary Avro.

### Request digests

The existing typed intent decides retries, unchanged. It binds the update
name, the target and the decoded argument Values, so it is the same in both
encodings. An Avro JSON update and a binary update with equal typed
arguments on the same route record the same intent digest.

- A retry with equal typed arguments returns the original receipt with
  `retained: true`: the same `update_id`, `command_id` and run. The
  arguments can be Avro JSON in another member order or binary, and the
  first request can be either encoding. The first request's bytes stay
  stored.
- A retry with a changed typed value is `409 request_id_conflict`. This
  includes a changed numeric branch, double bits or Unicode code points.
- A current-run key reused on the selected-run route, or the reverse, is
  `409 request_id_conflict`, because the target is part of the intent.

Stored update arguments, history and export carry only the binary envelope,
in the caller's map order. Update-validation tasks deliver those stored arguments to
validators. A worker that registered for Avro JSON workflow-task responses
receives them as Avro JSON, as before.

### Default off

Restart with the switch off to roll back. Stored updates are already binary,
so no data changes. A binary retry with the same typed arguments under the
same `request_id` returns the original receipt, and Avro JSON is refused
again with the ordinary parser's `422` validation failure
(`unsupported_payload_codec`).

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_update_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. It is not part of
`worker_protocol.server_capabilities` and does not change the worker
capabilities digest.

Version 1 covers `input` on the two update routes above, and it never
widens. The rollout and authority rules of the keyed signal member apply
unchanged. An instance without the switch refuses with the `422` validation
failure and writes nothing, so the client can resend as binary Avro under the
same `request_id`. Discovery grants no authority.

## Message-stream append admission

`DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED` is a separate Native startup
setting. It defaults off and accepts the same values as the other Avro JSON
switches. Native refuses invalid values at startup. Explicit `true` or `1`
admits Avro JSON in one body member, `input`, of one route:
`POST /api/workflows/{workflow_id}/message-streams/{stream_name}/messages`.
No other switch admits this route, and this switch admits no other route.

When enabled, the route accepts this body:

```json
{
  "message_id": "order-42-line-1",
  "input": {"codec": "avro-json", "value": {"value": {"durable_workflow.protocol.MapValue": {"entries": {}}}}}
}
```

### Ordering and refusals

- The caller must authenticate as an operator or admin through the existing
  route guard. The `none` auth driver gets `403 avro_json_requires_identity`
  before any conversion.
- No `request_id` is required. The append is keyed by its `message_id`,
  which the ordinary append rules require, as they do for binary input.
- `input` must occur once and must be exactly `codec` and `value`. A
  repeated `input` member is `422 invalid_avro_json_request`. The datum is
  read with duplicate names visible and checked against the fixed Value
  schema and the depth, count and byte limits. A duplicate map key, a wrong
  numeric branch or an extra envelope member is a `422` refusal.
- These refusals happen before the route runs. They write nothing: no item,
  no delivery and not the stream's `malformed_count`, which the ordinary path
  raises for a refused binary append.
- After conversion, the ordinary append path runs on the binary envelope:
  the append rules, the run gate, the stream lock, the identity
  check, storage and delivery to the current run as the runtime-reserved
  signal.
- The response is the ordinary append response. It contains no payload.

### Message identity

The stream keeps its byte identity, unchanged: `message_id` plus
`payload_hash`, the SHA-256 of `codec`, a zero byte and `blob`. Conversion
happens first, so the hash covers the converted binary, whose maps keep the
member order ([map order](#map-order)):

- Avro JSON and binary with the same map order are one message. A retry
  answers `200` with `duplicate: true` and the original position, and
  nothing is delivered again.
- The same map in another order, such as published PHP 2.11.8's reversed
  frame or Avro JSON with its members reversed, has different bytes. Under
  the same `message_id` it is `409 message_identity_conflict`, in either
  direction and either encoding. The first position, payload and delivery
  stay bound.

Up to Native 3.56.0, Avro JSON in either member order was one message with
the UTF-8 key-ordered binary. Since #1794 an Avro JSON retry matches only in
the first send's member order, as a binary retry always did.

This is the rule Security approved for exact-envelope surfaces in #1598.
Cross-encoding equality with arbitrary historical binary bytes would need a
separate compatibility decision. Existing hashes are never recomputed.

Stored items, the delivered signal, history and export carry only the
binary envelope.

### Default off

Restart with the switch off to roll back. Stored items are already binary,
so no data changes. A binary retry in the same map order under the same
`message_id` is still a duplicate, and Avro JSON is refused again with the ordinary parser's
`422` (`unsupported_payload_codec`), which records a malformed input as it
does today.

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_message_stream_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. It is not part of
`worker_protocol.server_capabilities` and does not change the worker
capabilities digest.

Version 1 covers `input` on the append route only, and it never widens. It
does not cover the run-scoped durable stream route,
`POST /api/workflows/{workflow_id}/runs/{run_id}/streams/{stream_name}/items`,
whose items carry their own `payload` and `payload_codec` fields rather
than a workflow payload envelope. An instance without the
switch refuses with `422` and stores nothing, so the client can resend as
binary Avro under the same `message_id`. Discovery grants no authority.

## Activity-worker input admission

`DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED` is a separate Native startup
setting. It defaults off and accepts the same values as the signal switches.
Native refuses invalid values at startup. Explicit `true` or `1` admits Avro
JSON in one payload member of each activity-worker write route:

| Route | Member |
| --- | --- |
| `POST /api/worker/activity-tasks/{task_id}/complete` | `result` |
| `POST /api/worker/activity-tasks/{task_id}/fail` | `failure.details` |
| `POST /api/worker/activity-tasks/{task_id}/heartbeat` | `details` |

These are the payloads an activity-only worker writes. No other member of these
routes, and no other route, is admitted. In particular the activity
continuation route (`…/continuation/complete`) carries workflow commands as
well as the activity result. It belongs to the
[workflow-worker input admission](#workflow-worker-input-admission). The
signal switches do not admit these routes, and this switch does not admit
theirs.

When enabled, a completion looks like this:

```json
{
  "activity_attempt_id": "01J…",
  "lease_owner": "worker-1",
  "result": {"codec": "avro-json", "value": {"value": {"durable_workflow.protocol.StringValue": {"string": "done"}}}}
}
```

### Ordering and refusals

- The worker-plane guard runs first: authentication, the worker role, the
  protocol version header and the namespace. The `none` auth driver gets
  `403 avro_json_requires_identity` before any conversion.
- The envelope must be exactly `codec` and `value`. Every member on the path
  to it (`result`; `failure` and `details`; `details`) must occur once in the
  request, so the value converted is the one every JSON reader would see. A
  repeated member is `422 invalid_avro_json_request`.
- The datum is checked against the fixed Value schema and the existing depth
  (64 levels), count (16,384 Values) and byte limits. A non-Value datum is a
  `422` validation failure naming the member. A binary form larger than
  `DW_MAX_PAYLOAD_BYTES` is `413 avro_json_payload_too_large`. Codec
  unavailability is `503 avro_json_codec_unavailable`.
- Conversion completes before the handler runs. Every refusal above happens
  before the attempt is read, so it records no outcome, heartbeat, history
  event or failure row, and the lease is unchanged.

After conversion the member is `{"codec":"avro","blob":"…"}`, the padded
single-object binary in the member order, and the request follows the
binary path unchanged: the attempt fence, the completion structural limit,
the failure-cause rules and the retry policy. A completion result is stored
in `activity_executions.result` byte for byte as the binary worker's. A
failure's details are stored inside the failure record as the same blob, with
`details_payload_codec: "avro"`. Heartbeat `details` are progress metadata.
The binary envelope is recorded in the heartbeat history event exactly as a
binary worker's envelope would be. A JSON-only worker can also send plain JSON
heartbeat details, which were never a binary payload.

### Default off

With the switch off, each of the three members refuses an `avro-json`
envelope with `422` and writes nothing: `unsupported_payload_codec` on
`complete` and `heartbeat`, and a validation failure whose message starts
with `unsupported_payload_codec` on `fail`. Before this setting existed,
heartbeat `details` were recorded as given. A details object whose `codec`
member is `"avro-json"` is now refused instead, so a worker that reaches an
instance without the switch learns that its envelope was not admitted.

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_activity_worker_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent and
nothing else in discovery changes. Like the signal members, it is not part of
`worker_protocol.server_capabilities` and does not change worker registration
replies or the worker capabilities digest. Version 1 covers exactly the three
members above and never widens.

The rollout and authority rules of the signal members apply unchanged. An
instance without the switch refuses with `422` and writes nothing, so the
worker can resend the same outcome as binary Avro under the same attempt.
Discovery grants no authority: the attempt fence decides which worker may
write.

Restart with the switch off to roll back. Stored results, failures and
heartbeats are already binary, so no data changes. A binary retry of an
admitted completion finds the attempt already closed, exactly as a binary
retry of a binary completion does.

## Workflow-worker input admission

`DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED` is a separate Native startup
setting. It defaults off and accepts the same values as the other Avro JSON
switches. Native refuses invalid values at startup. Explicit `true` or `1`
admits Avro JSON in every payload member a workflow worker writes. This is
gate W1 of the [workflow-worker design](avro-json-workflow-workers.md).

| Route | Members |
| --- | --- |
| `POST /api/worker/workflow-tasks/{task_id}/complete` | Each command's payload members, below |
| `POST /api/worker/workflow-tasks/{task_id}/cancellation-scopes/checkpoint` | Each command's payload members, below |
| `POST /api/worker/activity-tasks/{task_id}/continuation/complete` (v1 and v2) | `result`, and each `continuation.commands` payload member |
| `POST /api/worker/query-tasks/{task_id}/complete` | `result_envelope` |

The command members are these:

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

A command's `type` selects its members. A payload-named member of a command
type that has no such member, such as `result` on `start_timer`, is not
admitted and keeps its existing answer. The query completion's `result` is
plain JSON that the caller receives as sent. It was never a binary payload,
so it is not admitted either. A JSON-only worker can already answer a query
that way. `result_envelope` is the query's Avro payload.

These members are not admitted, because they are already plain JSON:

- failure messages and details on `fail_workflow`, `fail_update`, workflow-task
  failure and query failure;
- search attributes;
- workflow stream items;
- local-activity attempt reports.

The activity-worker switch does not admit any of these routes, and this
switch does not admit the activity-worker routes. The continuation `result`
is admitted here, with the commands it travels with.

### Ordering and refusals

The rules of the activity-worker admission apply unchanged:

- The worker-plane guard runs first. The `none` auth driver gets
  `403 avro_json_requires_identity` before any conversion.
- The envelope must be exactly `codec` and `value`. Every member on the path to
  an envelope must occur once in the request:
  - `commands`;
  - the command's `type` and the payload member;
  - `continuation`, then its `commands`;
  - `result` or `result_envelope`.

  A repeated member is `422 invalid_avro_json_request`. Repeated members that
  hold no Avro JSON keep the ordinary parser's answer.
- The datum is checked against the fixed Value schema and the existing depth
  (64 levels), count (16,384 Values) and byte limits. A non-Value datum is a
  `422` validation failure naming the member, for example
  `commands.2.arguments` or `continuation.commands.0.result`. A binary form
  larger than `DW_MAX_PAYLOAD_BYTES` is `413 avro_json_payload_too_large`.
  Codec unavailability is `503 avro_json_codec_unavailable`.
- Every envelope of a request is converted before the handler runs. The
  first refusal ends the request. It happens before the task is read, so it
  records nothing and the lease is unchanged.

After conversion each member is `{"codec":"avro","blob":"…"}`, the padded
single-object binary in the member order. The request then follows the
binary path unchanged: the command normalizer, the payload checks, the
completion budget and the continuation prefix proof. Stored payloads, history,
export and replay are byte for byte what a binary worker stores when it
writes its maps in the same order. A side-effect or local-activity result
written as Avro JSON therefore replays in the order the workflow first saw.

A command that the binary path refuses is refused the same way after
conversion. For example, Native does not serve a `start_service_operation`
command with `labels` yet, so it answers `rust_capability_not_implemented` in
either encoding.

### Request digests

Every request digest is computed over the converted body. That includes the
continuation receipt's `request_hash`. Conversion is deterministic, so an
exact Avro JSON resend matches its first send. A resend that carries the
same bytes also matches, in either encoding: Avro JSON whose members are in
the binary's map order. A resend whose values differ is a different request
and gets `409 conflicting_completion`. So does a resend whose map order
differs, in either encoding, as any changed body does.

### Default off

With the switch off, every admitted member refuses an `avro-json` envelope with
`422` and writes nothing:

- a command member answers `validation_failed`, with a message under
  `commands.{index}.{member}.codec` that starts with
  `unsupported_payload_codec`;
- the continuation `result` and the query `result_envelope` answer
  `unsupported_payload_codec`.

The worker can resend the same outcome as binary under the same lease.

### Discovery

With the switch on and authentication enforced, `GET /api/cluster/info`
publishes this member under `capabilities`:

```json
{
  "avro_json_workflow_worker_input_v1": {
    "supported": true,
    "version": 1
  }
}
```

With the switch off, or with the `none` auth driver, the member is absent.
Like the other ingress members, it is not part of
`worker_protocol.server_capabilities` and does not change registration
replies or the worker capabilities digest. Version 1 covers exactly the
members above and never widens. A new payload member needs version 2.

Discovery grants no authority: the lease or attempt fence decides which
worker may write. Restart with the switch off to roll back. Stored payloads
are already binary, so no data changes.
