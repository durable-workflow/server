# Embedded v2 import contract

The standalone server supports importing embedded v2 history through the v2
history-export bundle:

- Export source: `workflow:v2:history-export`
- Import CLI: `workflow:v2:history-import {bundle}`
- Import HTTP: `POST /api/workflows/import/embedded-v2`
- Discovery: `/api/cluster/info` exposes
  `embedded_v2_import_contract`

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
- Imported runs carry `import_source=embedded_v2`, `import_id`,
  `import_dedupe_key`, `import_contract_version`, `imported_at`, and summary
  `engine_source=embedded_v2_import`.
