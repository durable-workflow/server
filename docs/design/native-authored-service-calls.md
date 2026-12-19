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
| `invocable_carrier_request` (`invocable_http`) | `dispatchInvocableCarrierRequest` (line 1857) stamps a carrier request id and leaves the call `accepted`. The engine ships no lane that sends it. | Client path stays `accepted`. Authored path: the typed failure `invocable_carrier_unavailable` (slice 6). Running carriers is slice 4. See below. |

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
envelope, and the response is an `external-task-result` envelope. Running
one means the server makes outbound HTTP requests to URLs operators
register, with the carrier contract's timeouts and failure kinds, an egress
policy and an SSRF guard. Native has no outbound HTTP client and does not
publish `invocable_carrier_contract`, so carriers are a slice of their own
(slice 4), with its own security review. Until then, the client path stamps a
carrier request id and the call stays `accepted`, as the engine leaves it.
The authored path admits the call at its boundary and fails it at once with
the typed failure `invocable_carrier_unavailable`, whose message says Native
has no outbound HTTP client yet, so workflow code catches it instead of
waiting for the deadline.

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

**Not covered.** A service call as a member of a parallel group or a
selection handle is not a delivery member: such a delivery answers
`cancellation_delivery_sequence_mismatch`. The engine reaches it through
`callKindAt`. The Server's replay gate for a run that needs the Nexus
capability (`WorkflowReplayEligibility`) is applied to polls in slice 6
(see "Slice 6"). The run debug view's cancellation cascade does not follow a
service call.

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
4. **Invocable carrier execution.** Send an `invocable_http` binding's
   activity task envelope to its carrier endpoint and close the call with
   the carrier's result envelope. This needs an outbound HTTP client with the
   carrier contract's timeouts and an egress guard, and publishing
   `invocable_carrier_contract`.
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
| `invocable_carrier_unavailable` | An `invocable_http` operation. Native has no outbound HTTP client yet (slice 4). |
| `issued_activity_unavailable` | An `activity_execution` binding that names an `activity_execution_id` or an owning workflow, which nothing runs for a workflow caller. |
| `external_request_payload_unsupported` | A `request_payload` stored by reference (`{codec, external_payload}`). |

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

Not lifted: a request payload stored by reference. The engine re-stores it in
the target namespace (`ExternalPayloads::externalizeForNamespace`). Native's
external payload registry is per namespace, so a reference registered by the
caller cannot be read by the target's workers, and a signal, update or query
handler needs the bytes inline. Carrying it is a slice of its own; until then
the call fails with `external_request_payload_unsupported`.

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
- **Typed failures** (slice 6). An invocable carrier operation, an issued
  activity binding and a request stored by reference fail the authored call
  at admission. The engine leaves the first two `accepted` until their
  deadline, and re-stores the third in the target namespace.
- **An unknown `service_call_id`** records `ServiceCallFailed` with
  `status: failed` on its surface. The engine's surface has no status there.
