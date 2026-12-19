# Native authored service calls

Design for [Server #1746](https://github.com/durable-workflow/server/issues/1746):
run a cross-namespace service call (Nexus) that workflow code makes. It
unblocks the PHP SDK's `WorkflowContext::serviceOperation`, the Python SDK's
`call_nexus_service` and `start_nexus_operation`, and the Go caller
([sdk-go#295](https://github.com/durable-workflow/sdk-go/issues/295)).

Native references are to `src/runtime/` on `main` at `74ef6c01`. Engine
references are to the published `durable-workflow/workflow` package at
`9f17394` (`src/V2/Support/`). SDK references are to sdk-php `608cabf` and
sdk-python `4a8580f`. Slice 5's Server references
(`NexusCooperativeCancellationPolicy`, `CooperativeCancellationController`)
are to the archived PHP Server on Workflow 2.15.12.

## Summary

- Workflow code sends the workflow-task command `start_service_operation`.
  The command names an endpoint, service and operation, and optionally a
  target namespace. Before this work, Native refused it with
  `422 unsupported_workflow_command`.
- Native admits the call at the operation's service boundary, inside the
  caller's completion transaction. It runs the handler in the target
  namespace, then records one admission event at the command's sequence.
- When the call closes, Native appends the terminal event at the same
  sequence and gives the caller a workflow task. SDK replay reads these
  events unchanged, because their shape is the published engine's.
- The first slice ran the `start_workflow` (`workflow_run`) binding end to
  end. The second runs the other workflow-bound kinds, `signal_workflow`,
  `update_workflow` and `query_workflow`, on both the authored path and the
  client execute path, which no longer answers 501 for any of the four. The
  third runs `activity_execution` on both paths: the activity is scheduled
  in the target namespace, and its outcome closes the call. Invocable
  carrier operations, and an activity binding that names an already issued
  activity, were refused with `501` on the authored path until slice 6.
- Slice 4 sends an `invocable_http` binding's request to a carrier endpoint
  that the operator configured, after the admitting transaction commits, and
  closes the call with the carrier's result envelope. Its security design
  comes first in "Slice 4: invocable carrier execution".
- Slice 5 runs cancellation and continuation: an operator's cancel that
  propagates cancels the linked workflow, an open call follows its target's
  continue-as-new, and a cooperative cancellation of a waiting caller reaches
  the target the call started.
- Slice 6, the contract and the flip, advertises the command, sets
  `capabilities.nexus: true` and publishes `nexus_contract`. It gates replay
  of a caller whose cancellation needs the Nexus capability, gives what
  Native cannot run a typed failure instead of a 501, and runs the options
  earlier slices refused. See "Slice 6: the contract and the flip".

## What exists

| Surface | Before this work | After slice 1 |
| --- | --- | --- |
| Client execute, describe and cancel (`service_calls.rs`) | Admission, idempotent replay, deadline expiry. `activity_execution` and `invocable_http` stay `accepted` with a stamped id. Workflow-bound kinds answer 501. | Unchanged, except that a cancel or expiry of an authored call now reaches its caller. |
| `start_service_operation` in `Runtime::complete` (`store.rs`) | `422 unsupported_workflow_command`, from the validation loop. | Validated, then applied by `apply_authored_service_call` (`authored_service_calls.rs`). |
| `workflow_run` binding | 501 on the client path. | Runs on the authored path. The client path still answers 501 until slice 2, which runs it there too. |
| `workflow_signal`, `workflow_update`, `workflow_query` bindings | 501 on both paths. | Slice 2: run on both paths through `service_call_handlers.rs`. |
| `activity_execution` binding | Client path: stays `accepted` with a stamped id. Authored path: 501. | Slice 3: runs on both paths through `service_call_activities.rs`. |
| Caller history | No `ServiceCall*` events are ever written. | `ServiceCallStarted` / `ServiceCallFailed` at admission, then `ServiceCallCompleted` / `ServiceCallFailed` / `ServiceCallCancelled`. |
| Linked-run close (`LinkedServiceCallCloser`) | None. The repair report says so (`repair_pass.rs`). | `resolve_child` closes the calls the closing run is the started target of. Slice 5: a continue-as-new moves them to the successor. |
| Cancellation (`cooperative.rs`, `service_calls.rs`) | An operator's cancel that propagates answers 501. A cooperative request ignores open calls. | Slice 5: see "Cancellation and deadlines". |
| Advertised | `capabilities.nexus: false`. The command is not in `supported_workflow_task_commands`. | Slice 6: the command, `nexus_cooperative_cancellation`, `capabilities.nexus: true` and `nexus_contract`. |

## The command contract

Both SDKs send the same command type. Neither sends a `sequence`, because
the server assigns it.

**PHP SDK.** `WorkflowContext::serviceOperation` is at
`src/Worker/WorkflowContext.php:194`, and `WorkflowCommand::serviceOperation`
is at `src/Worker/WorkflowCommand.php:169`. It sends:

```json
{"type": "start_service_operation",
 "endpoint_name": "billing", "service_name": "invoices", "operation_name": "create",
 "request_payload": {"codec": "avro", "blob": "<base64 Avro>"},
 "mode_override": "sync", "wait_for": "completed",
 "idempotency_key": "php-service-operation:<sha256>",
 "namespace": "<target namespace, optional>",
 "metadata": {"caller_sdk_language": "sdk-php"}}
```

Apart from these, it can send only the allowed options: `wait_timeout_seconds`,
`target_workflow_instance_id`, `target_workflow_run_id`, `connection`,
`queue`, `business_key`, `labels`, `memo`, `search_attributes` and
`duplicate_start_policy`. The SDK refuses to author the command unless the
poll response's `server_capabilities.supported_workflow_task_commands`
lists it (`src/Worker.php:4537-4546`, error `service_operations_unavailable`).

**Python SDK.** `NexusServiceCall.to_server_command` (`workflow.py:1411`)
sends the same fields. Two of them differ:
- `request_payload` is a bare base64 string, with a top-level
  `payload_codec: "avro"`.
- `metadata` can also carry `target_namespace`, `service_sdk_language`,
  `artifact_tuple` and `published_artifact_worker_execution`.

Python 2.46.0 and later check the same capability list, read from cluster
info (`worker.py:1730`). They raise `ServiceOperationsUnavailable` in workflow
code instead of sending the command.

**Rules.** These are `WorkflowCommandNormalizer`'s rules (lines 878-1002).
Native applies them in `authored_service_calls::validate`, after the shared
payload checks:
- `endpoint_name`, `service_name` and `operation_name` must be non-empty
  strings.
- `request_payload` must be a string or an Avro envelope. Native gives a
  string its envelope (`completion_rules::BLOB_FIELDS`).
- `mode_override` must be `sync` or `async`, and `wait_for` must be
  `accepted` or `completed`. Both are case-insensitive.
- `wait_timeout_seconds` must be an integer from 0 to 60.
- The optional strings must be non-empty, and `labels`, `memo`,
  `search_attributes` and `metadata` must be objects.
- `principal_*` fields are refused. Caller authority comes from the
  authenticated worker (`WorkflowServiceOperationAuthority::options`).
- `caller_namespace`, when sent, must equal the leased run's namespace. This
  is the PHP Server's `authorizeServiceOperationCommands`.

A refusal is a 422 that names `commands.N.<field>`. It writes nothing and
leaves the task leased.

## Authority and target resolution

The target namespace is the command's `namespace`, or the caller's own
namespace when it is absent. The archived PHP Server authorized each command
against the target namespace before Core ran it
(`WorkerController::authorizeServiceOperationCommands`). Native applies the
same rule with its own principal model: a namespace-bound credential
(`Principal::visible_tenant`) reaches only its own namespace. Any other
target answers `403 service_operation_forbidden` and writes nothing.

The catalog operation is resolved in the target namespace. If the endpoint,
service or operation is missing, the call is still recorded, as the engine's
`markResolutionFailure` records it: `failed`, `rejected_not_found`, reason
`unknown_target`. The caller receives `ServiceCallFailed`.

The boundary then decides, exactly as on the client path. Native shares
`BoundaryRequest`, `admission_decision` and `admission_row`. It checks
required roles, caller-namespace allow and deny lists and the circuit
breaker, then applies the shared rate and concurrency limits. The caller in
the audit row is the worker's principal. A refusal is recorded on the call
row and in the caller's history as `ServiceCallFailed`, whose
`exception_type` is the refusal reason (for example `missing_required_role`).

## History Native records

### Admission

The admission event is recorded with the caller's turn, at the command's
authored sequence. The engine's `serviceOperationEventTypeForSurface`
chooses its type from the call's state:

| Call after admission | Event |
| --- | --- |
| `started` (the handler ran) | `ServiceCallStarted` |
| `failed`: a refusal, unknown target, handler failure or a deadline already past | `ServiceCallFailed` |

The payload is the engine's `serviceOperationEventPayload`
(`DefaultWorkflowTaskBridge.php:4513`), with nulls removed:
- `sequence`, `service_call_id`;
- `workflow_instance_id`, `workflow_run_id`, `caller_workflow_instance_id`,
  `caller_workflow_run_id`;
- `caller_sdk_language` (the command's metadata, else `workflow-php`),
  `service_sdk_language`;
- `endpoint_name`, `service_name`, `operation_name`, as the command wrote
  them;
- `request_payload` as the stored string, `response_payload` and
  `payload_codec`;
- `operation_mode` and `wait_for`;
- `status`, `outcome`, `resolved_binding_kind`, `resolved_target_reference`,
  and the `linked_workflow_*` ids;
- `service_call` and `response_or_failure_surface`. Both hold the control
  plane's `serialize` view of the call (`plane_view`), plus `accepted`,
  `idempotent_replay`, `reason` and `handler`.

A failure adds `exception_type`, `exception_class: "RuntimeException"`,
`message`, `code: 0` and `exception {class, type, message, code}`. These come
from `serviceOperationFailurePayload`. Native also records `task`, as its
other step events do. The terminal payload drops it.

Native never records `ServiceOperationScheduled`. The engine records it only
on protocol 1.21 and later, when the handler is scheduled after commit
rather than run inline. Native runs the handler inline, in the caller's
transaction, which is the engine's protocol 1.20 shape. That is also the
shape both SDKs' replay fixtures use:
- sdk-php `tests/fixtures/replay-regressions/nexus-waiting-caller-terminal-result.json`;
- sdk-python `tests/fixtures/replay_regressions/nexus-terminal-delivery-cold-replay.json`.

Both SDKs build a pending step from `ServiceCallStarted`. They reserve a
sequence for `ServiceOperationScheduled` but do not build a step from it.

### Terminal

When the call closes, Native appends `ServiceCallCompleted`,
`ServiceCallFailed` (failed or timed out) or `ServiceCallCancelled` to the
caller. It uses the same sequence and builds the payload with the engine's
`ServiceCallWorkflowDelivery::terminalPayload`
(`ServiceCallWorkflowDelivery.php:213`):
- The payload starts as a copy of the admission payload, without `task`.
- The `service_call` surface is replaced with the terminal status, outcome,
  timestamps, typed error fields and `result_envelope`.
- The top-level `status`, `outcome` and `response_payload` are replaced. On
  success, `response_payload` is the `{codec, blob}` result envelope.
- A failure or cancellation adds the same `exception_*` fields.
  `exception_type` is `service_call_cancelled` for a cancellation, and
  `ServiceCallTimedOut` for an expired deadline.

The SDKs resolve as follows:
- **PHP** (`ServiceOperationHistory.php:139-159`) decides failure by event
  type. It throws `ServiceOperationFailed` with `exception_type` and
  `message`.
- **Python** (`nexus.py:256-267`) decides failure from the surface's
  `status`, `outcome` and typed error fields. It raises
  `NexusOperationFailed`.

Native fills both.

## How each handler kind runs in the target namespace

| Binding | Engine (`DefaultServiceControlPlane`) | Native |
| --- | --- | --- |
| `workflow_run` (`start_workflow`, `workflow_class`) | `dispatchWorkflowRun` (line 1352) starts a run in the target namespace and marks the call `started`. `LinkedServiceCallCloser` closes the call when that run closes. | **Slice 1, done** on the authored path; slice 2 on the client path. See below. |
| `activity_execution` | `dispatchActivityExecution` (line 1783) stamps an activity execution id and leaves the call `accepted`. The engine ships no lane that runs it. | **Slice 3, done.** The activity runs as a standalone activity in the target namespace. See below. |
| `workflow_signal` (`signal_workflow`) | `dispatchWorkflowSignal` (line 1553) signals the bound instance; the call completes on acceptance with a null result. | **Slice 2, done.** See below. |
| `workflow_update` (`update_workflow`) | `dispatchWorkflowUpdate` (line 1437) submits the update, waiting only for acceptance inside a transaction; `UpdateCompleted` closes the call with its result or failure. | **Slice 2, done.** See below. |
| `workflow_query` (`query_workflow`) | `dispatchWorkflowQuery` (line 1648) runs the query and completes with its answer. | **Slice 2, done.** See below. |
| `invocable_carrier_request` (`invocable_http`) | `dispatchInvocableCarrierRequest` (line 1857) stamps a carrier request id and leaves the call `accepted`. The engine ships no lane that sends it. | **Slice 4, done** for a binding that names an operator-configured carrier: the request is sent after commit on both paths, and the carrier's result envelope closes the call. Any other binding: the client path stays `accepted`, and the authored path fails with `invocable_carrier_unavailable`. See "Slice 4". |

**`workflow_run` in slice 1.** `start_target`, now in
`service_call_handlers.rs`, works like this:
- **Type.** The workflow type comes from the binding's `workflow_type`,
  `workflow_class` or `type`, else the operation's
  `handler_target_reference`.
- **Instance and queue.** The instance id is the binding's
  `workflow_instance_id` or `instance_id`, else a new ULID. The queue is the
  binding's `queue`, else `default`.
- **Start options.** `business_key` comes from the binding, else the
  command. The execution and run timeouts come from the binding.
- **Arguments.** The request payload is the new run's arguments.
- **Start.** The run starts through `Store::start_in`, the same transition a
  client start uses, inside the caller's transaction.
- **`started_new`.** The call becomes `started`, with `linked_workflow_*`
  and `resolved_target_reference` set to the new run. Its metadata gains
  `workflow_type` and `control_plane`, and one attempt is recorded.
- **Failure.** Any other start answer, or a start refusal, is a handler
  failure (`workflow_start_rejected` or `workflow_start_exception`).
  `handler_target_missing` means no type resolved.

**Closing.** The close runs in the same transaction as the target's
terminal event. `resolve_child` (`children.rs`) is the one function every
run close passes through:
- completion (`store.rs`);
- failure (`workflow_failures.rs`);
- cancellation and termination (`cancellation.rs`);
- timeout (`cancellation.rs`);
- cooperative cancellation (`cooperative.rs`).

It now first calls `close_linked_service_calls`, which selects the open
`workflow_run` calls linked to the closing run (indexed by
`wf_service_calls_linked_run_idx`). Each call is mapped as
`LinkedServiceCallCloser::closeForTerminalEvent` maps it:

| Target close | Call |
| --- | --- |
| Completed | `completed`. The output is stored as `metadata.nexus_result`. |
| Cancelled | `cancelled` |
| Failed, terminated or timed out | `failed` / `handler_failed`. The typed error is the target's `exception_type`, else `exception_class`; the message is its `message`. |

A call already past its deadline times out instead, because expiry wins.

**Slice 2: signal, update and query.** The handlers live in
`service_call_handlers.rs`, and the client execute path and the authored
path call the same `run_workflow_handler`. Each acts on its target through
the path a request to the target namespace takes, never a copy of it:
- **Target.** The instance is the binding's `workflow_instance_id`,
  `instance_id` or `target_instance_id`, else the request's
  `target_workflow_instance_id` (the authored command's option, which slice 2
  stops refusing, or the execute request's field). The name is the binding's
  `signal_name`, `update_name` or `query_name`, else `name`, else the
  operation's `handler_target_reference`, else the operation name. No
  instance is `handler_target_missing`.
- **Arguments.** The request payload (the command's `request_payload`, or
  the execute request's `arguments` as a blob or a list of values) is the
  signal's, update's or query's argument list. One that does not decode to a
  list is `workflow_signal_exception` or `workflow_update_exception`.
- **Signal.** Admitted on the target's current run in the call's transaction
  by `deliver_external`, the in-transaction admission
  `signal_external_workflow` uses, under the `control_plane` source and the
  reserved key `workflow-signal:service-call:{call id}`. A delivered signal
  completes the call (`markCompleted`) with the engine's result, the codec's
  null value, and `resolved_target_reference` set to the target's command id.
  A missing instance (`instance_not_found`), a closed run (`run_not_active`,
  with the target's `SignalRejected`), or another refusal fails the call
  with that reason.
- **Update.** Admitted on the target's current run in the call's transaction
  by `admit_update_in`, the admission the update route now shares, keyed by
  the call and waiting for acceptance only, as the engine does inside a
  transaction. An accepted update marks the call `started`, linked to the
  update and its run. Its `UpdateCompleted` closes the call in the same
  transaction: `apply_update` for the worker's `complete_update` or
  `fail_update`, and `close_pending_updates` when the run closes first. The
  update's command context names the call, so only such an update pays for
  the lookup. A result completes the call with the update's result envelope;
  a failure fails it with the update's `exception_type`, else its
  `exception_class`, and its message. A rejection at admission (a closed run,
  an unknown update, invalid arguments) or a refusal (`instance_not_found`)
  fails the call with the rejection's reason.
- **Update with a validator.** The validator must decide before the update
  is accepted, and a worker cannot answer inside the call's transaction. The
  call stays `accepted` with its handler deferred (below), and the update
  runs through the update route's own path, validator included, after
  commit. An approved update is then linked and closed as above; a rejected
  one fails the call with `update_validator_rejected`.
- **Query.** The instance must exist in the target namespace, else the call
  fails with `instance_not_found` at once. The query itself needs a worker's
  answer, so it is deferred: it runs after commit through the query route's
  own path, which routes it to a query-capable worker and waits up to the
  query timeout. The answer completes the call with its result envelope; the
  worker's failure, an unknown query, invalid arguments or a timeout fail it
  with the route's reason.
- **Deferred handlers.** The call records `metadata.service_call_dispatch`
  (kind, instance, name and request) in its transaction and stays
  `accepted`. A caller's completion that admitted calls spawns their
  dispatch after it commits; the client path runs it before it answers. A
  dispatch takes a lease on the call under the transition lock, which
  serializes transitions across nodes, so one dispatch runs at a time. Its
  answer is recorded in a new transaction, which records the call's one
  attempt and delivers a closed call to its caller.
- **Recovery.** Every node runs a background loop beside its ticker, under
  the same stop and storage-pressure gate, which every 5 seconds reads the
  deferred calls (one seek of `status='accepted'` on a status-leading index,
  so it reads open calls and never retained ones, returning nothing when no
  call is deferred). It runs again each whose lease has
  lapsed, and each never leased 30 seconds after it was recorded, leaving a
  live lease to its holder. This recovers a dispatch that failed on storage
  after taking its lease (a deadlock, a dropped connection, a lock timeout)
  once the lease lapses, without a restart, and a dispatch a stopped node
  left. A query repeated this way is harmless, being read-only, and an
  update is keyed by its call, so a repeat finds the same update. A client
  request whose dispatch another node holds waits for the call to close.
- **Client path waits.** A sync update's call (or one whose request says
  `wait_for: completed`) waits after commit up to `wait_timeout_seconds`,
  else the update wait default, for the update's outcome to close it, as
  `dispatchWorkflowUpdate` waits outside a transaction. A query's call
  answers once its dispatch has. The response is the call as it then stands.
- **Retries.** On the client path, `retry_policy` retries the
  in-transaction handlers (start, signal, update) as for the other kinds. A
  deferred handler is one attempt. The authored path makes one attempt.

**Slice 3: `activity_execution`.** The engine's control plane only resolves
an activity binding. `dispatchActivityExecution` stamps the execution id,
class, type, connection and queue on the call and leaves it `accepted`.
`hasIssuedHandler` reads that state as "an issued activity that its lane has
not started yet". The engine leaves the lane to the host. Its architecture
document says activity and carrier bindings "resolve and persist a stable
target reference without launching an external effect in this control
plane; a future execution lane must consume the same attempt identity". The
archived PHP Server never bound one, so on PHP such a call stayed `accepted`
until its deadline.

Native runs the lane with the engine's own primitive for an activity that no
workflow owns: the standalone activity (`StandaloneActivityStartService`).
The handler is in `service_call_activities.rs`, and both paths call the same
`schedule_activity`:
- **Activity.** The type is the binding's `activity_type` or `type`, else
  its `activity_class` or `class`, else the operation's
  `handler_target_reference`. The class defaults to the type. With no type,
  the call fails with `handler_target_missing`, as in the engine.
- **Queue.** The task queue is the binding's `task_queue` or `queue`, else
  the request's `queue`, else `default`.
- **Retries and timeouts.** The retry policy is the binding's
  `retry_policy`, else the operation's: `max_attempts`, `backoff_seconds`
  and `non_retryable_error_types`. The binding may also set these timeouts:
  - `start_to_close_timeout_seconds`;
  - `schedule_to_start_timeout_seconds`;
  - `schedule_to_close_timeout_seconds`;
  - `heartbeat_timeout_seconds`.

  The standalone start's own rules check these values. If they refuse the
  binding, the call fails with `activity_binding_invalid` and the rule's
  message.
- **Arguments.** The request payload is the activity's arguments: the
  command's `request_payload`, or the execute request's `arguments`. An
  execute request without arguments schedules the activity with none.
- **Start.** `Store::start_standalone_in` writes the activity's records in
  the call's transaction, in the target namespace:
  - the host run, of type `dw.standalone_activity`;
  - its `StartAccepted`, `WorkflowStarted` and `ActivityScheduled` events;
  - the pending activity and its ready task.

  This is the same transition `POST /api/activities` uses. The standalone
  activity id is `service-call:{call id}`, and the host run's start command
  records the call in its context. If the queue refuses the
  start (for example with `task_queue_draining`), the call fails with that
  reason.
- **Stamp.** The call stays `accepted`, as `stampBindingResolution` leaves
  it:
  - Its target reference is the activity execution id.
  - It is linked to the host run, the workflow run that hosts the activity,
    as the architecture document's linked-reference table says.
  - Its metadata gains the execution id, class, type and queue, the
    standalone activity id, and the host run (`activity_workflow_run_id`).
  - One attempt is recorded.
- **Running.** Any activity worker in the target namespace polls, claims,
  heartbeats, completes or fails the activity, as it would any other. The
  activity's own retries and timeouts apply (`ActivityRetryPolicy`,
  `ActivityTimeoutEnforcer`). The existing scheduler and repair pass enforce
  them.
- **Closing.** The activity's terminal outcome closes its host run
  (`closeStandaloneHostRun`, `closeStandaloneHostRunAfterTimeout`). In the
  same transaction, `close_standalone_host` first closes the calls linked to
  that host run. It looks for them only when the host's id has the
  `service-call:` prefix, so another activity's completion, failure or
  timeout pays nothing. Each call is mapped as
  `LinkedServiceCallCloser::closeForTerminalEvent` maps the host's terminal
  event:

  | Activity outcome | Host run | Call |
  | --- | --- | --- |
  | Completed | `WorkflowCompleted` | `completed`, with the activity's result as `metadata.nexus_result`. |
  | Failed after its last retry, or a non-retryable failure | `WorkflowFailed` | `failed` / `handler_failed`. The typed error is the failure's `exception_type`, else its `exception_class`. The message is the failure's `message`. |
  | Timed out (schedule-to-start, start-to-close or schedule-to-close) with no retry left | `WorkflowFailed` | `failed` / `handler_failed`, typed `Workflow\V2\Exceptions\ActivityTimeoutException`. |
  | Host run cancelled or terminated through the workflow routes | Closed by `resolve_child` | `cancelled`, or `failed` / `handler_failed`. |

  A retryable failure retries only the activity, and the call stays open.
  If the call is already past its own deadline, it times out instead,
  because expiry wins. The caller then receives the terminal event at the
  call's sequence, with a workflow task, as for every other kind.
- **Issued activities.** Some bindings name an activity that is already
  issued, which the engine only records. Such a binding names an
  `activity_execution_id` or an owning workflow (`workflow_instance_id`,
  `owning_workflow_instance_id`, `workflow_run_id` or
  `owning_workflow_run_id`).
  - The client path records the call as before and runs nothing. The call
    is linked to the owning workflow, and that workflow's close does not
    close it.
  - The authored path admits the call at its boundary and fails it at once
    with the typed failure `issued_activity_unavailable` (slice 6), because
    its caller would only wait for the deadline. Before slice 6 it refused
    the command with 501.
- **Client path.** The execute response is the call as the handler left
  it: `accepted`, with a handler result that names the execution, the
  standalone activity id, the host run and the queue. As in the engine, the
  request does not wait for the activity, whatever the mode. A later `show`
  reads the call as the activity's close left it.
- **Recovery.** There is no work after commit. The activity, its task and
  the call's stamp commit in one transaction. From then on the activity
  scheduler, the lease and timeout passes, and the host run's close own the
  call.
- **Cancel.** An operator's cancel of an activity call cancels the call and
  leaves the activity running, as for a started workflow. One whose
  `cancellation_policy` propagates to its linked workflow cancels the host
  run (slice 5), whose close cancels the activity and the call.

**Invocable carriers.** An `invocable_http` binding names an HTTP endpoint
that runs an activity task envelope (`InvocableHttpAdapter`,
`InvocableActivityHandler`). The request is an `external-task-input`
envelope, and the response is an `external-task-result` envelope. Slice 4
sends it to a carrier the operator configured, and only to one. See
"Slice 4: invocable carrier execution" below, which starts with the security
design. A binding that names no configured carrier keeps today's answers:
the client path stamps a carrier request id and leaves the call `accepted`,
as the engine does, and the authored path fails the call at admission with
the typed failure `invocable_carrier_unavailable`.

## Slice 4: invocable carrier execution

An `invocable_http` call makes the Server send an HTTP request to an endpoint
outside the cluster. That is a new egress path, so the security design comes
first. The code is `src/runtime/invocable_http.rs` (configuration, egress
guard and transport) and `service_call_carriers.rs` (the handler).

### Security design

**Endpoints come from operator configuration only.**
- The Server reads carriers from one JSON file, named by
  `DW_INVOCABLE_CARRIERS_PATH`, once at startup. Its schema is
  `durable-workflow.invocable-carriers.config`, version 1. Each carrier has
  the field names of the `durable-workflow.external-executor.config`
  carrier and `auth_refs` entries that the CLI already validates, so an
  operator's carrier definition carries over.
- An invalid file refuses startup. The error names the setting, the carrier
  or auth_ref, and the rule that failed. It never contains a secret value.
  With the setting unset, no carrier exists, and every `invocable_http` call
  keeps today's answers.
- A catalog operation's `handler_binding` names a carrier: `carrier` (or
  `carrier_name`), else `carrier_endpoint`, `endpoint` or `url`, else the
  operation's `handler_target_reference`. The name resolves to a configured
  carrier by name. A URL resolves only when it equals that carrier's
  configured `url` exactly, so the binding is an allow-list lookup and never
  a target. The request is always sent to the configured URL.
- Workflow input never chooses the target. The carrier, its URL, its
  headers and its credential come only from the operation's catalog binding
  resolved against the operator's file. What a workflow or a client sends
  goes to these places only:
  - The command's `request_payload`, or the execute request's `arguments`,
    becomes the envelope's `payloads.arguments`, and its `connection`
    becomes `task.connection`. Nothing else from the command or the request
    reaches the envelope.
  - The command's `metadata` is copied onto the call's metadata, for the
    caller's own records, without the keys the Server owns:
    `service_call_dispatch`, every `carrier*` key (`carrier`,
    `carrier_request_id`, `carrier_endpoint`, `carrier_handler`,
    `carrier_delivery`), `nexus_result`, `control_plane`,
    `service_call_attempts`, `retry_attempt_count`, `last_retry_failure`,
    `linked_cancel`, `linked_initial_workflow_run_id`,
    `activity_workflow_run_id` and `service_call_idempotency_key`. The
    caller fields the Server stamps (`caller_workflow_instance_id`,
    `caller_workflow_run_id`, `workflow_sequence`) are written after the
    copy, so the command cannot set them either. The execute route copies
    no request metadata onto the call.
  - A deferred handler's `service_call_dispatch` replaces any dispatch
    already on the call outright, so no key of it, such as a
    `lease_expires_at` that would hold the dispatch forever, can survive
    from elsewhere.
- Each carrier lists the target namespaces whose operations may bind it, in
  `namespaces`. The list is required, and `"*"` allows every namespace. A
  catalog admin in another namespace therefore cannot spend a carrier's
  credentials. A binding to a carrier that does not list the call's target
  namespace is treated as unconfigured.
- URL rules, checked at startup:
  - an absolute `https` URL;
  - `http` only for a loopback literal host (`127.0.0.1`, `[::1]` or
    `localhost`), and only with `allow_private_targets`, for local
    development. A carrier may omit `auth_ref` only for such a host too.
    A carrier that uses either exemption must reach loopback and nothing
    else: if any address its host resolves to is not loopback (for example a
    `localhost` that DNS or `/etc/hosts` points elsewhere), the delivery is
    refused with `invocable_carrier_target_refused`;
  - no user info, fragment, whitespace or control characters;
  - a path and query that hyper accepts as an HTTP request target, so a
    character it would refuse (such as `` ` ``, `<` or `>`) fails at
    startup instead of at every delivery;
  - an ASCII host (a punycode name, or an IP literal);
  - `method` `POST` only.

  A host whose last label is numeric is read as an IPv4 literal, and must be
  the canonical dotted quad. Decimal (`2130706433`), octal (`0177.0.0.1`),
  hexadecimal (`0x7f.1`) and short (`127.1`) forms are refused, because a
  system resolver would silently turn them into addresses.

**SSRF guard: every address is checked after resolution, and the checked
address is the one dialed.**
- The host is resolved with the system resolver for each delivery, and every
  resolved address is classified. If any address is refused, the delivery
  is refused (`invocable_carrier_target_refused`). The connection then goes
  to one of the checked socket addresses. It never resolves the name a
  second time, so a short TTL cannot swap the address between check and
  connect.
- An IPv4-mapped (`::ffff:a.b.c.d`), IPv4-translated (`::ffff:0:a.b.c.d`,
  `::ffff:0:0/96`), IPv4-compatible (`::a.b.c.d`), NAT64 well-known prefix
  (`64:ff9b::/96`) or 6to4 (`2002::/16`) IPv6 address is classified by its
  embedded IPv4 address.
- Always refused, whatever the configuration:
  - unspecified (`0.0.0.0/8`, `::`);
  - link-local (`169.254.0.0/16`, `fe80::/10`), which holds the cloud
    metadata services `169.254.169.254` and `169.254.170.2`;
  - `fd00:ec2::254` (the AWS IPv6 metadata service) and `100.100.100.200`
    (Alibaba Cloud metadata);
  - multicast, broadcast and the reserved `240.0.0.0/4`;
  - the documentation and benchmarking ranges (`192.0.2.0/24`,
    `198.51.100.0/24`, `203.0.113.0/24`, `198.18.0.0/15`, `2001:db8::/32`);
  - IETF protocol assignments (`192.0.0.0/24`, `2001::/23`, which includes
    Teredo), the 6to4 relay anycast range (`192.88.99.0/24`), the local-use
    NAT64 prefix (`64:ff9b:1::/48`), the discard prefix (`100::/64`) and
    site-local `fec0::/10`.
- Refused unless the carrier sets `allow_private_targets: true`:
  - loopback (`127.0.0.0/8`, `::1`);
  - private (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, unique local
    `fc00::/7`);
  - shared address space (`100.64.0.0/10`).

  The opt-in is per carrier. It is for a carrier inside the operator's own
  network, and it never opens the always-refused ranges.
- **Redirects.** By default no redirect is followed: a `3xx` fails the call
  with `invocable_carrier_redirect_refused`. A carrier may set
  `max_redirects` (at most 5). Even then, only `307` and `308` are followed,
  because they keep the `POST` and its body. The target must have the same
  scheme, host and port as the carrier URL, so a redirect can neither
  downgrade to `http` nor carry credentials to another origin. Each hop is
  resolved and checked again as above, so DNS rebinding through a redirect
  is refused like a first hop.

**Limits.**
- `connect_timeout_seconds`: default 5, from 1 to 60. It covers the TCP
  connect only.
- `timeout_seconds`: default 30, from 1 to 900 (the carrier contract's
  bound). It covers one whole delivery: connect, TLS, request and the full
  response body. It is also capped by the time left before the call's
  deadline.
- `max_request_bytes`: default 4 MiB, at most 64 MiB. A larger envelope is
  not sent, and the call fails with `invocable_carrier_request_too_large`.
- `max_response_bytes`: default 4 MiB, from 1 KiB to 64 MiB. A larger
  `Content-Length` is refused before the body is read, and a body that grows
  past the limit is dropped mid-stream. Either way the call fails with
  `invocable_carrier_response_too_large`. The HTTP/1 parser bounds response
  headers.
- `max_concurrent_deliveries`, at two levels:
  - on a carrier: default 8 (or the file-level value, if that is lower),
    from 1 to the file-level value. It bounds that carrier's deliveries on
    one node, so a slow or stalled carrier cannot hold every slot;
  - at the file level: default 32, from 1 to 1024. It bounds the
    deliveries one node sends at once, across all carriers, and is the outer
    bound over the per-carrier limits.

  A dispatch waits for its carrier's slot and then a node slot before it
  takes the dispatch's lease, so a waiting call holds no lease, spends none
  of its five claims, and is not taken over by a recovery pass. A node
  queues one waiter per call.
- **Memory.** A delivery holds its request body (at most
  `max_request_bytes`) and its response body (at most `max_response_bytes`),
  and parsing the response holds a small multiple of it while the envelope is
  read. The worst case on one node is therefore about
  `max_response_bytes` × the file-level `max_concurrent_deliveries`, plus the
  request bodies: 128 MiB of responses at the defaults (4 MiB × 32), and up
  to 64 GiB at the largest settings (64 MiB × 1024). Size the two settings
  together for the node's memory.
- **Result size.** A `succeeded` envelope whose result blob is larger than
  the Server's payload limit (`DW_MAX_PAYLOAD_BYTES`, default 2 MiB) once
  base64-decoded fails the call with `invocable_carrier_result_too_large`,
  as no other path stores a result that large.

**Transport.**
- HTTP/1.1 over rustls (TLS 1.2 and 1.3, the `ring` provider, SNI). The
  `Connection: close` header gives one connection per delivery. Nothing is
  pooled, so no connection outlives the check of its address.
- Certificates are verified against the Mozilla roots (`webpki-roots`), or
  against the PEM bundle in the carrier's `ca_bundle_path`, which replaces
  them for a private PKI. Hostname verification is always on. There is no
  setting that turns verification off. A failed handshake fails the call with
  `invocable_carrier_tls_failed`, and it is not retried.

**Secrets.**
- A carrier names an `auth_ref`. It is required unless the carrier URL is
  the loopback development target, as the carrier contract requires. The
  supported types are:
  - `env`: a bearer token read from the named environment variable at
    startup;
  - `token_file`: a bearer token read from the file at startup to validate
    it, then again for each delivery, so a mounted secret can rotate;
  - `hmac_sha256`: a signing key from `env` or `path`. Each delivery sends
    `X-Durable-Workflow-Timestamp` (Unix seconds) and
    `X-Durable-Workflow-Signature: v1=<hex HMAC-SHA256 of "<timestamp>.<body>">`,
    plus `X-Durable-Workflow-Key-Id` when the ref sets `key_id`.

    The signature covers only `<timestamp>.<body>`: not the method, the
    path, the `Host`, or any other header, `Idempotency-Key` included. A
    receiver must therefore:
    - recompute the HMAC over the timestamp header, a `.`, and the raw body
      bytes as received, and compare it in constant time;
    - refuse a timestamp outside a short window of its own clock (for
      example five minutes either way), so a captured request cannot be
      replayed later;
    - take the idempotency key from the signed body
      (`task.idempotency_key`, which equals `task.id`), never from the
      unsigned `Idempotency-Key` header, and deduplicate on it, so a replay
      inside the window runs nothing twice.

  The CLI schema's `profile`, `mtls` and `signed_headers` types refuse
  startup by name.
- Secret values are held in zeroizing buffers, and their `Debug` output is
  redacted. They go only into the request's `Authorization` or signature
  headers. They are never written to the call row, history, metrics, logs or
  error messages. Diagnostics name the auth_ref and its type only.
- A `token_file` that cannot be read at delivery fails the call with
  `invocable_carrier_auth_unavailable`, and the message names the auth_ref.
- The envelope carries no credential. The response body is parsed, and only
  the result payload or the typed failure fields are kept.

**Delivery semantics.**
- **At least once.** The call stamps a `carrier_request_id` at admission.
  Every delivery of the call carries it as the envelope's `task.id`,
  `task.activity_attempt_id` and `task.idempotency_key`, and as the
  `Idempotency-Key` header. That covers a transport retry and a re-send
  after a node failure, so a carrier can deduplicate.
- **After commit.** The handler is deferred, as a query's is (slice 2). The
  call records `service_call_dispatch` and stays `accepted` in the admitting
  transaction, and no request is sent while that transaction is open. After
  commit, a node takes the dispatch lease under the transition lock, sends
  the request, and records the outcome in a new transaction.
- **Lease and recovery.** A node takes the lease only once it holds its
  delivery slots (see "Limits"). The lease is the carrier's whole budget
  plus a margin: every delivery's timeout, plus the backoffs, plus 30
  seconds. If a node stops mid-dispatch, the recovery loop takes the lapsed
  lease and sends again with the same idempotency key. After five claims the
  call fails with `invocable_carrier_delivery_abandoned`, so a request that
  keeps killing its node cannot loop. Only a claim that held its slots and
  started sending counts.
- **Carriers at startup.** `Runtime::open` loads `DW_INVOCABLE_CARRIERS_PATH`
  into the store before it starts the recovery loop, so the loop's first
  pass after a restart already sees the configured carriers. (`main`
  validates the same file earlier, for an error that names the rule.)
- **Re-checked at send time.** Before a dispatch is claimed, its carrier is
  looked up again in the current configuration, with the call's target
  namespace. A carrier that is no longer configured, or no longer lists the
  namespace, leaves the dispatch alone: nothing is sent, nothing is
  recorded (not even a claim), and the node logs one
  `invocable_carrier_dispatch_left_alone` line for the call, with the
  carrier name and the reason, never a URL or secret. The call stays
  `accepted`, and its own deadline still bounds it (`ServiceCallTimedOut`).
  A Server started again with the carrier configured sends it. This is
  chosen over a typed failure because the configuration is the operator's,
  and a node restarted with a missing or edited file, or a rolling deploy
  whose nodes briefly disagree, should not fail calls it could still send
  once the file is right. A call with no deadline then waits until the
  operator restores the carrier or cancels the call.
- **Transport retries.** These follow the carrier's `retry_policy`, with
  the carrier contract's shape and bounds: `max_attempts` from 1 to 5
  (default 1), `backoff_seconds` (at most 5 entries, each from 0 to 300), and
  `retryable_status_codes` from `408`, `425`, `429` and `"5xx"` (default
  `408`, `429`, `"5xx"`). A connection failure and a timeout are also
  retried. A refused address, a refused redirect, a TLS failure, an oversize
  request or response, and a result envelope are not.
- **Bounded by the deadline.** A retry starts only if its backoff ends
  before the call's deadline, and each delivery's timeout is capped by the
  time left. When retries stop, the last failure is recorded. The deadline
  itself still expires the call as for every kind (`ServiceCallTimedOut`).
- **Exactly one outcome.** The call closes once. A dispatch records its
  outcome only while its claim is the latest one: a node whose lease was
  taken over, and any dispatch that finishes after the call closed, changes
  nothing. The caller's history records the outcome as for every other kind:
  `ServiceCallStarted` (status `accepted`) at admission, then one terminal
  event at the same sequence. A cold replay reads those events and sends
  nothing. A retried completion replays its receipt, and a repeated
  idempotency key reuses its call, so neither sends a request.
- **Application retries.** A `failed` result envelope is the handler's
  answer. It fails the call even when its `outcome.retryable` is true, and
  the flag is recorded. Durable retry is the caller's choice, with a new
  call.

**Failure typing.** The call fails as `handler_failed`, and the reason is
the caller's `exception_type`:

| `exception_type` | When | Retried |
| --- | --- | --- |
| the result envelope's `failure.type`, else `failure.kind` | A `failed` result envelope for this task, with any HTTP status. | No |
| `invocable_carrier_timeout` | The connect or delivery timeout, after the last retry. Contract: `failure.kind=timeout`, `deadline_exceeded`. | Yes |
| `invocable_carrier_unreachable` | DNS failure, a refused or reset connection, or a connection closed before the response, after the last retry. An unparsable response is `invocable_carrier_malformed_output`. | Yes |
| `invocable_carrier_malformed_output` | Not a valid result envelope for this task: invalid JSON, a schema, version, task or key mismatch, a `succeeded` envelope with a non-2xx status, or a non-2xx status without an envelope. A retryable status is retried first. Contract: `malformed_output`. | Status only |
| `invocable_carrier_target_refused` | The SSRF guard refused a resolved address. | No |
| `invocable_carrier_redirect_refused` | A redirect the policy does not follow. | No |
| `invocable_carrier_tls_failed` | The TLS handshake or certificate check failed. | No |
| `invocable_carrier_response_too_large` | The response exceeded `max_response_bytes`. | No |
| `invocable_carrier_result_too_large` | A `succeeded` envelope's decoded result is over `DW_MAX_PAYLOAD_BYTES`. | No |
| `invocable_carrier_request_too_large` | The envelope exceeded `max_request_bytes`. | No |
| `invocable_carrier_auth_unavailable` | A `token_file` could not be read. | No |
| `invocable_carrier_delivery_abandoned` | The dispatch was claimed five times without finishing. | No |
| `invocable_carrier_unavailable` | No configured carrier matches the binding, or the carrier does not list the target namespace (authored path, at admission only; after admission such a dispatch is left alone, see "Re-checked at send time"). | No |

The call's metadata keeps `carrier_delivery`: the carrier name, the number
of deliveries, the last HTTP status, the duration and, for a result
envelope, the failure's `kind`, `classification`, `retryable` and
`timeout_type`. It never keeps the URL, headers or the raw body.

**Observability.**
- `GET /metrics` (on the default namespace's unscoped scrape, with the other
  process-wide families) has `dw_invocable_carrier_deliveries_total{carrier,result}`.
  It counts each HTTP delivery by carrier name and result class:
  `succeeded`, `failed`, `retried`, or a failure reason without its
  `invocable_carrier_` prefix. Labels come from the configuration and a
  fixed list, so the series stay bounded.
- Each finished dispatch writes one JSON line to stderr,
  `{"event":"invocable_carrier_dispatch", ...}`. It holds the carrier name,
  call id, namespace, result, HTTP status, delivery count and duration. It
  has no URL, query string, header, body or secret.

**Dependencies.** The HTTP client uses crates already in `Cargo.lock`:
`hyper` (gaining its `client` feature), `hyper-util`, `http-body-util`,
`bytes`, `rustls`, `rustls-pki-types` and `webpki-roots`, which `sqlx`'s
TLS already locks at the patched versions `cargo_lock_trust_test.py`
requires. One direct dependency is new, `tokio-rustls`. It is the rustls
project's async adapter, depends only on `rustls` and `tokio`, and is built
with `default-features = false` and the `ring` provider. hyper's `client`
feature adds two small crates to the lock, `want` and `try-lock`, both from
hyper's author. The repository has no `cargo-deny` configuration; its policy
is the justification comment on each dependency in `Cargo.toml` and the
patched-version floors in `tests/Unit/Support/cargo_lock_trust_test.py`. A higher-level client
such as `reqwest` was not used: it brings its own connection pool, DNS
resolution and redirect policy. The guard would have to override each of
them, and each is a place where a checked address could be swapped.

**Not advertised.** `invocable_carrier_contract` stays `false` in cluster
info. That manifest describes the PHP Server's external-executor mappings on
activity polls (`DW_EXTERNAL_EXECUTOR_CONFIG_PATH`), which Native still
refuses. `capabilities.nexus` and the Nexus contract are unchanged.

### What runs

- **Resolution at admission.** In the admitting transaction, both paths
  resolve the binding's carrier against the configuration and the call's
  target namespace.
  - **Configured.** The call is stamped as the engine stamps it
    (`carrier_request_id`, `carrier_endpoint`, `carrier_handler`, `carrier`),
    except that the carrier request id is always a fresh ULID. It is the
    idempotency key, so a binding's fixed `carrier_request_id` would let a
    carrier answer every call with the first call's result.
    It records `service_call_dispatch` (kind `invocable_http`, the carrier,
    the handler and the request) and stays `accepted`.
  - **Not configured.** The authored path fails with
    `invocable_carrier_unavailable`. The client path stamps the call and
    leaves it `accepted`, as before.
- **The request** is a `POST` of an `external-task-input` `activity_task`
  envelope (`Content-Type:
  application/vnd.durable-workflow.external-task-input+json`):
  - `task`: `id`, `activity_attempt_id` and `idempotency_key` are the
    carrier request id, and `attempt` is the delivery number. `handler` is
    the binding's `carrier_handler`, `handler` or `handler_name`, else the
    operation's `handler_target_reference`, else the operation name.
    `task_queue` is the binding's `task_queue` or `queue`, else `default`.
    `connection` is the request's `connection`.
  - `workflow`: the caller's instance and run, or `service-call:{id}` and
    the call id for a client call without a caller.
  - `lease`: the Server id, the delivery's expiry, and the call's show route
    as `heartbeat_endpoint`, because a carrier has no heartbeat.
  - `deadlines`: `start_to_close` is the delivery's expiry, and
    `schedule_to_close` is the call's deadline when it has one.
  - `payloads.arguments`: the request as a codec-tagged envelope, or null.
  - `headers`: `{}`.
  - `service_call`: an additive member with the call id, target namespace,
    names, and the caller's namespace and ids.
- **The response** is read as an `external-task-result` envelope for this
  task (`InvocableCarrierResultMapper::map`).
  - **`succeeded`** completes the call. Its `result.payload` (`avro` codec,
    base64 blob, at most `DW_MAX_PAYLOAD_BYTES` once decoded) becomes the
    call's result envelope, and an absent payload becomes the codec's null.
  - **`failed`** fails the call as above.
- **The client path** waits for the dispatch when the call waits for
  completion: a sync operation, or `wait_for: completed`. It then answers
  with the closed call. Otherwise the dispatch runs off the request, and the
  answer is the `accepted` call.

Tested on every backend in `tests/execution/carrier_service_calls.rs`. The
URL and address rules, and DNS rebinding through a redirect, are unit tests
in `invocable_http.rs`.

## How the caller resumes

The engine's `serviceOperationEventIsWorkflowVisible` decides whether the
caller resumes at admission. Native follows it:
- **Terminal admission event.** A refusal, unknown target, handler failure
  or past deadline gives the caller its next turn at once.
- **`ServiceCallStarted`.** The caller resumes at admission when the command
  asked for `wait_for: accepted` or `mode_override: async`, or when the
  call's mode is async. In that case Native records no terminal event later,
  as `ServiceCallWorkflowDelivery::enqueue` skips such calls. The SDK
  resolves the call from `ServiceCallStarted`, with the call id and no
  result.
- **Otherwise** the caller waits. It has no workflow task until the call
  closes.

At admission, the turn uses the completion's start-turn slot, which a child
started with `await: started` also uses. `child_start_turn` then creates one
task after the batch, unless a ready task already replays the run.

At close, `deliver_service_call` runs only when all of these hold:
- the call is terminal;
- it was authored (its metadata has `workflow_sequence`);
- its caller is still its instance's open current run.

It appends the terminal event at each sequence that admitted the call and
waits for it. It then resumes the caller as a child's close resumes a
parent: it reuses a ready workflow task, or creates one with
`resume_source_kind: service_call`, `service_call_id`, `workflow_event_type`
and `workflow_sequence`.

With logical workflow turns, a worker that negotiates
`command_outcome_turn_inputs` (Server #1906) gets the outcome event named by
such a task as the recorded input of the turn it claims. The input names the
turn an SDK would infer: the first turn that starts at or after the outcome.
Without the capability, or when another ready task carries the outcome,
nothing is recorded, as in 3.64.0, and the SDK infers the turn.

Delivery runs from every path that closes a call:
- the linked run's close;
- deadline expiry (the repair pass, `expire_service_call`, and the lazy
  expiry on show, cancel and replay, `reconcile_service_call`);
- an operator's cancel of the call.

A closed caller receives nothing. A call that continues past its caller's
close stays as it is, as in the engine.

## Cancellation and deadlines

- **Deadline.** The operation's `deadline_policy` is stamped at admission
  (`dw_service_call_deadlines`), as on the client path. Expiry fails the call
  with `timed_out` and `ServiceCallTimedOut`. The caller gets one
  `ServiceCallFailed`. The target is not cancelled, and its later close
  changes nothing.
- **Hard cancel or terminate of the caller.** The engine does not touch the
  call. Native does the same: the call and target continue, and the closed
  caller receives nothing.

### Operator cancel of a call (slice 5)

`cancelCall` (`DefaultServiceControlPlane.php:387`), on the client path's
cancel route, for any call:

- A call that is closed or past its deadline answers `409
  service_call_terminal`, and one whose policy forbids cancel `409
  cancellation_not_allowed`, as before.
- **Without propagation** the call becomes `cancelled`
  (`cancelled_by_request`), the caller gets `ServiceCallCancelled`, and the
  target keeps running.
- **With propagation** (`cancellation_policy.propagate_to_linked_workflow:
  true` and a linked instance), the linked workflow is cancelled first, as
  `DefaultWorkflowControlPlane::cancel` cancels it: a hard cancel of the
  instance's current run in the target namespace, with the request's
  `reason`, else `service_call_cancelled`, under the control-plane command
  context. Native runs it through `close_workflow_in`, the transition the
  cancel route uses, in the call's transaction. Before slice 5 this answered
  501.
  - The target's close closes the call as `LinkedServiceCallCloser` maps a
    `WorkflowCancelled` (`cancelled`), and its caller receives
    `ServiceCallCancelled` at the call's sequence with a workflow task, once.
  - The cancel's public result (`publicResult`: the cancel response with
    `accepted`, `workflow_instance_id`, `workflow_command_id`,
    `command_reason`, `reason` and `status`, without payloads) is recorded as
    `metadata.linked_cancel`.
  - The call is then read again. If the target's close closed it, the cancel
    is accepted when the call is `cancelled`, and one the close failed
    answers `409 service_call_terminal`, as in the engine. A target that was
    already closed, or is missing, records its refusal in `linked_cancel`,
    and the call is cancelled by request.
  - The call follows its target's continue-as-new (below), so the cancel
    reaches the instance's current run.

### Continue-as-new of the target (slice 5)

`LinkedServiceCallCloser::advanceForContinuation` (line 327) runs for every
`WorkflowContinuedAsNew` the engine records. Native runs it in
`continue_run`, in the continue-as-new's transaction, right after the
predecessor's `WorkflowContinuedAsNew`:

- Each open (`pending`, `accepted`, `started`) `workflow_run` call linked to
  the continued run, in its namespace and instance, moves to the successor:
  `linked_workflow_run_id` and `resolved_target_reference` become the new
  run, and the metadata records `linked_initial_workflow_run_id` (the first
  run, kept across hops) and `linked_continuation_event_id`.
- A call already past its deadline times out instead, and its caller
  receives `ServiceCallFailed`.
- The successor's close then closes the call, and the caller resumes with
  its outcome, as for the first run.
- `activity_execution` calls stay with their host run, and `workflow_update`
  calls follow their update, as in the engine.
- The control plane's start record (`metadata.control_plane`) still names
  the first run, so a moved call no longer carries a cooperative
  cancellation (`nexus_cancellation_target_not_created_by_call`), as in the
  engine.

The engine also walks up to 32 continuations at a time when it reconciles a
call a pass missed (`reconcile`, `repairDue`). Native moves the call in the
continuation's own transaction, so there is nothing to catch up for its own
calls. Takeover still refuses a PHP source with an open `workflow_run` call
(`upgrade_source_service_calls_workflow_bound_open`): Native has no repair
pass for a close or continuation PHP missed, and takeover does not carry
calls into Native yet (Server #794).

### Cooperative cancellation of a caller (slice 5)

The engine supports it for one kind of call only: a sync call that waits for
completion and started its target as a new run under a policy that allows
cancel and propagates it (`ServiceCallCancellationOrigin`). Native does the
same.

**Request** (`POST /api/workflows/{id}/request-cancellation`). Before any
write, after the run-not-active check, the Server's
`NexusCooperativeCancellationPolicy::requestUnavailable` runs for a caller
with an open sync call that waits for completion (a `ServiceCallStarted`
without a terminal event at its sequence). The request is refused, with
nothing written, when:

- the call cannot carry it (`ServiceOperationCancellation::unsupportedReason`):
  - `nexus_cancellation_binding_or_policy_not_supported`: not a
    `workflow_run` binding, or its policy lacks `allow_cancel: true` and
    `propagate_to_linked_workflow: true`;
  - `nexus_cancellation_owner_target_mismatch`: the call's caller or target
    ids differ from the runs;
  - `nexus_cancellation_original_admission_missing`: no sync,
    completion-waiting admission names the call;
  - `nexus_cancellation_target_not_created_by_call`: the call did not start
    the run it links (`control_plane.outcome: started_new`);
  - `nexus_cancellation_target_root_conflict`: the open target already has
    a request under another root;
  - `nexus_cancellation_owner_unavailable`: the target run or instance is
    missing, or the target is open but no longer its instance's current run;
- the open target cannot take it (`targetUnavailable`): a live claim
  without cooperative cancellation (`target_active_claim_cancellation_not_supported`)
  or without a fresh registration (`target_active_claim_incarnation_unavailable`),
  or, with no claim, no fresh worker on its queue for its type, build and
  pinned definition (`target_matching_worker_unavailable`, retryable) or none
  of those that advertises `cooperative_cancellation`, and
  `nexus_cooperative_cancellation` when the target waits on a call of its own
  (`target_worker_cancellation_not_supported`);
- the caller cannot take the delivery: a live claim without
  `nexus_cooperative_cancellation` (`active_claim_nexus_cancellation`), or,
  with no claim, no fresh worker for its type and build that advertises both
  capabilities (`capable_workflow_worker_unavailable`).

The refusal is `409 nexus_cooperative_cancellation_not_supported`, or `503
nexus_cooperative_cancellation_temporarily_unavailable` with `retryable:
true` when only a target worker is missing. The body has the Server's
fields: `required_capabilities`, `minimum_protocol_version`, `call_kind:
service_operation`, `service_call` (sequence, id, names and binding kind),
`unavailable`, `active_claims`, `available_workers`, and `target` for a
target refusal, and the Server's `message`.

A cascaded request (a parent's child cascade, a parent-close policy, a scope,
or this slice's request to a target) runs `unsupportedReason` with the
incoming root, as `WorkflowStub::recordCancellationRequest` does. A refusal
records a rejected `request_cancellation` command with reason
`nexus_cooperative_cancellation_not_supported` and the diagnostic as its
payload.

**Delivery** (`call_kind: service_operation`). The worker delivers the
request at the call's sequence, as for any other call:

- A claim without `nexus_cooperative_cancellation` answers `409
  nexus_cooperative_cancellation_not_supported` with `unavailable:
  [active_claim_nexus_cancellation]`, as the Server's controller does.
- `validateCallBoundary`: the step at the sequence must be a service call
  (`ServiceCallStarted` and its terminal events), and one that resolved
  before the request is not eligible. The next sequence, not yet authored,
  takes the delivery at once.
- `ServiceOperationCancellation::prepare`: the target is asked to cancel as
  `attemptRequestCancellationFromServiceCall` asks it, with the caller's
  context as a descendant (`forDescendant`): the root's request, reason,
  requester, source, request time and cleanup deadline, with the target
  appended to the lineage. The target's request is a run-targeted PHP API
  command, as a child cascade's is, and it creates a workflow task for the
  target when none is open. A target that already holds a request under the
  same root keeps it. A refused request (another root, a closed run, a call
  of its own it cannot carry) refuses the delivery with
  `nexus_cancellation_target_request_refused:<reason>`.
- The delivery then waits: it answers `200` with `delivered: false`, reason
  `cancellation_waiting_for_service_operation` and `claim_released: true`.
  The claim is released, the run waits, and the released task records
  `cancellation_service_wait` (request, root, deadline, sequence, call and
  target).
- When the target closes, its close closes the call, and the caller
  receives the call's terminal event with a workflow task, as for any close.
  Its next delivery at the same sequence finds the target and the call
  closed and records `CooperativeCancellationDelivered`. A retried delivery
  replays it.
- `validateBoundary`: while a delivery is held for a call, a delivery for
  the same request elsewhere answers `cancellation_wait_boundary_mismatch`,
  one under a changed context `cancellation_wait_context_mismatch`, and one
  whose call no longer links the recorded target
  `cancellation_wait_target_mismatch`.

**Scopes.** An authored call cannot be a cancellation-scope member. The
engine's normalizer accepts `cancellation_scope_id` only on
`schedule_activity`, `start_timer`, `start_child_workflow`,
`open_signal_wait` and `open_condition_wait`, so a scope can never hold a
service call. Native's scope guard already refuses one, with `409
invalid_cancellation_scope_command` before anything is written; slice 5
keeps that. A call made inside a scope is a root member: the scope's
cancellation does not reach it, and a root delivery does.

**Groups and selections.** A service call is never a parallel-group or
selection member, as in the engine. A selection-handle delivery that names
a lone call is a delivery at that call (see "Slice 8: a service call under
a group or selection-handle delivery"). Through slice 7 it answered
`cancellation_delivery_sequence_mismatch`.

**Not covered.** The run debug view's cancellation cascade does not follow a
service call, as the engine's `CancellationCascadeView` does not (see
"Slice 8"). The Server's replay gate for a run that needs the Nexus
capability (`WorkflowReplayEligibility`) is applied to polls in slice 6
(see "Slice 6").

## Idempotency and cold replay

Exactly one invocation holds on every path:
- **Cancellation.** A propagated cancel and a cooperative request each
  write in one transaction. A repeated operator cancel finds the call closed
  (`service_call_terminal`) and cancels nothing more. A repeated cooperative
  delivery while the call is open finds the target's request under the same
  root and keeps it, and one after the delivery replays the recorded
  `CooperativeCancellationDelivered`. None of them writes caller history a
  cold replay does not already read: the caller's events are the call's
  terminal event and the delivery, at the same sequences.
- **A retried completion** replays the task's recorded receipt
  (`duplicate_receipt`). It never reaches the command arm, so no second call
  or target is admitted.
- **Each call has one key.** The key is the command's `idempotency_key` (both
  SDKs always send one), else the engine's default,
  `workflow-service-operation:{instance}:{run}:{sequence}`.
- **Repeated key.** A later command with the same key, from the same caller
  run and catalog operation, reuses the call (`keyed_service_call`): Native
  records an admission event for it and starts nothing. Another caller's
  repeat, or a repeat the current policy refuses, answers `403
  service_operation_forbidden` and writes nothing.
- **Cold replay.** A worker that replays the caller from scratch reads
  `ServiceCallStarted` and the terminal event at the same sequence. It does
  not author the command again.
- **Sequence counter.** `authored_sequence` counts service-call events, so
  the next command after a call takes the next sequence.

## What to advertise

Slice 6 advertises the feature, because an authored call to any registered
operation now either runs or fails as a typed failure, and never loops on a
501:

- **`start_service_operation`** in
  `worker_protocol.server_capabilities.supported_workflow_task_commands`, on
  cluster info and on every worker-plane answer. This opens the PHP SDK's
  guard (`service_operations_unavailable`) and Python's
  (`ServiceOperationsUnavailable`).
- **`nexus_cooperative_cancellation: true`** and
  **`nexus_cooperative_cancellation_binding_kinds: ["workflow_run"]`** in the
  same server capabilities, as the PHP Server's
  `WorkerProtocol::serverCapabilities` published them
  (`NexusCooperativeCancellationPolicy::serverSupported`).
- **`capabilities.nexus: true`**, with the `native_unqualified` entry
  removed, and **`nexus_contract`** in cluster info: the PHP Server's
  `NexusContract::manifest`, member for member, except
  `host_runner_contract`, which names
  `scripts/conformance/native-sdk-published-artifacts.sh --scope nexus` and
  its `nexus-result.json`, keeps the PHP-stack runner as `retired_runner`,
  and lists the native runners. The bundled document is
  `src/runtime/nexus-contract.v2.json`.

## Slices, in order

1. **The command, history, caller resume and the `workflow_run` binding**
   (this PR):
   - command validation and authority;
   - admission at the boundary with idempotent reuse;
   - the target start and the linked-run close;
   - admission and terminal events with caller resume;
   - deadline and operator-cancel delivery.

   Tested on every backend in `tests/execution/authored_service_calls.rs`.
2. **Workflow-bound handlers on both paths** (done, see "Slice 2" above).
   - `signal_workflow` completes on delivery.
   - `update_workflow` closes with the update's outcome, as
     `LinkedServiceCallCloser` does for updates; one with a validator is
     validated after commit.
   - `query_workflow` runs its query after commit and completes with the
     answer.
   - The client path runs all four workflow kinds, including
     `workflow_run`, through the same handlers.

   Tested on every backend in `tests/execution/workflow_service_calls.rs`.
3. **`activity_execution`** (done, see "Slice 3" above). The activity runs
   as a standalone activity in the target namespace, and its host run's
   close closes the call, on both paths.

   Tested on every backend in `tests/execution/activity_service_calls.rs`.
4. **Invocable carrier execution** (done, see "Slice 4: invocable carrier
   execution"). An `invocable_http` binding that names an operator-configured
   carrier is sent its `external-task-input` envelope after commit, and the
   carrier's result envelope closes the call, on both paths. The egress
   guard, limits and secrets follow the security design there.
   `invocable_carrier_contract` stays unpublished.

   Tested on every backend in `tests/execution/carrier_service_calls.rs`.
5. **Cancellation and continuation** (done, see "Cancellation and
   deadlines").
   - The cooperative-cancellation rule for open sync calls, and propagation
     to a target this call started.
   - Linked-workflow propagation on operator cancel, which answered 501.
   - Moving an open `workflow_run` call to the target's continue-as-new
     successor.

   Tested on every backend in `tests/execution/service_call_cancellation.rs`.
6. **Contract and flip** (done, see "Slice 6" below).
   - Advertise `start_service_operation` and `nexus_cooperative_cancellation`,
     and publish `nexus_contract` with `capabilities.nexus: true`.
   - Apply the Server's replay gate (`WorkflowReplayEligibility`) to polls.
   - Give issued-activity bindings, invocable carriers and external request
     payloads typed failures instead of 501.
   - Lift the options slice 1 refused.
   - Turn the conformance script's authored-caller checks into execution
     checks for the four PHP/Python pairs.
   - The docs site caution is removed after the Native release that ships
     this.

   Tested on every backend in `tests/execution/nexus_contract.rs`.
7. **Request payloads stored by reference** (done, see "Slice 7: request
   payloads stored by reference"). Read in the caller's namespace, copied into
   the target namespace for a started run or scheduled activity, and inline
   for a signal, update, query or carrier, on both paths.

   Tested on every backend in
   `tests/execution/external_payloads/service_calls.rs`.
8. **A service call under a group or selection-handle delivery** (done, see
   "Slice 8: a service call under a group or selection-handle delivery").
   A selection handle over a lone call is delivered at the call. A call
   stays refused as a group, selection or scope member.

   Tested on every backend in `tests/execution/service_call_cancellation.rs`.

## Slice 6: the contract and the flip

### The replay gate

The PHP Server's `WorkflowReplayEligibility::allows` refuses a run with a
cooperative cancellation request to a worker without cooperative
cancellation, and, when `NexusCooperativeCancellationPolicy::
requiresCapabilityForReplay` holds, to one without
`nexus_cooperative_cancellation`. Native already applied the first clause
(`task_eligibility`, `definition_routing::replay_eligible`); slice 6 adds the
second to both, so the workflow task poll, the cross-kind and carried polls,
the definition-routing peers and the run diagnostics all apply it.

`requiresCapabilityForReplay` holds for a run that holds a request and:
- recorded a `CooperativeCancellationDelivered` at a service call
  (`call_kind: service_operation`); or
- has a `ServiceCallStarted` for a sync call that waits for completion and
  either has no terminal event at its sequence, or resolved after the
  request's `CooperativeCancellationRequested` while no delivery is
  recorded yet.

A worker that registered before the advertisement, or an SDK that does not
declare the capability, is therefore never offered such a task, so it cannot
claim it and fail on a delivery it cannot replay.

**Cost.** The check runs only for a workflow task of a run whose row holds
`cancellation_request_command_id`, and only when the polling worker lacks the
capability; the capability test is in memory. Then it is one read of the
run's service-call and cooperative cancellation events
(`REPLAY_EVENTS_SQL`, on the run index). Every other claim reads nothing
more.

### Typed failures instead of 501

What Native admits but cannot run is admitted at its boundary, like any
call, and then fails as a handler failure (`handler_failed`, one attempt)
with a typed reason. The caller receives `ServiceCallFailed` at the command's
sequence with that reason as `exception_type`, and resumes at once:

| Reason | When |
| --- | --- |
| `invocable_carrier_unavailable` | An `invocable_http` operation whose binding names no carrier the operator configured (`DW_INVOCABLE_CARRIERS_PATH`) for the target namespace. A configured carrier is sent the request (slice 4). |
| `issued_activity_unavailable` | An `activity_execution` binding that names an `activity_execution_id` or an owning workflow, which nothing runs for a workflow caller. |

A `request_payload` stored by reference (`{codec, external_payload}`) failed
with `external_request_payload_unsupported` through slice 6. Slice 7 carries
it, and its typed failures are listed there.

A boundary refusal still wins: a forbidden or throttled call fails with its
refusal reason instead. A provider `external_storage` reference is refused
with `422 external_payload_unsupported`, as on every other command payload.

### The options

| Option | Native |
| --- | --- |
| `service_call_id` | Reattaches a call (`existingCall` in the target namespace): the caller's own call through the same operation, under the current policy and its own key, is recorded again at this sequence and nothing starts. Another caller's call, or another key, answers `403 service_operation_forbidden`. No call answers `ServiceCallFailed` with `service_call_not_found`, and nothing is written. Without `idempotency_key`, no default key is derived, as in the engine. |
| `labels`, `memo`, `search_attributes` | A `workflow_run` target's start options, the binding's first (`workflowStartOptions`): the target's `visibility_labels` on its run, instance, `StartAccepted` and `WorkflowStarted`, its memo and its search attributes, validated in the target namespace. A refused memo or search attribute fails the call as `workflow_start_exception`. The client execute path passes them too. |
| `duplicate_start_policy` | `return_existing_active` starts the binding's instance with `use-existing`, so a running instance is linked (`control_plane.outcome: returned_existing_active`) instead of refused; `reject_duplicate`, the default, fails the call with `instance_already_started`. |
| `request_payload_reference` | The call's `input_payload_reference`. |
| `target_workflow_run_id` | Accepted. As in the engine, no handler reads it; the SDKs compare it on replay. |

Slice 6 did not lift a request payload stored by reference, because
Native's external payload registry is per namespace. Slice 7 carries it: see
"Slice 7: request payloads stored by reference".

### Conformance

`native-sdk-published-artifacts.sh --scope nexus` reads the worker protocol
of the image under test. When it lists `start_service_operation`, the scope
checks `capabilities.nexus`, `nexus_contract` and the Nexus cooperative
cancellation, then runs one authored call for each caller and service pair:
PHP→PHP, PHP→Python, Python→PHP and Python→Python. The service is an
`activity_execution` operation in `billing` whose activity the service
runtime's worker runs. For each pair the caller's worker is SIGKILLed once the
call is admitted, the service then runs it, and a fresh caller worker replays
the run from its history and completes with the service's result. The checks
are: one `ServiceCallStarted` and one `ServiceCallCompleted` for one call, one
caller-history row, and exactly one service invocation, counted from the
service workers' logs. An image that does not list the command is still
checked for its explicit refusal.

## Slice 7: request payloads stored by reference

Server #1746. A `start_service_operation` whose `request_payload` is stored
by reference (`{codec, external_payload}`), and a client `execute` whose
`arguments` are, now run. Through slice 6 both failed with
`external_request_payload_unsupported`.

### What the engine does

`DefaultServiceControlPlane::workflowCommandOptions` resolves the request
with `ExternalPayloads::resolveStoredPayload` and hands the target its bytes,
and the target stores them as it stores any input:
`ExternalPayloads::externalizeForNamespace`, under the target namespace's
policy, threshold and quota. A signal, update or query handler reads the
values. The engine has one payload store, so the caller's reference and the
target's are the same object store under different policies.

Native's external payload registry is per namespace. A reference is read
only in the namespace that registered it (`external_payload_for_fetch` reads
`WHERE id AND namespace`), so a caller's reference cannot be handed to the
target's workers. Native therefore does what the engine does in two steps it
can keep apart: read the bytes in the caller's namespace, then store them
again under the target namespace's policy.

### Each handler kind

| Handler kind | Request | Why |
| --- | --- | --- |
| `workflow_run` (`start_workflow`) | **Stored**: copied into the target namespace's storage when its enabled policy keeps a value of this size by reference (above its threshold, or above the inline limit); otherwise inline. The started run's arguments hold the copy. | The request becomes the run's durable input, as in `externalizeForNamespace`. |
| `activity_execution` (a running activity) | **Stored**, as for `workflow_run`. The scheduled activity's arguments hold the copy. | The request becomes the activity's durable input. |
| `workflow_signal` | **Inline**, within `DW_MAX_PAYLOAD_BYTES`. | The handler writes a signal record. The target's apply path already stores a large signal by reference (Server #979) under the target's own policy. |
| `workflow_update` | **Inline**, within `DW_MAX_PAYLOAD_BYTES`. | The update's arguments are read by the target's validator and worker in the same turn. |
| `workflow_query` | **Inline**, within `DW_MAX_PAYLOAD_BYTES`. | A query answers after commit and keeps nothing. |
| `invocable_http` (carrier) | **Inline**: the `external-task-input` envelope's `payloads.arguments` is `{codec, blob}`. | Reading a reference would need the Server's payload route and a credential, which the slice 4 security design keeps from the carrier. No reference, storage URI or storage credential is sent. |

The copy keeps the request's codec, size and SHA-256. It is registered in
the target namespace with a fresh `ep_` id, under the target's storage
binding and quota (`external_payload_namespace_bytes` and `_objects`), and
starts unclaimed, with the abandoned-upload expiry. The registry is
content-addressed per namespace, so bytes the target already holds reuse its
registration and object.

### Order of work

A storage read or write cannot run inside the caller's completion
transaction (one SQLite writer, and a snapshot holds a storage worker), so
the request is prepared first:

1. Before the completion opens its transaction, for each
   `start_service_operation` whose request is stored by reference, the
   envelope's shape is checked as on every command payload (a malformed
   envelope or reference answers `422 external_payload_unsupported` and
   nothing is written). A command with `service_call_id`, or whose key
   already names a call, reattaches and reads nothing.
2. The operation's handler kind is read (`service_request_plan`), and the
   reference is read and verified in the **caller's** namespace.
3. For a stored kind whose target keeps the value by reference, the bytes
   are copied into the target namespace (`copy_into`). Otherwise, within the
   inline limit, the blob is kept for the handler.
4. In the transaction, the caller's reference is claimed with the caller's
   history, which records it in `ServiceCallStarted`. The handler is given
   the copy or the blob. When the call's target holds the copy (a run it
   started new, or the activity it scheduled), the copy is claimed in the
   same transaction and the call records `request_payload_copy`
   (`namespace`, `reference_id`, `size_bytes`) in its server-owned
   metadata.
5. If the operation changed between steps 2 and 4, the completion is
   refused with a retryable `503 external_payload_unavailable`, and the
   retry prepares again.

On the client path the request's namespace is the operation's namespace,
as in the engine ("caller_namespace is a policy identity, not a storage
authority"). A stored kind holds the reference itself, claimed when the
target holds it; an inline kind takes the bytes. A reference the request's
namespace cannot read is refused as the transport refuses any (for example
`404 external_payload_not_found`) before anything is written.

### Failures

What the caller's reference cannot be read for, and what the handler cannot
take, fails the call at admission like the slice 6 typed failures
(`handler_failed`, one attempt), and the caller resumes at once:

| Reason | When |
| --- | --- |
| `external_request_payload_not_found` | No such reference in the caller's namespace, or it expired. Another namespace's reference reads the same, and is not named in the message. |
| `external_request_payload_integrity_mismatch` | The reference's codec, size or SHA-256 does not match its registration, or the stored bytes do not match it. |
| `external_request_payload_unreadable` | The caller namespace's storage refused the read, or the binding the reference was stored under is unavailable. |
| `external_request_payload_too_large` | An inline kind's request is above `DW_MAX_PAYLOAD_BYTES`. |
| `external_request_payload_target_storage_unavailable` | A stored kind's request is above `DW_MAX_PAYLOAD_BYTES` and the target namespace has no enabled storage, or the target's storage refused the copy. |
| `external_request_payload_target_quota_exceeded` | The copy would exceed the target namespace's external payload quota. |

A transient storage outage (`503`) is a retryable refusal of the
completion instead: nothing is recorded, and the retry prepares again.
Messages never carry a storage URI.

### No leak across namespaces

- The caller's reference is read only with the caller's namespace. A
  reference registered by any other namespace, the target included, is not
  found, is not claimed, and is not named in the failure.
- The copy is registered and readable only in the target namespace; the
  caller's namespace cannot fetch it.
- A copy is written only for a call that passed the caller's authority
  checks against the target, so a caller cannot spend another namespace's
  quota without being allowed to call it.

### Replay safety

- A retried completion replays its receipt and prepares nothing new. A
  completion retried before its receipt (for example after a crash)
  prepares again: the copy finds the first copy's registration (content
  addressed per namespace), and the call is reused by its idempotency key,
  so it starts nothing and copies nothing more.
- Cold replay reads the caller's history, which holds the caller's own
  reference. It reads no storage, so it keeps one call, one target and one
  copy.
- A copy no call claimed (a call refused at its boundary, a start that
  linked an existing run, a crash before commit) expires as an abandoned
  upload.

Tested on every backend in `tests/execution/external_payloads/service_calls.rs`
and `tests/execution/nexus_contract.rs`.

## Slice 8: a service call under a group or selection-handle delivery

Server #1746. Cooperative cancellation reaches a timer, an activity or a
child as a member of a parallel group (`call_kind: parallel`) or of a
selection handle (`call_kind: selection_handle`, with `operation_sequence`
and `operation_sequence_span`). This slice settles where a service call
stands. Engine references are to `durable-workflow/workflow` `4f14586`.

### What the engine allows

- **No group or selection membership.** The normalizer accepts parallel
  and selection metadata (`parallel_group_*`, `selection_member_*`) only on
  `schedule_activity`, `start_timer`, `start_child_workflow`,
  `open_condition_wait` and `open_signal_wait`
  (`WorkflowCommandNormalizer::PARALLEL_COMMAND_LEAF_KINDS`,
  `assertParallelMetadataScope`). `selection_member_kind` and
  `cancel_selection_operation`'s `operation_kind` have no service kind.
  Native's completion rules already refuse the metadata on
  `start_service_operation` with the same 422, and keep doing so.
- **Spans.** A `parallel` boundary, or a selection handle over more than one
  sequence, needs every member's group path (`parallelEligibility`). A
  service call has none, so a span that covers one is
  `cancellation_delivery_shape_mismatch`. Native's `parallel_members`
  already answers that, unchanged.
- **A handle over one sequence.** `validateCallBoundary` reads the kind with
  `callKindAt`, which maps `ServiceCallStarted` (and the 1.21
  `ServiceOperationScheduled`) to `service_operation`. A handle whose
  `operation_sequence` names a lone service call is therefore accepted,
  unless the call resolved before the request
  (`cancellation_delivery_not_eligible`). `deliverPortableCancellation` then
  runs `cancelOpenWaitAtSequence` for a `service_operation`, which is
  `ServiceOperationCancellation::prepare`: a closed call and target take the
  delivery at once, and an open target is asked to cancel while the delivery
  waits with `cancellation_service_wait`. The recorded
  `CooperativeCancellationDelivered` keeps the handle's `call_kind`,
  `sequence` and operation range.
- **Scopes.** Unchanged from slice 5: a call is never a scope member.

### What the SDKs author

None of the four SDKs can make a service call a group member, a selection
candidate, a scope member, or the target of a `selection_handle` or
`parallel` delivery. Each sends `call_kind: service_operation` only, at a
sequential sync call that waits for completion:

| SDK | Guard | Replay of a handle or span over a call |
| --- | --- | --- |
| Go `f86af24` | `All` refuses a service future, a parallel branch's context has no service runtime, and `Select` has no service pair (`workflow/future.go`, `workflow/selection.go`, `workflow/service_operation.go`). A scope refuses a service call. | `selection_handle` is an unsupported boundary, and a `parallel` span does not match its group (`worker/workflow_cancellation_replay.go`). |
| PHP `320a36e` | `serviceOperation` throws `service_operation_authoring_not_supported` inside a group, a selection or a non-root scope (`Worker/WorkflowContext.php`). | `cooperative_cancellation_boundary_mismatch` (`Worker/Replayer.php`). |
| Python `c11a498` | A Nexus call in a group or selection raises `TypeError` (`workflow.py`, `_parallel_leaf_kind`). No scope id is sent on the command. | `NonDeterministicReplayError`. |
| Rust `d03f592` | `ParallelOperation` has no service variant, and a non-root scope answers `CancellationScopeExecutionUnavailable` (`nexus.rs`). | `cooperative_cancellation_call_mismatch` or `command_mismatch`. |

So no conformance shape exists for this slice: only a raw worker-protocol
client can send a handle over a call. Native still follows the engine there,
because a 409 for a boundary the engine accepts would be a parity gap.

### What Native does

A `selection_handle` delivery whose `operation_sequence_span` is 1 and whose
operation is a service call:

1. **Boundary.** The handle must be awaited at the next sequence, over an
   earlier authored sequence, as for any handle. The member's kind is read
   as `callKindAt` reads it: `ServiceCallStarted` or
   `ServiceOperationScheduled` at the sequence is `service_operation`. A call
   that resolved before the request is `cancellation_delivery_not_eligible`.
2. **Prepare.** The member is prepared by the code that prepares a
   `service_operation` delivery: a call that already closed takes the
   delivery at once; an open target that the call started under a
   propagating policy is asked to cancel under the caller's root request and
   budget; a call that cannot carry it is refused with `409` and its
   `nexus_cancellation_*` reason, with nothing written.
3. **Wait.** While the target is open, the delivery answers `200` with
   `delivered: false`, reason `cancellation_waiting_for_service_operation`
   and `claim_released: true`, the engine's reason for a held service wait.
   The released task's `cancellation_service_wait` holds the member's
   sequence, call and target, as in slice 5, and also the handle it was held
   for: `boundary: {sequence, call_kind: "selection_handle",
   operation_sequence, operation_sequence_span}`.
4. **Resume.** The target's close closes the call and gives the caller a
   workflow task, as for any close. The next delivery at the same handle
   passes the held boundary, finds the call closed and records
   `CooperativeCancellationDelivered` with `call_kind: selection_handle`,
   the handle's `sequence` and its operation range. A retried delivery
   replays it.
5. **Held boundary.** While a wait holds a handle, a delivery at any other
   boundary, including `service_operation` at the member's sequence,
   answers `cancellation_wait_boundary_mismatch`. One under a changed
   context answers `cancellation_wait_context_mismatch`, and one whose call
   no longer links the recorded target `cancellation_wait_target_mismatch`.
   A wait held by a `service_operation` delivery keeps its slice 5 rule.

**Difference from the engine.** The engine's `cancellation_service_wait`
records only the member's sequence, and `ServiceOperationCancellation::
validateBoundary` then accepts only `call_kind: service_operation` there. Its
next delivery at the handle answers `cancellation_wait_boundary_mismatch`, so
the run cannot take the delivery and waits for its cleanup deadline. Native
binds the handle in the wait, as `ActivityCancellationWait::bindBoundary`
binds an activity wait, so the handle that started the wait finishes it.

**Capability.** The Server's claim guard and its replay gate name
`call_kind: service_operation` only (`CooperativeCancellationController`,
`NexusCooperativeCancellationPolicy::requiresCapabilityForReplay`), and
Native keeps both as they are. While a sync call is open, a run with a
request already goes only to a worker that declares
`nexus_cooperative_cancellation` (slice 6), so a claim that delivers at such
a handle has it.

**Exactly one invocation.** Preparation is the slice 5 code. A repeated
delivery while the target is open finds the target's request under the same
root and keeps it. The delivery writes one `CooperativeCancellationDelivered`,
and the caller's history holds only the call's terminal event and that
delivery. A cold replay reads the same events and authors nothing again.

### The debug view's cascade

Deferred. The run debug view's `cancellation_cascade` follows child calls and
links, as the engine's `CancellationCascadeView` does, and neither follows a
service call. The view shows only runs in the selected run's namespace
(`visibleRun`), and a call's target usually runs in another one. Following it
needs a decision on what a caller's viewer may see of the target namespace.
That is a read-authority design, not a delivery fix.

## Differences from the engine

- **Queries.** The engine runs a query inline (protocol 1.20) or schedules
  it after commit (1.21). Native always runs it after commit. An authored
  call that waits only for acceptance therefore resumes at admission without
  the answer, as on 1.21, and a query's admission event is
  `ServiceCallStarted` with status `accepted`.
- **Updates with a validator** run after commit, as above, where the engine
  would wait for the validator inside the caller's transaction.
- **Invocable carriers.** The engine stamps a carrier request id and sends
  nothing. Native sends the request to an operator-configured carrier, and
  its result envelope closes the call (slice 4).
- **Activities.** The engine stamps an activity call and runs nothing.
  Native runs the activity as a standalone activity, and its outcome closes
  the call. The call stays `accepted` while the activity runs. Native does
  not mark it `started` when a worker claims the activity, which keeps the
  activity claim path unchanged.

- **History shape.** Native records the inline (protocol 1.20) history:
  `ServiceCallStarted`, never `ServiceOperationScheduled`.
- **When the terminal event is written.** Native appends it when the call
  closes, not when the caller's resume task is claimed. The payload is the
  same.
- **Start retries.** A target start that fails is one attempt. Native does
  not retry a start inside the caller's completion.
- **Externally stored output.** A completed target whose output is stored
  externally reaches the caller as that reference. The engine re-stores it
  in the caller's namespace (`resultForCaller`).
- **Linked terminal event id.** `metadata.linked_terminal_event_id` is not
  stamped on the call.
- **Concurrency lease.** An authored call's lease lives until it expires, as
  an async client call's does.
- **Cooperative cancellation** (slice 5):
  - An open sync call with no linked target run refuses the request with
    `nexus_cancellation_owner_unavailable`. The engine accepts one still
    `accepted`, because its 1.21 scheduler cancels an undispatched call when
    its caller is cancelled (`caller_cancellation_requested`). Native runs
    every handler at admission and has no such scheduler, so such a
    delivery could never prepare.
  - A delivery at a call that already closed (for example by its deadline
    after the request) is delivered at once. The engine would ask an open
    target to cancel and then wait for a close the closed call never
    delivers.
  - A refused preparation answers `409` with the delivery body and the
    `nexus_cancellation_*` reason. The engine raises a `LogicException`.
  - The target's active-claim check reads a fresh registration of the
    claim's worker, not the registration incarnation's hash.
- **Propagated cancel.** The linked workflow's cancel and the call's update
  share one transaction. The engine commits the workflow cancel first.
- **Typed failures** (slice 6). An unconfigured invocable carrier operation
  and an issued activity binding fail the authored call at admission. The
  engine leaves both `accepted` until their deadline.
- **Request stored by reference** (slice 7). The engine resolves it and the
  target re-stores it under its own policy; Native copies it into the target
  namespace's storage for a started run or scheduled activity, and passes it
  inline to a signal, update, query or carrier. A reference the caller's
  namespace cannot read, or a request the target cannot take, fails the call
  at admission with a typed failure; the engine throws from the control
  plane. The copy is made before the caller's transaction, and one no call
  claims expires as an abandoned upload.
- **A selection handle over a call** (slice 8). The held wait binds the
  handle, so the handle's next delivery records the delivery. The engine's
  wait accepts only `call_kind: service_operation` at the call, so its run
  waits for its cleanup deadline.
- **An unknown `service_call_id`** records `ServiceCallFailed` with
  `status: failed` on its surface. The engine's surface has no status there.
