# Remote activity failure causes

This contract covers the optional v1 cause list for reported remote activity
failures and the portable history envelope that carries those causes. General
owns the cross-SDK qualification and the release gate for authoring.
[Server #1477 decision](https://github.com/durable-workflow/server/issues/1477#issuecomment-7459110352)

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
| Remote report | `POST /api/worker/activity-tasks/{task_id}/fail` validates the v1 failure object, normalizes selected fields and Avro-encodes the exception. The store applies task/attempt/lease fencing and computes retry from the top-level class, type, flag, and existing activity policy. It also stores the raw report in a private completion receipt. Validate the extension before retention and carry only the admitted list in relevant receipts and exception projections. Preserve existing fencing and stale-report behavior. [Intake](../../src/runtime/http.rs) · [Normalization and storage](../../src/runtime/activity_failures.rs) · [Private receipt](../../src/runtime/store.rs) |
| Retained failure | `ActivityRetryScheduled.payload.exception` and `ActivityFailed.payload.exception` contain the exception. Native also embeds a copy in `payload.activity.exception` and stores the terminal activity exception as Avro. Use the event exception as the canonical chain and derive any retained snapshot copy from it. The `workflow_failures` row provides a diagnostic summary. [Activity failure writer](../../src/runtime/activity_failures.rs) · [Failure views](../../src/runtime/failure_describe.rs) |
| Reads and replay | Poll history, fenced history pages and public history share event presentation. The `ActivityFailed` allowlist currently drops unrecognized exception fields. Add only the validated cause list. SDKs must decode it identically from live task history and cold replay. For example, the published Go decoder uses a fixed application failure struct. [History presentation](../../src/runtime/history_presentation.rs) · [History reads](../../src/runtime/store.rs) · [Go v0.9.0 failure decoder](https://github.com/durable-workflow/sdk-go/blob/v0.9.0/worker/internal/failure/application.go) |
| Export and import | Export normalizes the retained event payload. Portable import checks integrity, supported codecs, references and eligibility, then writes the event payload as JSON. Cause bounds and reader eligibility need explicit validation on import. An older reader can preserve raw JSON and still lose its meaning when presenting or replaying the history. Treat the failure-envelope version and portable history compatibility as separate decisions. [Export](../../src/runtime/history_export.rs) · [Import](../../src/runtime/workflow_import.rs) |
| Other failure paths | Workflow-task failure reports handle lease faults and retries. Application `fail_workflow` emits a separate durable event. Child and local activity failures have their own projections. Qualify those paths separately before extending authoring to them. [Workflow-task failure](../../src/runtime/task_failures.rs) · [Application failure command](workflow-failure-command.md) |

## v1 failure extension

- A capable producer may send an optional `failure.causes` array. Retained events expose `exception.causes`. Each entry has exactly two string fields, `type` and `message`. Use application-authored portable types and messages. The immediate cause comes first, followed by each cause's cause. Preserve strings and list order exactly. Use absence when the list is empty.
- Bound the array to eight entries and 16,384 encoded bytes. The per-entry limits are 128 UTF-8 bytes for a nonempty type and 2,048 UTF-8 bytes for a nonempty message. Measure the compact JSON array as UTF-8 with literal Unicode and solidus, and the required JSON escapes for quotes, backslashes, and control characters. Producers may emit the longest bounded prefix and stop at the first unrepresentable cause. A capable server rejects malformed or oversized lists before committing the report. It does not coerce or truncate accepted data. Cause records carry type and message only. Apply the existing privacy and payload-protection rules to those messages before authoring.
- Keep the top-level `type`, `message`, `non_retryable` and optional Avro `details` unchanged. SDKs still classify wrapped errors before producing the top-level flag. Server retry classification uses the existing top-level values and exact class/type policy. Nested types and messages are descriptive.
- Advertise `worker_protocol.server_capabilities.activity_failure_cause_chain` on cluster discovery and the matching worker `server_capabilities` responses, with this value `{"version":1,"max_causes":8,"max_encoded_bytes":16384,"max_type_bytes":128,"max_message_bytes":2048}`. Absent or unsupported discovery makes the producer use the existing v1 report. Preserve the meaning of histories without causes.
- Intake discovery alone is insufficient for a mixed queue. Enable authoring only after a qualified reader capability can protect the first retained cause-bearing event and every subsequent eligible claim or history page, including carried claims and workers already registered. Restore that requirement on import. A live import or offline replay target must demonstrably preserve causes or refuse before execution. An unknown marker in an already-accepted bundle cannot by itself enforce that on deployed readers. Qualify a history-level admission mechanism before emitting or handing off cause-bearing bundles.

## Native admission

Native admits the v1 list only on `POST /api/worker/activity-tasks/{task_id}/fail`
and only when cause admission is enabled. It is off by default. See
[Discovery and rollout](#discovery-and-rollout) for the setting. With admission off, Native keeps
the published behavior above: it accepts the report and ignores the list.

With admission on, Native checks the report in this order before it reads or
writes any durable state for the attempt:

1. The exact request body must not repeat an object member anywhere. Member
   names are compared after unescaping, so `"type"` and `"\u0074ype"` are the
   same member. A parser that keeps the last member cannot change what is
   admitted.
2. The report passes the existing failure validation.
3. `failure.causes` is admitted when it is absent or `null`. Otherwise it must
   be a JSON array of one to eight entries. Each entry has exactly the
   members `type` and `message`. Both are JSON strings that are not empty or
   only whitespace, using the whitespace set the top-level `message` uses. They
   are at most 128 and 2,048 UTF-8 bytes. A U+0000 in them becomes the two
   characters `\0` before these checks, as anywhere in a failure report. An empty
   list is refused, not dropped. The list's compact JSON encoding must be at
   most 16,384 bytes. Native measures the decoded strings re-encoded with
   literal non-ASCII text and solidus and only the escapes JSON requires, so
   equivalent escapes in the report give the same value and size. Apart from
   U+0000, strings are kept exactly. Native does not trim, truncate or normalize them,
   with one exception: if `\0` makes a type or message longer than its limit, it is
   cut to the limit and ends in ` [truncated]`, so that the report arrives.

A refusal is HTTP 422 with `reason` `invalid_activity_failure_causes`, a
`rule`, and a `path` built from indices and the protocol names `failure`,
`causes`, `type` and `message`. The rules are `duplicate_key`, `not_a_list`,
`empty`, `too_many`, `entry_shape`, `not_a_string`, `blank`,
`type_too_long`, `message_too_long` and `encoded_too_large`. The response has a
fixed message per rule and `recorded: false`. It never repeats cause text or a
caller-supplied member name.

An admitted list then needs its readers. Every live worker registered on the
run's task queue whose `supported_workflow_types` names the run's workflow
type must have registered the flat capability
`activity_failure_cause_chain_reader`, and at least one such worker must be
live. Native reads these registrations from its own records inside the report's
transaction, after the attempt and lease fences. Otherwise the report is
refused with HTTP 409, `reason` `activity_failure_causes_reader_unavailable` and
`recorded: false`. Nothing is written, so the worker may send the same failure
again without the list. The top-level type, flag and retry policy keep their
existing authority in every case.

Design choices made for Native admission
([Server #1477](https://github.com/durable-workflow/server/issues/1477)):

- **Scope.** Only remote activity failure reports carry a v1 list, as agreed
  above. A workflow-task failure report records a task fault with no
  application exception event. `fail_workflow` keeps its published rule of
  preserving the complete structured exception. Neither path admits, validates
  or advertises a cause chain in v1, and neither path's behavior changes.
- **Whitespace and U+0000.** The top-level vocabulary requires a non-blank
  message, so a cause must not be blank either. Cause strings are otherwise
  preserved exactly, including leading or trailing whitespace. U+0000 is refused
  because PostgreSQL `jsonb` and several SDK string types cannot carry it.
- **Repeated members.** With admission on, Native refuses a repeated member
  anywhere in the report, not only inside `causes`. A member outside the list,
  such as `non_retryable`, can still change how the list is read.

### Retention and readers

An admitted list is stored once, unchanged, at `payload.exception.causes` on the
`ActivityRetryScheduled` or `ActivityFailed` event the report writes. Native
does not copy it into `payload.activity.exception`, the execution's Avro
exception, the `workflow_failures` row, or a standalone host run's terminal
summary. Describe, failure, health and metrics views therefore never show cause
text. Public history and history export show the events as stored. History
presentation keeps `causes` on `ActivityFailed` only when the list satisfies the
v1 rules above. A list that some earlier import copied without validation keeps
its earlier meaning there and is omitted. `ActivityRetryScheduled` is presented
as stored, as before.

A run whose history retains a list at either event reaches only workers whose
current registration declares `activity_failure_cause_chain_reader`. This
applies whether or not cause admission is enabled, so switching admission off
never hands an existing chain to an older reader. The restriction covers:

- workflow-task claims, including carried, sticky and recovered claims, because
  they all pass the same claim eligibility check;
- worker history pages, checked against the lease owner's current registration
  when the page is read. A page that reaches the chain is refused with HTTP 409
  `activity_failure_causes_reader_required`, whenever the lease was taken;
- query tasks, which replay history through the query cutoff;
- update validation tasks and update admission, which replay the run.

A worker without the capability does not see such a run. Its claims and polls
behave as if no task were available. A registered reader can always continue
the run. Histories without a retained list keep their existing readers and
meaning.

### Native export and import

`GET /api/workflows/{workflow_id}/runs/{run_id}/history/export` returns the
portable history envelope only when the request names its schema and revision
together:
`?schema=durable-workflow.portable.history-export&schema_version=1`. The
`replay_body` is the run's ordinary bundle, revision 3 for a run that records
logical turns and revision 2 otherwise, without `schema`, `schema_version` and
`integrity`. The envelope's integrity block uses the configured export signing
key, as a bundle's does. Native serves the envelope for any run, whether or not
cause admission is on, so a run retained while admission was on can still leave
intact.

A request without `schema`, or with the bundle schema
`durable-workflow.v2.history-export`, keeps its published meaning for a run
without a retained list. For a run whose `ActivityRetryScheduled` or
`ActivityFailed` event retains one, it is refused with HTTP 409
`history_export_portable_envelope_required`. Native does not strip the list,
and the refusal carries no cause text. The envelope schema without revision 1
is refused with HTTP 422 `history_export_schema_version_unsupported`, and any
other `schema` with HTTP 422 `history_export_schema_unsupported`.

`POST /api/workflows/import/history` accepts the envelope, as the whole body or
under `bundle`, only when cause admission is on. With admission off it is an
unknown schema and is refused before any write, as before. With admission on,
Native first checks the envelope itself and refuses with HTTP 422
`invalid_portable_history_envelope` and one of these `rule` values:

- `duplicate_member`: the request repeats an object member anywhere.
- `envelope_members`: the envelope does not have exactly `schema`,
  `schema_version`, `replay_body` and `integrity`.
- `schema_version`: the revision is not the JSON integer `1`.
- `integrity`: the integrity block is not an object.
- `replay_body`: the body is not a non-empty object, or carries `schema`,
  `schema_version` or `integrity`.

The import then verifies the integrity block over the outer envelope without
`integrity`, including a required or configured signature, and runs the
portable import checks on the replay body. A list at the `exception` of an
`ActivityRetryScheduled` or `ActivityFailed` event must satisfy the v1 rules
above. Otherwise the import is refused with `failure_causes.invalid`, naming the
path and rule. A list anywhere else is refused with `failure_causes.unexpected`.
A bundle that is not framed by the envelope still refuses any list with
`failure_causes.unsupported`, as does the embedded v2 importer. An imported list
is stored exactly as exported, and the reader restrictions above apply to the
imported run from its first claim. The import does not need a live reader,
because a run that retains a list is never handed to any other worker.

### Discovery and rollout

`DW_ACTIVITY_FAILURE_CAUSES_ENABLED` turns cause admission on. It is off by
default and accepts `true`, `false`, `1` or `0`. Any other value refuses
startup. While it is on, and only then, Native advertises the agreed descriptor
in `GET /api/cluster/info` under `worker_protocol.server_capabilities` and in
every worker registration response under `server_capabilities`:

```json
"activity_failure_cause_chain": {"version": 1, "max_causes": 8, "max_encoded_bytes": 16384, "max_type_bytes": 128, "max_message_bytes": 2048}
```

A producer sends `failure.causes` only when the member is present, is an
object with `version` 1, and its bounds allow the list. An absent member, an
unknown version or a malformed descriptor means: send no list. The producer
handles HTTP 422 `invalid_activity_failure_causes` as a bug in its own
encoding, and HTTP 409 `activity_failure_causes_reader_unavailable` by sending
the same failure again without the list. Neither response records the
failure. Workflow workers that can read a retained list register the flat
capability `activity_failure_cause_chain_reader`.

Roll out in this order:

1. Deploy readers and register `activity_failure_cause_chain_reader` on every
   workflow worker of the queue.
2. Turn admission on.
3. Release producers that send a list.

A queue that still has a non-reader refuses the list until that worker leaves
or re-registers. Turning admission off stops new lists but keeps retained ones
and their reader restriction. The control-plane `capabilities` set does not
carry this member, and describe, health and metrics views do not report cause
text.

## Two-cause conformance

1. Extend the existing `application_failure_with_avro_details` fixture with immediate `ledger.storage_busy` and then `ledger.connection_reset`. Put only the first nested type in the Server retry policy. The outer `ledger.limit_exceeded` report remains retryable and produces one retry. The next report sets the top-level stop flag and produces one terminal failure. Assert the ordered pairs, exact Avro bytes, original outer values and those two attempt outcomes.
2. Compare the retry and terminal events, public history, the applying worker's history and a cold replay using a published receiving SDK distinct from the producer. Export and import using the existing integrity and open-lease gates. Re-export and replay on the qualified target. Assert that cause strings and order, the outer exception, the Avro detail, and all attempt counts match.
3. Include an absent-list legacy control and an early read with an older worker. A legacy producer and an unaware server exchange the existing v1 shape. An older reader receives no cause-bearing task, and a target that cannot preserve the chain refuses live import or replay. Exercise wrong entry shape, count and byte overflow, an unsupported discovery version, and legacy history replay. Use the Go, PHP, Python, Rust and TypeScript pairwise fixture roster to qualify any reader admitted by the final capability.

## Published history revision controls

The compatibility probe captured complete v2 and v3 histories from published
Native 3.40.0. Each prospective copy changes only `schema_version` to the test
value 4 and recomputes the integrity checksum. The payloads and turn data remain
identical. The v2 baseline has SHA-256
`ec6ec2eedc6758967ade7eb47c5b6362458f21916c283c620155ad202308badd`.
The v3 baseline has SHA-256
`29966b3ea09e750e092b145add556c715774899af745679694221fe2a4f4ba49`.
Revision 4 was a flat-format probe. The selected envelope uses its own schema at revision 1.

| Installed path | Original control | Prospective revision |
| --- | --- | --- |
| PHP Workflow 2.49.0 history reconstruction and integrity verifier | Accept v2 | Reject for the unsupported revision |
| PHP SDK 3.47.0 export client with an explicit v2 request | Accepts the v2 response | Rejects the response revision mismatch |
| PHP SDK 3.47.0 export client with its default request | Returns the v2 response | Returns the response body with revision 4. The Workflow reader still rejects that body. |
| Python 2.40.0 integrity verifier | Accepts v2 and v3 | Rejects both prospective copies with `bundle.schema_version_unsupported` |
| Python 2.40.0 public `Replayer.replay` | Replays v2. Refuses the v3 bundle as tracked history. | Replays both prospective copies to completion. The v3-derived copy bypasses the exact revision-3 dispatch check. |
| Rust 5.9.0 `WorkflowHistory::from_export` | Replays v2. Refuses v3 because it contains logical turns. | Replays the v2-derived copy to completion. Refuses the v3-derived copy because it still contains logical turns. |
| Rust 5.9.0 `WorkflowHistory::from_tracked_export` | Replays v3 | Rejects both prospective copies because tracked replay requires revision 3 |
| PHP Workflow 2.49.0 embedded importer and Native 3.40.0 embedded-v2 importer | The embedded v2 control passes a dry run | Both refuse before writing with `bundle.schema_version_unsupported` |
| Native 3.40.0 portable history importer | The v3 control passes a dry run | Refuses before writing with `bundle.schema_version_unsupported` |

## Portable history envelope

A cause-bearing export uses the schema `durable-workflow.portable.history-export`
and integer `schema_version` 1. The top-level object has four fields.

| Field | Value |
| --- | --- |
| `schema` | `durable-workflow.portable.history-export` |
| `schema_version` | `1` |
| `replay_body` | The complete replay body, including event lists, workflow metadata, payloads, and any turn projection. The outer envelope supplies the schema, revision, and integrity framing. |
| `integrity` | The established `json-recursive-ksort-v1` canonicalization and SHA-256 checksum over the outer object with the `integrity` field excluded. This covers the schema, revision, and complete body, including ordered arrays and the full cause strings. Existing integrity requirements for the transfer apply to this same canonical document. |

An adapter passes the intact outer envelope to a compatible reader. Validate
the schema, revision, body, and integrity before invoking workflow code or
admitting an import. Legacy `events`, `history_events`, and `history` belong
inside `replay_body`. A format boundary depends on adapters preserving this
shape. The ordinary Native v2 and v3 formats remain available for histories
without causes. The live reader and import admission checks still gate authoring.
[Envelope decision](https://github.com/durable-workflow/server/issues/1477#issuecomment-7459110352)

## Exact envelope controls

The exact revision 1 controls reuse the pinned v2 and v3 replay data. The outer
envelope replaces the legacy framing and takes ownership of the integrity
check. The v2-derived control has SHA-256
`a41cfbff41aa985e4fc04a45cf521894fb79280c3f25fd4ebf32d5c896e08faf`
and the v3-derived control has SHA-256
`79a79c524b90ffbf1774d9d184994cb5b9171ece297b276f6f9193f028c5d8be`.
The reference checksum check accepts both intact envelopes. Changing the
outer schema, the revision, or a result inside the body breaks the checksum.

| Installed control | Result at the exact legacy boundary |
| --- | --- |
| Python 2.40.0 public replayer | Refuses for missing flat events before the workflow is called. The legacy v2 positive control calls the workflow once and yields 7. |
| Rust 5.9.0 public untracked and tracked replay | Both refuse before the workflow is called. The original v2 and v3 controls each call the workflow once through the matching path. |
| PHP Workflow 2.49.0 replay | Rejects the outer schema before reconstructing a run. The original v2 bundle reconstructs. |
| PHP SDK 3.47.0 export transport | The default fetch and an explicitly requested legacy revision 1 can return the exact envelope. A v2 request rejects the revision mismatch. PHP Workflow's replay entry point independently rejects the outer schema. |
| PHP Workflow 2.49.0 embedded import and Native 3.40.0 embedded-v2 and portable import | Reject the intact envelope during admission. The matching legacy inputs pass a dry run. |

The exact-format control qualifies legacy refusal. Compatible-reader replay
and import of cause-bearing histories still require the cross-SDK fixtures and
live admission checks described above.
