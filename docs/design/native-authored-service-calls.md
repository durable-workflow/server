# Native authored service calls

Design for [Server #1746](https://github.com/durable-workflow/server/issues/1746):
run a cross-namespace service call (Nexus) that workflow code makes. It
unblocks the PHP SDK's `WorkflowContext::serviceOperation`, the Python SDK's
`call_nexus_service` and `start_nexus_operation`, and the Go caller
([sdk-go#295](https://github.com/durable-workflow/sdk-go/issues/295)).

Native references are to `src/runtime/` on `main` at `74ef6c01`. Engine
references are to the published `durable-workflow/workflow` package at
`9f17394` (`src/V2/Support/`). SDK references are to sdk-php `608cabf` and
sdk-python `4a8580f`.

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
  activity, are still refused with `501` on the authored path before
  anything is written.
- Native does not advertise `start_service_operation` yet, and
  `capabilities.nexus` stays `false`. Both change only once every handler
  kind runs and caller cancellation is handled (slice 6).

## What exists

| Surface | Before this work | After slice 1 |
| --- | --- | --- |
| Client execute, describe and cancel (`service_calls.rs`) | Admission, idempotent replay, deadline expiry. `activity_execution` and `invocable_http` stay `accepted` with a stamped id. Workflow-bound kinds answer 501. | Unchanged, except that a cancel or expiry of an authored call now reaches its caller. |
| `start_service_operation` in `Runtime::complete` (`store.rs`) | `422 unsupported_workflow_command`, from the validation loop. | Validated, then applied by `apply_authored_service_call` (`authored_service_calls.rs`). |
| `workflow_run` binding | 501 on the client path. | Runs on the authored path. The client path still answers 501 until slice 2, which runs it there too. |
| `workflow_signal`, `workflow_update`, `workflow_query` bindings | 501 on both paths. | Slice 2: run on both paths through `service_call_handlers.rs`. |
| `activity_execution` binding | Client path: stays `accepted` with a stamped id. Authored path: 501. | Slice 3: runs on both paths through `service_call_activities.rs`. |
| Caller history | No `ServiceCall*` events are ever written. | `ServiceCallStarted` / `ServiceCallFailed` at admission, then `ServiceCallCompleted` / `ServiceCallFailed` / `ServiceCallCancelled`. |
| Linked-run close (`LinkedServiceCallCloser`) | None. The repair report says so (`repair_pass.rs`). | `resolve_child` closes the calls the closing run is the started target of. |
| Advertised | `capabilities.nexus: false`. The command is not in `supported_workflow_task_commands`. | Unchanged. |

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
| `invocable_carrier_request` (`invocable_http`) | `dispatchInvocableCarrierRequest` (line 1857) stamps a carrier request id and leaves the call `accepted`. The engine ships no lane that sends it. | Client path stays `accepted`. Authored path: 501. A later slice. See below. |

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
  deferred calls (one read on `wf_service_calls_binding_kind_idx`, returning
  nothing when no call is deferred). It runs again each whose lease has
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
  - The authored path refuses the command with 501 before anything is
    written, because its caller would only wait for the deadline.
- **Client path.** The execute response is the call as the handler left
  it: `accepted`, with a handler result that names the execution, the
  standalone activity id, the host run and the queue. As in the engine, the
  request does not wait for the activity, whatever the mode. A later `show`
  reads the call as the activity's close left it.
- **Recovery.** There is no work after commit. The activity, its task and
  the call's stamp commit in one transaction. From then on the activity
  scheduler, the lease and timeout passes, and the host run's close own the
  call.
- **Not changed.** An operator's cancel of an activity call cancels the call
  and leaves the activity running, as for a started workflow. A call whose
  `cancellation_policy` propagates to its linked workflow still answers 501
  (slice 5).

**Invocable carriers.** An `invocable_http` binding names an HTTP endpoint
that runs an activity task envelope (`InvocableHttpAdapter`,
`InvocableActivityHandler`). The request is an `external-task-input`
envelope, and the response is an `external-task-result` envelope. Running
one means the server makes outbound HTTP requests to URLs operators
register, with the carrier contract's timeouts and failure kinds, an egress
policy and an SSRF guard. Native has no outbound HTTP client and does not
publish `invocable_carrier_contract`, so carriers are a slice of their own
(slice 4). Until then, the client path stamps a carrier request id and the
call stays `accepted`, as the engine leaves it. The authored path answers
501.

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
- **Operator cancel of the call.** The caller gets `ServiceCallCancelled`.
  The linked target keeps running. A call whose `cancellation_policy`
  propagates to the linked workflow still answers 501, as before.
- **Hard cancel or terminate of the caller.** The engine does not touch the
  call. Native does the same: the call and target continue, and the closed
  caller receives nothing.
- **Cooperative cancellation of a caller with an open call** (slice 5). The
  engine (`ServiceOperationCancellation::unsupportedReason`, line 23)
  refuses a cooperative request with
  `nexus_cooperative_cancellation_not_supported` while a sync call waits for
  completion. The exception is a call whose `cancellation_policy` allows
  cancel and propagates to a target it started
  (`ServiceCallCancellationOrigin`). In that case the cancellation reaches
  the target. Native does not apply this rule yet.
- **Target continue-as-new** (slice 5). The engine moves an open
  `workflow_run` call to the next run (`advanceForContinuation`, line 327).
  Native does not yet: such a call stays linked to the first run and closes
  only by deadline or cancel.

## Idempotency and cold replay

Exactly one invocation holds on every path:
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

- **`start_service_operation` in `supported_workflow_task_commands`.** This
  opens both SDK guards. Advertise it only when an authored call to any
  registered operation either runs or fails as a typed failure, and never
  loops on a 501. That needs slices 2 to 4 (every handler kind) and slice 5
  (caller cancellation). An issued-activity binding then needs a typed
  failure instead of its 501.
- **`capabilities.nexus: true`.** This additionally needs the
  `nexus_contract` manifest, ported with `host_runner_contract` pointing at
  `scripts/conformance/native-sdk-published-artifacts.sh --scope nexus`. It
  also needs that script's two authored-caller checks to become execution
  checks for PHP→PHP, PHP→Python, Python→PHP and Python→Python, with one
  invocation after cold replay.

Until then, a worker that sends the command anyway (Python before 2.46.0, or
a direct protocol client) gets the current behaviour: the four workflow-bound
kinds and `activity_execution` run, and invocable operations and
issued-activity bindings answer 501.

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
4. **Invocable carrier execution.** Send an `invocable_http` binding's
   activity task envelope to its carrier endpoint and close the call with
   the carrier's result envelope. This needs an outbound HTTP client with the
   carrier contract's timeouts and an egress guard, and publishing
   `invocable_carrier_contract`.
5. **Cancellation and continuation.**
   - The cooperative-cancellation rule for open sync calls, and propagation
     to a target this call started (`nexus_cooperative_cancellation`).
   - Linked-workflow propagation on operator cancel, which today answers
     501.
   - Moving an open `workflow_run` call to the target's continue-as-new
     successor.
6. **Contract and flip.**
   - Advertise `start_service_operation`, and publish `nexus_contract` with
     `capabilities.nexus: true`.
   - Flip the conformance script's authored-caller checks to execution
     checks, and lift the options slice 1 refuses: `service_call_id`
     reattach, `target_workflow_*`, `labels`, `memo`, `search_attributes`,
     `duplicate_start_policy` and external request payloads.
   - Remove the docs site caution.

## Differences from the engine

- **Queries.** The engine runs a query inline (protocol 1.20) or schedules
  it after commit (1.21). Native always runs it after commit. An authored
  call that waits only for acceptance therefore resumes at admission without
  the answer, as on 1.21, and a query's admission event is
  `ServiceCallStarted` with status `accepted`.
- **Updates with a validator** run after commit, as above, where the engine
  would wait for the validator inside the caller's transaction.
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
