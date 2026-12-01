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

Signing keys:

- Supply `signing_key` in the JSON request body alongside `bundle`, or use the
  configured `workflows.v2.history_export.signing_key`.
- A query-string `signing_key`, including case variants and array forms, returns
  `422 signing_key_in_query`. The response does not repeat the value. URLs may
  be retained in access logs, tracing and client history, so keep keys out of
  the URL.

Target instance (the same rules and codes as Workflow's import as of
durable-workflow/workflow#1360; #1355 shipped in Workflow 2.47.0 and #1359
ships in its next release):

- An instance has at most one live run, and run resolution selects it. Run
  resolution follows Workflow's `CurrentRunResolver`: the continue-as-new
  lineage tail from every `WorkflowStarted` `continued_from_run_id`, choosing a
  live successor first, else the highest run number, then the latest start,
  latest creation and highest id.
- The import refuses with `target.live_current_run` when the imported run would
  become current, would have a run number at least the live run's, or would
  leave run resolution selecting any run other than the live one. The write
  re-resolves the stored rows before it commits.
- A run has at most one successor. The import refuses with
  `target.predecessor_has_successor` when any `continued_from_run_id` the
  bundle's `WorkflowStarted` events name is already named by another run of
  the instance. A continue-as-new link alone does not make a successor.
- The import refuses with `target.current_run_changed` when the instance's
  current-run pointer names a run outside the instance, and with
  `target.current_run_missing` when it names no run.
- Each refusal writes no rows. A dry run reports the same refusal.

Source of truth:

- `history_events` are copied as the authoritative replay/audit log.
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
