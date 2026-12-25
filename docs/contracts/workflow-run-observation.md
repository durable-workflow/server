# Bounded workflow run observation

Server #325 carried the PHP observation API into the native runtime.
Waterline uses this read for its initial run page, before requesting full details
or an individual activity result.

The routes are `GET /api/workflows/{workflow_id}/observation` and
`GET /api/workflows/{workflow_id}/runs/{run_id}/observation`. They use control-plane
version 2 and the resolved namespace. Ordinary operator/admin read authorization
applies. The response operation is `observe_workflow` and `read_mode` is `bounded`.

## Identity and evidence

The instance route follows its stored current-run pointer only when that run
belongs to the same workflow and namespace. Otherwise it returns 404 with
`current_run_observation_unavailable`. The selected-run route binds the exact
workflow, run and namespace, returning `run_not_found` for an unavailable run.
Neither route repairs a pointer, rebuilds projections or issues commands.

The selected identity remains independent from the observed current identity.
An invalid current pointer makes `current_run_id`, `current_run_status` and
`is_current_run` null on a valid selected-run read. `current_run_state` is then
`unavailable`. A valid pointer supplies `observed` state, not proof of lineage.
`current_run_audit` and `history_audit` remain `not_evaluated`.

Top-level metadata omits arguments, output and full diagnostics. Command
declarations and the recorded definition fingerprint come from the retained
`WorkflowStarted` event. Missing or incomplete declarations must keep their
existing unavailable/backfill semantics, without making a read perform backfill.

Stored summaries retain their source and observation time. A missing summary
has `summary_state: unavailable` and null summary measurements. It is not zero
failures, an empty history or healthy liveness. The native runtime must not
manufacture successful projections to make a consumer comparison pass.

## Bounded related data

Initial observation reads at most 50 current waits, 50 parents, 50 children and
10 recent failures, with the existing counts and `has_more` fields. Related run
metadata is selected without loading child histories or application payloads.
Missing related metadata and supporting failure history remain explicit.
Projected failure handling is diagnostic and is not a full history audit.

Terminal runs have an available empty current-wait set. Pruned runs report
`pruned`. An active run without projected waits reports `unavailable`, with
`current_wait_projection_unavailable`; it must not claim there are no waits.
Existing task/activity metadata determines planned resume, deadline and retry
information for retained waits. Only a matching dependency can supply timing.

`search_attribute_keys` selects at most 20 distinct nonempty strings, each
within the existing 255-character server bound. No keys means no attribute read.
Unselected attributes are omitted. Retain typed selected values and validate
parameters before reading application context.

## History window

`history_page_size` is an integer from 1 to 1000, defaulting to 200.
`history_page_token` is an opaque cursor of at most 4096 characters. A cursor
belongs to one run and carries both the exclusive last sequence and original
inclusive ceiling. Later appends do not extend that window. Invalid cursors or
cursors for another run return validation failure.

The history response includes original event IDs, sequences, types, timestamps,
task/command identities and stored payload envelopes, in sequence order. It
does not decode application values or fetch external objects. It reports
`returned_count`, `limit`, `after_sequence`, `through_sequence`, first/last
sequences, `history_window_from_start`, `has_more`, `next_sequence` and
`next_page_token`. The final page has no next token. `details_state` explicitly
distinguishes retained and pruned details.

Failure references can select their retained supporting event within its own
bounded history window. A missing event remains unavailable. Cursor transport
is opaque; interoperability with previously issued PHP cursors remains an
explicit migration qualification requirement.

The native draft authenticates its versioned cursor with HMAC-SHA256 using the
existing `DW_AUTH_TOKEN` and a cursor-specific domain. The token binds namespace,
workflow, run and both sequence bounds. Native nodes sharing that configured key
can continue the same window after a process restart. Rotating the key invalidates
outstanding cursors; restart the observation from its first page. PHP cursor
compatibility is still unimplemented and remains a migration gate.

## Qualification

The draft produces activity and ordinary timer waits, plus ordinary signal
waits in default and named namespaces. Named namespaces accept a single
`open_signal_wait` command, including its optional timeout under the
[timed-signal contract](timed-signal-waits.md). A named completion containing
a signal wait and another command retains
`development_namespace_command_unqualified`.
Signal receipt and application are distinct transitions. A buffered receipt
can precede the opening event; applying it later resolves that wait. These
ordinary-wait projection checks alone do not qualify timeouts or the remaining
wait families; their separate evidence is recorded in the port log.

Ordinary condition waits use the existing authored `ConditionWaitOpened` identity
and condition key. Unlike a direct signal wait, receipt of external input leaves
the condition open. Its existing `ConditionWaitSatisfied` event resolves the
matching wait when the worker names it. A later wait has its own identity even
when it uses the same condition key. Resolution and terminal
closure only update retained rows; they do not recreate a missing projection.
This component covers the already admitted default and named-namespace commands.
[Condition waits](condition-waits.md) describes their time limits and ends. Direct signal timeouts have
their [separate component contract](timed-signal-waits.md). Cancellation scopes
and installed-consumer acceptance remain separate gates.

Native completion, continuation and cancellation now write a terminal summary
after their final run and task mutations, in the same transaction. Counters
come from contiguous retained history read in bounded batches, using the stored
JSON order and PHP's canonical byte encoding. Failure counts deduplicate retained
failure IDs and supported typed failure events. Terminal rows clear active
wait/task fields and record closed liveness, duration and the selected/current
run relationship. Imported, pruned or incomplete histories are excluded from
this producer.
Observation reads never rebuild a missing summary.

The native producer and workflow-task delivery share the published history-budget
policy. Configuration is captured when the runtime opens. Each dimension has a
continue-as-new recommendation threshold and a warning threshold:

| Dimension | Recommendation setting | Warning setting |
| --- | --- | --- |
| Events | `DW_V2_CONTINUE_AS_NEW_EVENT_THRESHOLD` | `DW_V2_HISTORY_EVENT_WARNING_THRESHOLD` |
| Bytes | `DW_V2_CONTINUE_AS_NEW_SIZE_BYTES_THRESHOLD` | `DW_V2_HISTORY_SIZE_BYTES_WARNING_THRESHOLD` |
| Fan-out | `DW_V2_CONTINUE_AS_NEW_FAN_OUT_THRESHOLD` | `DW_V2_HISTORY_FAN_OUT_WARNING_THRESHOLD` |

A zero recommendation threshold disables that
dimension entirely; a zero warning threshold disables only its warning. A
warning above its recommendation threshold clamps to that threshold. These
are advisory measurements and never force a workflow to continue as new.

Initial task delivery and subsequent task-history pages include complete event,
byte and fan-out counters, the recommendation boolean, pressure and ordered
pressure dimensions. Page size does not reduce these counters. A complete
stored summary supplies the counters; an absent or incomplete summary uses a
canonical scan in batches of sixteen events without persisting a projection.
An incomplete retained sequence refuses the native claim and rolls back its
lease, attempt and receipt. Observation reads retain their existing unavailable
behavior. Full published-HTTP comparison of corrupted/pruned histories remains
separate.

Workflow-task summaries now commit with starts, claims, lease renewal, task
failure and explicit repair. A claim changes stored liveness without appending
history. A summary persistence failure rolls back the owning transition,
including its lease and attempt counter. Summaries retain the run's source
timestamp, and active duration stays null until closure.

## Open runs

Every open run has a summary while its history is complete. It's written in the
transaction that changes the run, from the run's tasks and from the wait rows in
`workflow_run_waits`. An event of a type that it doesn't use changes only the
counters. A run without a summary is therefore a fault, and system health
reports it.

`liveness_state` says why the run doesn't stand still:

| State | Meaning |
| --- | --- |
| `workflow_task_ready`, `workflow_task_leased`, and the same for `activity`, `timer` and other tasks | A worker can take this task, or has it |
| `waiting_for_child`, `waiting_for_condition`, `waiting_for_signal` | The run waits for this step |
| `timer_scheduled` | A timer is running |
| `activity_running_without_task` | A worker runs the activity; its task is already closed |
| `waiting_for_service_call` | A service call hasn't answered yet |
| `waiting_for_cancellation` | The run or one of its scopes was cancelled, and the Server waits until its steps have stopped. `wait_deadline_at` says how long at most |
| `workflow_task_claim_failed`, and the same for other tasks | The Server can't hand out the task. It tries again by itself; `task_attention` says why and when |
| `workflow_replay_blocked` | No try gets past the workflow task: the code can't replay the run's history, asks for something that's never valid, or fails again and again. The Server tries again by itself; `task_attention` says when |
| `repair_needed` | The run lost its task, or nothing is open that would continue it. It gets a new task |
| `waiting_for_unknown` | Nothing is open that the Server knows of, and another task didn't change that. A signal or an update continues the run |

If several steps are open, the summary names one of them: an update first, then an
activity, a timer, a child, a condition and a signal. Of several conditions or
signals it names the latest.

The repair pass gives a run in `repair_needed` a new task, with or without a build
ID.

**A task that leaves nothing open is followed by another one at once** if its
commands recorded something, because the workflow may go on from there. An SDK
may end a task in the middle of its work, for example. As soon as a task records
nothing, the Server stops, and the run is in `waiting_for_unknown`.

That state is no fault. A TypeScript workflow may wait for a native promise that
the handler of a signal or an update resolves, and the Server can't see such a
promise. System health doesn't count these runs, and `repair` still gives one a
new task.

A summary shows the wait rows as they are stored. Reading an observation neither
rebuilds nor checks them.

The execution controls can also write their observations as JSON lines:
`DW_TEST_SUMMARY_REFERENCE=/path/to/evidence.jsonl` records stored counters and
retained task metadata, and `DW_TEST_BUDGET_REFERENCE=/path/to/budget.jsonl`
records the configured budget controls, including actual task payloads and
stored summary fields. The fixture `tests/Fixtures/HistoryBudget/pressure.json`
defines the reviewed policy boundaries. The profile control uses separate
processes for startup settings, so tests never mutate another runtime's process
environment. The published PHP verifiers that once compared these files were
retired with the PHP comparison corpus in Server #1721.

Exercise current and selected runs, default and named namespaces, invalid
current pointers, absent summaries, typed selected context, growing histories,
pruned details, and bounded relationship/wait/failure collections. Separate
constructed stored-state controls from genuine workflow execution.

Normally installed SDK readers must observe genuine workflows on native
databases, preserving history before and after reads.
Then run the unchanged Waterline browser recipe through the canonical run page.
SQLite, MariaDB/MySQL and PostgreSQL qualification is required. Source fixtures,
an endpoint implementation or an explicit unavailable response alone do not
establish native browser acceptance or release readiness.
