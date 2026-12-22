# Embedded v2 import contract

The standalone server supports importing embedded v2 history through the v2
history-export bundle:

- Export source: `workflow:v2:history-export`
- Import HTTP: `POST /api/workflows/import/embedded-v2`, with the bundle in
  `bundle`. Send `dry_run: true` to get the same answer without writing.

The server has no import command and doesn't list this contract in
`/api/cluster/info`.

Eligibility:

- The bundle schema must be `durable-workflow.v2.history-export` version `2`.
- The bundle must identify an embedded source runtime with
  `workflow.source_runtime=embedded`.
- v1 history is out of scope.
- Non-terminal runs must be the current embedded run.
- Leased workflow/activity tasks and running activity attempts must be released
  before import.
- Redacted bundles are not importable as server-managed state.
- Terminal runs require `history_complete=true`.
- In a non-terminal run, every `ExternalSignalRequested` needs its
  `ExternalSignalDelivered` or `ExternalSignalFailed` outcome. The server
  records the outcome in the completion that requests the signal and never
  delivers one later, so it refuses such a run with
  `history_events.external_signal_unresolved` until Workflow records the
  outcome.
- Every history event must have a type the server imports. Workflow skips an
  event whose type it does not know; the server refuses the bundle instead
  with `history_events.event_type_unsupported`, whose message lists each such
  type. A run that lost events on import would no longer replay as it was
  recorded.
- A non-terminal run must not hold `ServiceOperationScheduled`. Workflow
  runs a scheduled service operation's handler after the completion that
  schedules it. The server runs a call's handler inside the completion that
  admits it, records `ServiceCallStarted` instead, and never runs a call
  scheduled before the import. It refuses such a run with
  `history_events.service_operation_scheduled`. A terminal run imports with
  the event.

Open runs:

A run that is still open must be able to continue on the server. The import
accepts an open run only in a state that has been shown to finish: tests
import real Workflow 2.52.0 exports of each accepted state and run them to
completion. It refuses every other open run, in the dry run and the write
alike. None of this applies to a closed run.

Accepted states:

- The workflow task is ready: at the start, after an activity completed or
  failed, or after a timer fired.
- An activity is scheduled or waiting for a retry. Its schedule-to-start and
  schedule-to-close timeouts keep counting from the times in the export.
- A timer is running.
- The run waits for a signal without a timeout. Updates to such a run work
  once a worker registers their handlers.
- The run has received signals its workflow hasn't consumed. The next waits take
  them, in the order they arrived.
- The run waits on a condition, with or without a timeout. A timeout keeps
  counting from the time in the export.
- A child workflow is running, or has completed or failed. An open child is a
  run of its own, and it has to be imported before its parent
  ([Child workflows](#child-workflows)).
- An `all()` of activities, timers and child workflows is running, with any
  number of them done.
- The history before that point holds only the events above, applied signals
  (with or without a timeout) and updates, conditions that were met or timed
  out, child workflows that completed or failed, activity heartbeats, local
  activities, side effects, version markers, memo and search attribute changes,
  or a continue-as-new.

Children are imported before their parent. The import of a parent whose open
child isn't here is refused with `open_run.child_not_imported`, and the message
names the child's run. Import that run, then repeat the import. An open child is
accepted with the warning `open_run.child_of_parent`, which names the parent's
run. The child can go on before its parent arrives. The parent's import then
records the runs the child continued into and its result. A child that has
closed in the source application doesn't need to be imported.

Condition waits: Workflow records a hash of the condition's source code with
each wait, as `condition_definition_fingerprint`. The PHP SDK's worker checks
that hash on replay, and the same condition written for the SDK never has the
hash Workflow recorded. So a PHP worker gets an imported run's history without
the hashes Workflow recorded. It still checks each wait's key and timeout, and
it checks the hashes of waits opened here. The stored history, the history
route and every export keep Workflow's hashes. The run's detail view lists the
check that is left out:
`"relaxed_replay_checks": ["condition_definition_fingerprint"]`.

Refused states, each with its rule. Let the run finish in the source
application, then import it.

| Rule | The open run |
| --- | --- |
| `open_run.child_workflow` | has a child workflow that was cancelled or terminated |
| `open_run.child_continued` | is a child that continued as new or was retried, or has such a child |
| `open_run.child_not_imported` | waits for a child whose run isn't in the namespace yet |
| `open_run.condition_wait` | has a condition wait that was cancelled |
| `open_run.condition_repeated` | has two condition waits in a row with the same key, or both without one. The first was met, and the second has the same or a shorter timeout. Without Workflow's hashes a PHP worker can't tell them apart |
| `open_run.selection` | uses `select()` |
| `open_run.nested_group` | has a group inside another group |
| `open_run.group_member` | has a group with members other than activities, timers and child workflows |
| `open_run.signal_timeout` | waits for a signal with a timeout, or such a wait timed out |
| `open_run.update_not_applied` | has accepted an update its workflow hasn't applied |
| `open_run.timer_cancelled` | has a cancelled timer, other than the timeout of a signal that arrived or a condition that was met |
| `open_run.cancellation_delivered` | is cleaning up after a cancellation |
| `open_run.workflow_timeout` | has an execution or run timeout |
| `open_run.message_stream` | reads a message stream |
| `open_run.compatibility` | is pinned to a worker compatibility marker |
| `open_run.task_failed` | has a failed task |
| `open_run.nothing_pending` | has no ready task and waits for no signal, condition or child workflow |
| `open_run.history_unproven` | has an event of any other type; the message lists the types |

The import accepts a run with a cancellation it hasn't seen yet and returns the
warning `open_run.cancellation_requested`. Only a worker with
[cooperative cancellation](#cooperative-cancellation) can continue it.

An update on an imported run runs the worker's validator when it has one. If an
active worker doesn't say which validators it has, the update is refused with
`update_validator_contract_missing`.

### Child workflows

Every child is a run with its own export. Import the open children first, from
the bottom of the tree up, and their parent last. The parent's import checks
that each open child is in the namespace. A child that closes on the server
before its parent arrives still gives the parent its result. A closed child
can be imported in any order, or not at all, because the parent's history
already holds its result.

Importing an open child returns the warning `open_run.child_of_parent`, which
names the parent. Until the parent is imported, nothing receives the child's
result.

The parent and close policies of a child apply after the import as they did
before it.

### Cooperative cancellation

A worker needs cooperative cancellation to start a child workflow with the
parent close policy `request_cancellation`, or with a cancellation policy other
than `abandon`. If the run has started such a child, the import returns the
warning `open_run.child_cancellation_policy`. Any worker can finish a child that
is already open. A worker without cooperative cancellation can't start another
one, and the run then waits until a worker that can takes it over.

| SDK | How to turn it on |
| --- | --- |
| Go | Always on |
| PHP | `new Worker(enableCooperativeCancellation: true)`. The Laravel and Symfony workers of 3.64.0 and earlier have no setting for it. |
| Python | `Worker(capabilities=["cooperative_cancellation"])` |
| Rust | `Worker::cooperative_cancellation(true)` |
| TypeScript | Always on |

The import is tested with PHP workers.

Signing keys:

- Supply `signing_key` in the JSON request body alongside `bundle`, or use the
  configured `workflows.v2.history_export.signing_key`.
- A query-string `signing_key`, including case variants and array forms, returns
  `422 signing_key_in_query`. The response does not repeat the value. URLs may
  be retained in access logs, tracing and client history, so keep keys out of
  the URL.

Target instance (the same rules and codes as Workflow's import with
durable-workflow/workflow#1355, #1359 and #1361; #1355 shipped in Workflow
2.47.0, and #1359 and #1361 ship in its next release):

- An instance has at most one live run, and run resolution selects it. Run
  resolution follows Workflow's `CurrentRunResolver`: the lineage tail from
  every `WorkflowStarted` `continued_from_run_id` and child-retry
  `retry_of_child_workflow_run_id` (durable-workflow/workflow#1366), choosing a
  live successor first, else the highest run number, then the latest start,
  latest creation and highest id.
- The import refuses with `target.live_current_run` when the imported run would
  become current, would have a run number at least the live run's, or would
  leave run resolution selecting any run other than the live one. The live run
  is the instance's existing live run or, when there is none, a live imported
  run: a live run imported as current must be the run that resolution
  selects. The write re-resolves the stored rows before it commits. A bundle
  that reuses an existing run's number and would become the lineage tail over
  the live run is refused this way, before the run-number constraint.
- A run has at most one successor. The import refuses with
  `target.predecessor_has_successor` when any `continued_from_run_id` the
  bundle's `WorkflowStarted` events name is already named by another run of
  the instance. A continue-as-new link alone does not make a successor.
- Run numbers are unique within an instance. The import refuses with
  `target.run_number_conflict` when another run of the instance already has
  the imported run's number, after the live-run rules.
- The import refuses with `target.current_run_changed` when the instance's
  current-run pointer names a run outside the instance, and with
  `target.current_run_missing` when it names no run.
- Each refusal writes no rows. A dry run reports the same refusal as the
  write. Until Workflow ships durable-workflow/workflow#1361, native's dry run
  is stricter than Workflow's: earlier Workflow releases report the pointer
  and re-resolution refusals only when writing, report a reused run number
  only as a write failure, and accept a live imported run that resolution
  would not select. From that release on, the two engines
  answer the same.

Source of truth:

- `history_events` are copied as the authoritative replay/audit log, every
  event unchanged. That includes the two Workflow types the server never
  records itself:
  - `ActivityOutcomeRejected`, an audit of an activity outcome Workflow
    refused. It claims no workflow sequence and resolves no step, so replay,
    the timeline and version usage read past it, as Workflow's readers do.
  - `ServiceOperationScheduled`, in a terminal run only (see Eligibility).
    Replay reserves its sequence for the call, and the timeline shows it as
    a service call.

  As in Workflow, a failed run holding either type cannot be redriven
  (`unsupported_history`). A portable history import
  (`POST /api/workflows/import/history`) refuses both types.
- Workflow, payload, task, activity, timer, command, signal, update, failure,
  and lineage rows are reconstructed from the bundle.
- Server summary, wait, timer, timeline, and lineage projections are rebuilt
  after durable rows are written.

Rollback and audit:

- The import writes inside one database transaction.
- A failed or interrupted import commits no partial rows.
- Retrying the same bundle is idempotent by `run_id` plus `dedupe_key`.
- The server stores `import_source=embedded_v2`, `import_id`,
  `import_dedupe_key`, `import_contract_version` and `imported_at` with each
  imported run, and `engine_source=embedded_v2_import` in its summary.
- Describing an imported run, listing workflows and listing a workflow's runs
  return `engine_source`, `import_source` and `import_id`. Runs the server
  started itself don't have these fields.
