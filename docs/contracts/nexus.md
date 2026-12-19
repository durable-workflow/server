# Nexus Contract

Namespace operators can browse the catalog and original durable calls through
the [service catalog read contract](service-catalog-reads.md).

Nexus is the durable cross-namespace call surface: a workflow in namespace
A invokes a service or workflow registered in namespace B and gets the
same durability, retry, and observability semantics as a normal activity
call, while namespace security boundaries are still enforced server-side.

This contract names the wire surface and the durable-record shape every
SDK must target to implement Nexus calls and Nexus services. It does not
introduce a new primitive — it is the parity-named view of the existing
cross-namespace service catalog and service-call lifecycle. Where this
contract uses a name from the underlying service-execution contract, the
underlying contract remains authoritative for shape evolution.

## Native Server status

**Shipped** (Server #1746). The native Server runs the whole Nexus surface:
service calls written in workflow code, the client service-call routes and
the caller history. Its `GET /api/cluster/info` reports `capabilities.nexus:
true` and publishes `nexus_contract`, and its worker protocol lists
`start_service_operation` in
`worker_protocol.server_capabilities.supported_workflow_task_commands`, with
`nexus_cooperative_cancellation: true` and
`nexus_cooperative_cancellation_binding_kinds: ["workflow_run"]`. The parts
also keep their own capability names:

| Capability | Surface |
|---|---|
| `service_catalog` | Endpoint, service and operation registration and catalog reads. |
| `service_execution` | Client execute, describe and cancel of a service call, with admission, idempotent replay and deadline expiry. The workflow-bound handler kinds run in the target namespace: `start_workflow` starts the bound run, with the request's `labels`, `memo`, `search_attributes` and `duplicate_start_policy`; `signal_workflow` completes when its signal is accepted; `update_workflow` closes with the update's result or failure (a sync call waits up to `wait_timeout_seconds` for it); and `query_workflow` completes with the query's answer. A binding without an instance takes the request's `target_workflow_instance_id`. A missing or closed target fails the call with a typed failure, such as `instance_not_found`, `run_not_active` or `unknown_update`. An `activity_execution` call schedules its activity in the target namespace, as a standalone activity on the binding's task queue, with the request's arguments and the binding's retry policy and timeouts. Any activity worker there runs it. The call stays `accepted` while the activity runs. The activity's result completes the call. A failure after its last retry, or a timeout, fails the call with a typed failure: the failure's `exception_type`, else its `exception_class`. A binding that names an already issued activity (an `activity_execution_id` or an owning workflow) is only recorded. An `invocable_http` call whose binding names a carrier the operator configured for the target namespace (`DW_INVOCABLE_CARRIERS_PATH`) is sent its `external-task-input` envelope after admission, with the carrier request id as its idempotency key; the carrier's `external-task-result` envelope completes or fails the call, and a transport failure fails it with a typed `invocable_carrier_*` reason. A sync call waits for that result. Any other `invocable_http` call stays `accepted` with its stamped carrier request id. A cancel of a call whose `cancellation_policy` sets `propagate_to_linked_workflow` first cancels the linked workflow's current run in the target namespace, and records the result on the call as `metadata.linked_cancel`. An open `start_workflow` call follows its target's continue-as-new to the successor run, which then closes it. |
| `nexus_caller_history` | `GET /api/workflows/{workflowId}/nexus-operations` and its per-run form. |
| `nexus` | The `start_service_operation` workflow task command, for every handler kind. The call is admitted at the target operation's boundary, and the caller receives `ServiceCallStarted` and then `ServiceCallCompleted`, `ServiceCallFailed` or `ServiceCallCancelled` at the command's sequence. A signal's call, and any call that fails at admission, records its terminal event in the caller's turn instead. A query, and a configured invocable carrier's request, run after the caller's turn commits. An activity's call closes when the activity does, and a carrier's call when its result envelope or typed transport failure arrives. Deadline expiry and an operator's cancel of the call reach the caller. Every command option runs: `service_call_id` reattaches the caller's own call (`service_call_not_found` when there is none), `labels`, `memo`, `search_attributes` and `duplicate_start_policy` are a started workflow's start options, and `request_payload_reference` is the call's input reference. A cooperative cancellation request (`POST /api/workflows/{workflowId}/request-cancellation`) for a caller waiting on a sync call is accepted only when that call started its target as a new run under a policy that allows cancel and propagates it, and the caller's and target's workers can take it; otherwise it answers `409 nexus_cooperative_cancellation_not_supported`, or `503 nexus_cooperative_cancellation_temporarily_unavailable` while no target worker is registered, naming what is unavailable. The caller's delivery at the call (`call_kind: service_operation`, from a claim with the `nexus_cooperative_cancellation` capability) asks the target to cancel under the caller's root request and budget, and answers `cancellation_waiting_for_service_operation` with the claim released until the call closes. While such a request is open, or after it was delivered at a call, the caller's workflow tasks go only to workers that declare `nexus_cooperative_cancellation` (`WorkflowReplayEligibility`). A call cannot be a cancellation-scope, parallel-group or selection member: the command refuses `cancellation_scope_id` with `409 invalid_cancellation_scope_command` and group or selection metadata with `422`. A selection-handle delivery (`call_kind: selection_handle`) whose single-sequence operation is a call is prepared as a delivery at the call, and while it waits, only that handle takes the delivery. |

What Native admits but cannot run fails the authored call at admission with
a typed failure, so workflow code catches it (`ServiceOperationFailed` in
PHP, `NexusOperationFailed` in Python) instead of its completion being
refused:

| `exception_type` | When |
|---|---|
| `invocable_carrier_unavailable` | The operation is an invocable carrier (`invocable_http`) whose binding names no carrier the operator configured in `DW_INVOCABLE_CARRIERS_PATH` for the target namespace. Configured carriers run (see `service_execution`). Native does not publish `invocable_carrier_contract`, which describes the PHP Server's external-executor mappings. |
| `issued_activity_unavailable` | The `activity_execution` binding names an already issued activity (`activity_execution_id`, or an owning workflow), which no lane runs for a workflow caller. |

A request payload stored by reference (`{codec, external_payload}`) is read
in the caller's namespace only. A started workflow or a scheduled activity
holds a copy in the target namespace's external payload storage when the
target's policy keeps a value of that size by reference, and the bytes inline
otherwise. A signal, update, query or invocable carrier takes the bytes
inline; a carrier is never sent a reference. On the client execute path the
`arguments` reference is read in the operation's namespace, and one it cannot
read is refused like any other (`404 external_payload_not_found`). What the
caller's reference cannot be read for, or the handler cannot take, fails the
authored call at admission:

| `exception_type` | When |
|---|---|
| `external_request_payload_not_found` | The caller's namespace holds no such reference, or it expired. A reference registered by another namespace reads the same. |
| `external_request_payload_integrity_mismatch` | The reference's codec, size or SHA-256 does not match its registration or the stored bytes. |
| `external_request_payload_unreadable` | The caller namespace's storage refused the read, or the binding the reference was stored under is unavailable. |
| `external_request_payload_too_large` | A signal, update, query or carrier request above `DW_MAX_PAYLOAD_BYTES`. |
| `external_request_payload_target_storage_unavailable` | A started workflow's or activity's request above `DW_MAX_PAYLOAD_BYTES`, and the target namespace has no enabled external payload storage, or its storage refused the copy. |
| `external_request_payload_target_quota_exceeded` | The copy would exceed the target namespace's external payload quota. |

A transient storage outage refuses the caller's completion with a retryable
`503 external_payload_unavailable` instead, and nothing is recorded.

The slices that built this are in
`docs/design/native-authored-service-calls.md`. The rest of this document
describes the contract the published PHP 2.x Server defined, which native's
`nexus: true` now means.

## Machine-readable contract

The authoritative machine-readable contract is published from
`GET /api/cluster/info` at `nexus_contract`:

- `schema: durable-workflow.v2.nexus.contract`
- `version: 2`
- `result_schema: durable-workflow.v2.nexus-runtime.result`
- `parity_target` — the parity name and the per-pair-integration
  guarantee Nexus replaces.
- `underlying_execution_contract` — the schema string of the contract
  (`durable-workflow.v2.service-execution.contract`) that owns the
  lifecycle / outcome / handler-binding shape.
- `addressing` — the field set callers use to identify a Nexus
  operation, the caller workflow run, and the durable call id.
- `wire_surface` — every HTTP route an SDK must call (registration,
  invocation, describe, cancel, caller-side history index).
- `operation_modes`, `lifecycle_statuses`, `outcomes`,
  `handler_binding_kinds` — re-exports of the underlying
  service-execution contract's enumerations, kept in lock-step.
- `retry_durability` — the durability and retry contract a Nexus call
  inherits from the durable record.
- `namespace_acl_enforcement` — the points where the boundary gate
  enforces target-namespace ACLs.
- `multi_namespace_caller_pattern` — the contract that one Nexus
  service in namespace B serves callers from any A1..An without
  per-caller registration.
- `caller_history_surface` — the per-workflow caller-indexed view of
  outbound Nexus calls.
- `artifact_policy`, `required_matrix`, `required_scenarios`,
  `scenario_evidence_requirements`, and `coverage_gate` — the
  published-artifact conformance cells and pass evidence a host runner
  must exercise before Nexus can count as passing product evidence.
- `host_runner_contract` — on native,
  `scripts/conformance/native-sdk-published-artifacts.sh --scope nexus
  --result-dir <result-dir>`, which writes `nexus-result.json`. It drives the
  service-call surface through the published PHP and Python SDK clients and
  the CLI, and runs authored caller workflows for PHP→PHP, PHP→Python,
  Python→PHP and Python→Python, each invoking its service exactly once across
  a SIGKILL and cold replay of the caller's worker. `retired_runner` names
  the PHP-stack handoff at `scripts/conformance/nexus-published-artifacts.sh`,
  retired in Server #1727, and `native_runners` lists the native runners. If
  a host reaches this handoff but leaves required cells uncovered, the
  handoff records focused `not_covered` findings with `runnerBlocked=false`
  rather than another runner-blocked ledger row.
- `result_gate` and `finding_policy` — the pass requirements and
  root-cause routing for failures, unsupported cells, and coverage gaps.
  The gate rejects `pass` when any required artifact version is missing,
  rolling, or placeholder-like (`latest`, `current`, `head`, `1.x`, and
  similar), when any required artifact source is missing, source-like, or on
  the wrong published channel for the artifact (`durableworkflow/server` image,
  `durable-workflow/cli` release asset, Packagist Workflow/Waterline package,
  or PyPI `durable-workflow` package), when `artifact_source_verification`
  does not prove that each exact source resolved to a downloadable public
  asset, package, or image manifest,
  when pass scenarios omit their advertised scenario-specific evidence,
  when the shared-service tenant invocation cells omit the concrete
  request, response, service-call record, or caller-history evidence used
  to prove that `tenant-a` and `tenant-b` reached the same shared
  `Greeter.greet` endpoint,
  when PHP/Python service-call matrix cells omit caller workflow id/run id,
  caller and service SDK language, operation name, request payload,
  response-or-failure surface, durable service-call id, artifact tuple, or
  published `durable-workflow/sdk` PHP caller-process evidence plus
  Workflow PHP and Python service-worker execution evidence,
  when replay evidence omits call ids, caller-history rows, target
  service logs, restart timing, a single-invocation count, or a
  duplicate-call assertion, when cancellation evidence omits
  caller-history rows, target service logs, cancellation timing, the
  measured propagation duration, documented-window confirmation, or the
  typed cancellation observed by the service,
  when adversarial refusal cells omit request, response, no-dispatch
  evidence, caller-history query evidence, successful caller-history query
  status, or proven caller-history state, when retry-attempt visibility or
  authorization non-disclosure evidence contradicts the Nexus contract, when the
  source-free evidence field is omitted, or when the evidence reports local
  product source checkouts as artifacts under test.
- `sdk_implementation_notes` — the rules SDKs must follow when wiring
  Nexus calls and Nexus services into workflow code.
- `out_of_scope` — the surfaces explicitly outside the Nexus contract.

## Built-in SDK client coverage

The published-artifact runner executes all four PHP/Python client and service
pairs. PHP clients call `Client::startServiceOperation()` from the installed
PHP SDK. Python clients call `Client.execute_nexus_operation()` from the
installed Python SDK. Each invocation retains the actual process ID, installed
version, HTTP request/response, durable service-call ID and caller-indexed row.
The PHP service uses the published Workflow invocable adapter and the Python
service uses its published SDK invocable handler.

`nexus-sdk-client-matrix.json` reports `sdk_client_admission` scope. Caller
reference IDs in these client cells are fixture labels. API reflection reports
the methods available in the installed package. Workflow qualification uses
actual caller workers, run identities, histories and recovery.

The complete suite requires durable terminal service outcomes. It keeps a cell
`not_covered` while the call remains admitted or caller workflow execution is
unproven. Separate direct handler probes exercise payloads and typed errors.
The connected client admission workflow retains both the four-pair matrix and
the complete suite's result, with their respective scopes.

## Why Nexus

The cross-namespace service-call layer
(`docs/architecture/workflow-service-calls-architecture.md` in the
workflow runtime) gives every cross-namespace invocation a durable
record, a lifecycle enum, an outcome enum, and a per-namespace boundary
policy. The Nexus contract is the parity-named view of that layer:

- A workflow author calling another namespace addresses a single triple
  (endpoint / service / operation) and gets back a durable
  service-call id. They do not write per-pair integration code, do not
  manage cross-cluster replication, and do not invent retry semantics.
- A namespace publishing a service registers it once. The same service
  serves callers from any number of caller namespaces; the boundary
  gate evaluates each call against the publishing namespace's policy.
- The wire surface is published in `cluster_info` so every SDK
  implements Nexus against the same contract. SDKs that target the
  Temporal Nexus shape map their Nexus operation onto this triple
  directly.

Nexus is durable cross-namespace calls within a durable-workflow
cluster. It is not a generalized service mesh, not a sidecar fabric,
and not an external-HTTP outbound surface — those belong to other
contracts.

## Addressing

Every Nexus call is addressed by:

| Field | Source | Purpose |
|---|---|---|
| `endpoint_name` | URL path | Logical endpoint within the target namespace. |
| `service_name` | URL path | Service exposed under the endpoint. |
| `operation_name` | URL path | Operation on the service. |
| `caller_namespace` | request body or principal-resolved namespace | Originating caller namespace recorded on the durable call row. |
| `caller_workflow_instance_id` | request body | Originating workflow instance, when the caller is a workflow. |
| `caller_workflow_run_id` | request body | Originating workflow run, when the caller is a workflow. |
| `idempotency_key` | request body | Caller-supplied de-duplication key; same key + same target collapses retries onto one durable row. |
| `service_call_id` | server-generated | Durable id of the call row; returned to the caller in the admission response. |

The target namespace is resolved from the catalog row, never from the
caller. A caller cannot bypass namespace ACLs by addressing a different
target.

## Wire surface

Nexus rides the existing service-catalog routes. SDKs implement Nexus
calls and Nexus services by calling these routes directly:

| Purpose | Route |
|---|---|
| Register a Nexus endpoint | `POST /api/service-endpoints` |
| Register a Nexus service under an endpoint | `POST /api/service-endpoints/{endpoint}/services` |
| Register an operation on a service | `POST /api/service-endpoints/{endpoint}/services/{service}/operations` |
| Invoke a Nexus operation | `POST /api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/execute` |
| Describe a single Nexus call | `GET /api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/service-calls/{serviceCallId}` |
| Cancel a Nexus call | `POST /api/service-endpoints/{endpoint}/services/{service}/operations/{operation}/service-calls/{serviceCallId}/cancel` |
| List all Nexus calls a workflow has scheduled | `GET /api/workflows/{workflowId}/nexus-operations` |
| List Nexus calls scoped to a single run | `GET /api/workflows/{workflowId}/runs/{runId}/nexus-operations` |

The execute, describe, and cancel surfaces require the operator role.
Catalog mutations require admin. The caller-history surface requires
operator and is read-only.

## Durable record and retry semantics

Workflow task completion derives caller namespace and run/instance identity from
the leased run. A request-bound Core service-operation authorizer supplies the
authenticated worker principal and checks requested target scope through the
server's current authorization policy. Principal command fields are prohibited;
they cannot supply roles, tenant or claims. An existing call or idempotency-key
match must also belong to that caller run and instance and the exact catalog
operation. The server retains current boundary-policy checks on replay.

The server requires the corresponding Core authorizer contract at boot. An
older package is refused with the package-floor upgrade diagnostic, rather than
falling back to a synthetic system principal.

Every accepted Nexus call writes one row in `workflow_service_calls`
keyed by the durable service-call id (a ULID). The row carries:

- the resolved handler binding (`workflow_run`, `workflow_update`,
  `workflow_signal`, `workflow_query`, `activity_execution`, or
  `invocable_carrier_request`) and the linked target reference;
- the operation mode (`sync`, `async`, or
  `sync_with_durable_reference`);
- the lifecycle status (`pending`, `accepted`, `started`, `completed`,
  `failed`, `cancelled`) and the boundary outcome (one of the eleven
  values published in the `outcomes` field);
- the deadline / idempotency / cancellation / retry policies effective
  at admission time, snapped onto the row so they are stable for the
  lifetime of the call;
- the per-attempt service-call retry record, including attempt number,
  observed outcome, failure type, and scheduled backoff before the next
  attempt when retry is allowed;
- the caller principal that admitted the call (subject, method, roles,
  tenant, claims), recorded server-side from the authenticated
  request.

The retry policy follows the activity-style retry contract: maximum
attempts, initial interval, backoff coefficient, maximum interval,
non-retryable failure classes. The recorded retry policy on the row is
authoritative; SDKs do not duplicate retries client-side when the
server has already accepted the call. Handler failures retry according
to that policy, and every attempt is appended to the service-call
metadata so the caller-history and detail routes expose the exact retry
shape. A caller worker that crashes mid-call resumes by replaying its
workflow code with the same idempotency key and recovers the same
durable service-call id.

HTTP admission claims a keyed call's canonical identity before charging rate
or concurrency budgets. A concurrent retry must authorize the winning row and
reuse it without creating another audit row or spending another admission.
An audit writer that rolls back refunds its own reservation; a committed
admission retains its rate charge.

If an HTTP response fails after admission may have committed, the response
includes the original `service_call_id` and `namespace`. An unkeyed request
gets `service_operation_outcome_unknown`, `retryable: false`, and no
`Retry-After`: inspect the existing call before submitting another invocation.
A keyed request encountering backend lock pressure can return
`backend_lock_pressure`, `retryable: true`, and `Retry-After: 1`; retry with
the same key, caller identity and intent. Other post-commit failures remain
non-retryable. These responses do not assert that a handler completed or that
an external business effect occurred.

## Namespace ACL enforcement

The boundary gate (`App\Support\ServiceCallBoundary`) admits or
rejects every call before the handler is dispatched. Enforcement is
server-side and not bypassable by the caller:

- The principal is resolved from the authenticated request, not from
  the request body.
- The caller namespace recorded on the row is the request namespace
  (or the request's explicit `caller_namespace` when the principal is
  authorized to set it). A caller cannot impersonate another namespace
  by sending a forged `caller_namespace`.
- The boundary policy evaluates endpoint-level, service-level, and
  operation-level rules. Forbidden, throttled, concurrency-limited,
  and circuit-open rejections are all distinct outcomes, recorded on
  the row, and reported back to the caller.
- An admission row is written for both accepted and rejected calls,
  so the audit trail is the same shape regardless of outcome.

The audit trail keeps the principal subject and method on every row;
operators querying for a caller's recent activity see the same row
shape regardless of outcome.

## Multi-namespace callers

A Nexus service in namespace B is registered once and is callable from
workflows in any number of caller namespaces A1..An. There is no
per-caller registration step:

- Each call records its own `caller_namespace`, `caller_workflow_run_id`,
  and `caller_principal_subject`.
- The boundary gate evaluates each caller independently against the
  target namespace's policy. A throttled caller does not block other
  callers; a forbidden caller does not block other callers.
- The catalog rows in B describe what is published, not who is allowed
  to call. Allowed callers are derived from the boundary policy at
  admission time.

This is what lets a single Nexus service in B serve fan-in traffic
from a fleet of caller namespaces without explicit routing tables.

## Caller-side observability

Every Nexus call is visible to the caller's workflow through the
caller-history surface:

```text
GET /api/workflows/{workflowId}/nexus-operations
GET /api/workflows/{workflowId}/runs/{runId}/nexus-operations
```

These return every `workflow_service_calls` row whose
`caller_workflow_instance_id` matches, ordered by `accepted_at`
descending. Each row carries the durable service-call id, the resolved
binding, the lifecycle status, the outcome, the linked target
reference, the retry policy, per-attempt retry records, the typed
service error metadata (`service_error_type`,
`caller_observed_error_type`, and `typed_error_message`) when a worker
rejects the operation, the caller principal that admitted it, and the
closure timestamps. Operators
debugging a failed run answer "what cross-namespace calls did this
workflow make and how did each attempt settle?" from this single surface
— without inspecting raw transport logs or the per-target catalog index.

The list is bounded by the `max_nexus_operations_per_caller` limit
(default 200) and accepts a `limit` query parameter that may not exceed
the configured maximum.

## Operation modes

Nexus inherits the three modes published by the underlying
service-execution contract:

- `sync` — the caller blocks until the call reaches a terminal state;
  the durable id is still recorded.
- `async` — the caller receives the durable id at admission and
  observes the terminal outcome later through the call id or the
  caller-history surface.
- `sync_with_durable_reference` — the caller blocks up to the deadline,
  but the durable id is committed early enough that an expired deadline
  leaves the caller with the id.

The contract is symmetric across modes: a sync caller has the same
durable record as an async caller. Sync mode is a delivery preference
on top of the durable record, not an alternative to it.

Workflow-query bindings persist their dispatch before contacting the worker.
`wait_for=accepted` returns that durable call immediately. `wait_for=completed`
waits outside a database transaction for up to `wait_timeout_seconds` (the
configured completion wait by default, at most 60 seconds). Zero performs an
immediate observation. When that wait ends with the query still pending, the
response remains accepted with the original `service_call_id`; inspect that call
or replay the same idempotency key to observe its result. A concurrent replay
shares the existing dispatch. Query failures use the recorded service retry
policy, and every business attempt contacts the worker separately.

The API and PHP queue worker must share their polling cache so SDK workers can
receive queries dispatched by the queue worker. Use Redis for separate hosts.
For SQLite on one host, mount the same directory into both containers and set
`DW_POLLING_CACHE_PATH` to a path inside that shared directory. Private file
caches in separate containers cannot exchange query tasks or their results.

## Original call deadlines

An operation's `deadline_policy` is either null, a positive integer
`timeout_seconds` from 1 through 2147483647, or an RFC3339 `deadline_at`
timestamp with an explicit offset and at most six fractional digits. Absolute
deadlines must fall within UTC years 1970 through 9999. These alternatives
cannot be combined. Unsupported fields, types and invalid calendar dates return
HTTP 422 before a catalog update or new call admission.

At admission, the Server stores the original `accepted_at` and resolved
`call_deadline_at` together. Relative budgets begin at that original acceptance,
and duplicate requests, retries and catalog changes retain it. Both timestamps
are exposed as UTC with six fractional digits, such as
`2026-10-11T12:00:01.123456Z`. Null policy retains the linked target's existing
timeout behavior.

The normal repair pass can expire an accepted call without a caller API poll.
At the deadline, expiry wins over a competing terminal transition. The call
becomes `failed` with outcome `timed_out` and error type `ServiceCallTimedOut`,
and the waiting caller receives one failure at its original call boundary. A
linked target may still complete its own work, but that late result cannot
replace the timed-out call or deliver a second caller result. Call expiry does
not implicitly cancel the target.

For an existing deployment, back up the database and replace old application
and worker processes before applying the migration. Stored call deadlines are
derived from their original acceptance and policy, never from upgrade time.
An unsupported stored policy stops the migration with the affected call ID.

## SDK implementation notes

SDKs implementing Nexus calls and Nexus services MUST:

- Address operations through the endpoint / service / operation triple.
  The handler-binding kind is an internal resolution detail and MUST
  NOT be assumed by callers.
- Default to the `async` operation mode unless the caller explicitly
  opts into a sync mode.
- When the caller supplies an `idempotency_key` matching an existing
  in-flight or terminal call in the same target namespace + operation,
  return the existing call rather than admitting a new one.
- Treat the recorded retry policy on the call row as authoritative;
  do not duplicate retries client-side once the server has accepted
  the call.
- Surface the durable service-call id to user code so the caller
  workflow can record it in its own observability surface (logs,
  search attributes, memos).

## Out of scope

- Generalized service mesh / sidecar fabric / cross-cluster routing
  layer. Nexus is durable cross-namespace calls within a durable-workflow
  cluster.
- Arbitrary external HTTP egress. Outbound HTTP belongs in the
  invocable-carrier surface, which Nexus reuses internally only as one
  of its handler-binding kinds.

## Cross-references

- Underlying execution contract:
  `durable-workflow.v2.service-execution.contract`, named by
  `nexus_contract.underlying_execution_contract`. PHP Server 2.x also
  exported it from `GET /api/cluster/info` at `service_execution_contract`;
  the native Server doesn't.
- Cross-namespace service-call lifecycle and outcome contract:
  `docs/architecture/workflow-service-calls-architecture.md` in the
  workflow runtime.
- Cross-namespace service policy:
  `docs/architecture/cross-namespace-service-policy.md` in the workflow
  runtime.
- Auth composition contract:
  `docs/contracts/auth-composition.md` for principal resolution.
- Parity tracker row that owns the Nexus capability:
  `docs/temporal-compatibility-parity.md`.
