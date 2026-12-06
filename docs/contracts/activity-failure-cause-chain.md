# Remote activity failure causes

This is a compatibility proposal for [Server #1477](https://github.com/durable-workflow/server/issues/1477).
It extends the existing v1 application failure envelope for reported remote
activity failures. General owns the cross-SDK decision on the field, discovery,
and reader compatibility before producers start writing causes.

## Published behavior

Native 3.40.0 accepted an activity failure reporting `ledger.limit_exceeded`
with an Avro detail of 7. One retry followed a report with `non_retryable=false`.
A second report with `non_retryable=true` produced the terminal failure. The
policy also listed a type supplied only inside the proposed cause list. That
cause had no effect on retry. The terminal exception was identical on the
workflow claim, public history, and portable history export.

```json
{
  "type": "ledger.limit_exceeded",
  "message": "The ledger limit was exceeded",
  "code": 0,
  "non_retryable": true,
  "details": {"codec": "avro", "blob": "wwHioz3/VYAiNwQO"},
  "details_payload_codec": "avro"
}
```

Both reports supplied a two-entry `failure.causes` field as a legacy control.
Native accepted the reports. Its retry and terminal exception projections
omitted the list, and discovery had no cause capability. The failure endpoint
returned the ordinary receipt, including `outcome=failed` and `recorded=true`.
The control used published [Native 3.40.0](https://github.com/durable-workflow/server/releases/tag/3.40.0),
linux/amd64 manifest `sha256:f940a612d3773888dd183982191cc71a2e9e8944bc7609a70ad6d7b8144403ce`.
The existing [twelve-direction installed matrix](https://github.com/durable-workflow/.github/blob/5e11b8f1f5256e031ec5ca0880f285298325f5d4/conformance/failures/pairwise/installed-native-3.35.0.json)
covers the published fields and cross-SDK classification.

## Native path

| Surface | Current behavior and proposal boundary |
| --- | --- |
| Remote report | `POST /api/worker/activity-tasks/{task_id}/fail` validates the v1 failure object, normalizes selected fields and Avro-encodes the exception. The store applies task/attempt/lease fencing and computes retry from the top-level class, type, flag, and existing activity policy. It also stores the raw report in a private completion receipt. Validate the extension before retention and carry only the admitted list in relevant receipts and exception projections. Preserve existing fencing and stale-report behavior. [Intake](../../rust/src/runtime/http.rs) · [Normalization and storage](../../rust/src/runtime/activity_failures.rs) · [Private receipt](../../rust/src/runtime/store.rs) |
| Retained failure | `ActivityRetryScheduled.payload.exception` and `ActivityFailed.payload.exception` contain the exception. Native also embeds a copy in `payload.activity.exception` and stores the terminal activity exception as Avro. Use the event exception as the canonical chain and derive any retained snapshot copy from it. The `workflow_failures` row provides a diagnostic summary. [Activity failure writer](../../rust/src/runtime/activity_failures.rs) · [Failure views](../../rust/src/runtime/failure_describe.rs) |
| Reads and replay | Poll history, fenced history pages and public history share event presentation. The `ActivityFailed` allowlist currently drops unrecognized exception fields. Add only the validated cause list. SDKs must decode it identically from live task history and cold replay. For example, the published Go decoder uses a fixed application failure struct. [History presentation](../../rust/src/runtime/history_presentation.rs) · [History reads](../../rust/src/runtime/store.rs) · [Go v0.9.0 failure decoder](https://github.com/durable-workflow/sdk-go/blob/v0.9.0/worker/internal/failure/application.go) |
| Export and import | Export normalizes the retained event payload. Portable import checks integrity, supported codecs, references and eligibility, then writes the event payload as JSON. Cause bounds and reader eligibility need explicit validation on import. An older reader can preserve raw JSON and still lose its meaning when presenting or replaying the history. Treat the failure-envelope version and portable history compatibility as separate decisions. [Export](../../rust/src/runtime/history_export.rs) · [Import](../../rust/src/runtime/workflow_import.rs) |
| Other failure paths | Workflow-task failure reports handle lease faults and retries. Application `fail_workflow` emits a separate durable event. Child and local activity failures have their own projections. Qualify those paths separately before extending authoring to them. [Workflow-task failure](../../rust/src/runtime/task_failures.rs) · [Application failure command](workflow-failure-command.md) |

## Proposed v1 extension

- A capable producer may send an optional `failure.causes` array. Retained events expose `exception.causes`. Each entry has exactly two string fields, `type` and `message`. Use application-authored portable types and messages. The immediate cause comes first, followed by each cause's cause. Preserve strings and list order exactly. Use absence when the list is empty.
- Bound the array to eight entries and 16,384 encoded bytes. Proposed per-entry limits are 128 UTF-8 bytes for a nonempty type and 2,048 UTF-8 bytes for a nonempty message. Measure the compact JSON array as UTF-8 with literal Unicode and solidus, and the required JSON escapes for quotes, backslashes, and control characters. Producers may emit the longest bounded prefix and stop at the first unrepresentable cause. A capable server rejects malformed or oversized lists before committing the report. It does not coerce or truncate accepted data. Cause records carry type and message only. Apply the existing privacy and payload-protection rules to those messages before authoring.
- Keep the top-level `type`, `message`, `non_retryable` and optional Avro `details` unchanged. SDKs still classify wrapped errors before producing the top-level flag. Server retry classification uses the existing top-level values and exact class/type policy. Nested types and messages are descriptive.
- Advertise `worker_protocol.server_capabilities.activity_failure_cause_chain` on cluster discovery and the matching worker `server_capabilities` responses, with a proposed value of `{"version":1,"max_causes":8,"max_encoded_bytes":16384,"max_type_bytes":128,"max_message_bytes":2048}`. Absent or unsupported discovery makes the producer use the existing v1 report. Preserve the meaning of histories without causes.
- Intake discovery alone is insufficient for a mixed queue. Enable authoring only after a qualified reader capability can protect the first retained cause-bearing event and every subsequent eligible claim or history page, including carried claims and workers already registered. Restore that requirement on import. A live import or offline replay target must demonstrably preserve causes or refuse before execution. An unknown marker in an already-accepted bundle cannot by itself enforce that on deployed readers. Qualify a history-level admission mechanism before emitting or handing off cause-bearing bundles.

## Two-cause conformance

1. Extend the existing `application_failure_with_avro_details` fixture with immediate `ledger.storage_busy` and then `ledger.connection_reset`. Put only the first nested type in the Server retry policy. The outer `ledger.limit_exceeded` report remains retryable and produces one retry. The next report sets the top-level stop flag and produces one terminal failure. Assert the ordered pairs, exact Avro bytes, original outer values and those two attempt outcomes.
2. Compare the retry and terminal events, public history, the applying worker's history and a cold replay using a published receiving SDK distinct from the producer. Export and import using the existing integrity and open-lease gates. Re-export and replay on the qualified target. Assert that cause strings and order, the outer exception, the Avro detail, and all attempt counts match.
3. Include an absent-list legacy control and an early read with an older worker. A legacy producer and an unaware server exchange the existing v1 shape. An older reader receives no cause-bearing task, and a target that cannot preserve the chain refuses live import or replay. Exercise wrong entry shape, count and byte overflow, an unsupported discovery version, and legacy history replay. Use the PHP, Python, Rust and Go pairwise fixture roster to qualify any reader admitted by the final capability.
