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
