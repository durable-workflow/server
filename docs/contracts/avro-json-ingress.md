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

Every other route, including selected-run signals, signal-with-start,
updates, stream appends and worker completions, keeps its existing parser,
which refuses the `avro-json` codec.

Restart with the switch off to roll back. Stored signals are already binary,
so no data changes. A binary retry with the same typed arguments under the
same `request_id` returns the original receipt.

### Discovery

Native 3.53.0 admits the route but does not advertise it. In later releases,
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
Discovery describes the instance that answered. During a rollout or rollback,
another instance can still refuse with `422 unsupported_payload_codec`. That
refusal writes nothing, so the client can resend the same signal as binary
Avro under the same `request_id`. If an earlier Avro JSON attempt was
admitted, the binary retry with the same typed arguments returns its original
receipt.

The member describes a request format only. Discovery does not grant
authority: the signal route still requires an operator or admin credential,
and the namespace and the `request_id` rules above apply unchanged.
