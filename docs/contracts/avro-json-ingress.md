# Avro JSON ingress retry contract

Server [#1598](https://github.com/durable-workflow/server/issues/1598) tracks review before this format can be admitted over HTTP. The first ingress qualification covers stream appends, workflow-task completions, keyed signals, and keyed updates.

A selected payload field can carry the exact envelope `{"codec":"avro-json","value":<Value datum>}`. The reader takes the envelope and datum from the original JSON so duplicate fields and exact number spellings are visible. It checks the fixed Value schema and existing depth, count, and byte limits. It then replaces the envelope with `{"codec":"avro","blob":"…"}`, using padded single-object binary and UTF-8 map key order. HTTP integration must preserve the existing authentication and route ownership checks. The full conversion must succeed before payload validation, receipt lookup and durable application. Binary inputs retain their supplied blob strings.

| Route | Identity after conversion | Retry with an equal map encoded in a different order by a binary writer |
| --- | --- | --- |
| Stream append | The existing stream and message ID compare the exact codec and blob. | Conflicts unless the bytes match the first append. The original position and delivery stay bound. |
| Workflow-task completion | The existing claim receipt compares the fully normalized request, including its exact payload strings. | Follows the existing nonmatching-receipt response. The original completion stays recorded once. |
| Keyed plain signal | The existing typed intent includes the signal name, target and decoded argument Values. | Returns the original receipt and keeps its original stored arguments. |
| Keyed plain update | The existing typed intent includes the update name, target and decoded argument Values. | Returns the original receipt and keeps its original stored arguments. |

Equivalent Avro JSON member orders and exact canonical binary interoperate on all four routes. Changing a typed argument, including its numeric branch, double bits or Unicode code points, changes the typed intent. Protected frames and existing external references keep their existing rules.

The storage, history, export and replay paths see binary Avro. The conversion reads no historical payloads and rebuilds no historical receipt digests. Worker response negotiation and its projected byte limits have a separate review gate.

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
signal-with-start and the activity-worker write routes each have their own
switch, described below. Every other route, including updates, stream appends
and workflow-task completions, keeps its existing parser, which refuses the
`avro-json` codec.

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
Avro JSON in another member order or the canonical binary, returns the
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
  code. The arguments can be Avro JSON in another member order or the
  canonical binary. The retry starts nothing, before any run gate.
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
well as the activity result. It belongs to the workflow-worker phase and keeps
its existing parser. The signal switches do not admit these routes, and this
switch does not admit theirs.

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
single-object binary with UTF-8 map key order, and the request follows the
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
