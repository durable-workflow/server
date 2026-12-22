# Which failed runs can be redriven

Server #2012. A redrive continues a failed run in a new run. The new run's
history starts with copies of the steps the failed run completed, and the
worker runs the failed step again. The Server refuses a run when it can't
prove that a worker will replay those copies to the same point, because the
alternative is worse: a completed side effect that runs twice, or a new run
that never moves.

The rules live in `src/runtime/redrive_plan.rs` (what the history allows) and
`src/runtime/redrive.rs` (what the run, its payloads and its workers allow).
Run detail reports the same decision as `can_redrive` and
`redrive_blocked_reason`.

## What a redrive copies

| Step before the failure | Copied as |
| --- | --- |
| Completed activity | One `ActivityCompleted`, with its parallel group fields |
| Side effect, version marker, memo or search-attribute upsert | Its event |
| Fired plain timer | `TimerScheduled` and `TimerFired`, under a new timer ID |
| Signal the workflow waited for | `SignalWaitOpened`, `SignalReceived`, `MessageCursorAdvanced` and `SignalApplied`. The Go SDK needs the cursor event. The new run's message cursor starts where the last copy left it |
| Completed child call, alone or in a group | `ChildWorkflowScheduled`, `ChildRunStarted` and `ChildRunCompleted`, naming the same child run |
| Activity failure or timeout that workflow code caught | Every event of the step, under new execution and attempt IDs |
| Local activity that completed, or whose failure workflow code caught | Every event of the step, under new execution and attempt IDs |

Every copy has `reused_from_run_id`, and `reused_recorded_at` keeps the time
the step first ran through any number of redrives.

The failed step may be an activity that failed or one that timed out.

A result in external payload storage is copied by reference. Redrive checks
that the namespace still has the payload registered. Retention and namespace
cleanup find the reference in the new run's history, so pruning the failed
run doesn't delete an object the new run needs.

## What it refuses, and why

The order is by how often we expect a failed run to meet the rule. It comes
from what each rule describes, not from measured usage: the Server doesn't
count refusals by reason.

### Refusals that ordinary workflows meet

| Reason | Why it stays |
| --- | --- |
| `workflow_code_failure_requires_corrected_definition` | Workflow code threw. The same code would throw at the same step, and the Server has no way to check that changed code replays the old history. |
| `unrecorded_failure_boundary` | The run's failure doesn't name the activity that caused it, so the Server can't tell which step to run again. The Go and Python SDKs name an activity that timed out. The PHP, Rust and TypeScript SDKs name only one that failed. The PHP and Rust SDKs name neither when the activity was in a parallel group. No SDK names a local activity whose failure ended the run. |
| `unsupported_parallel_group` | The failed activity was in a parallel group. An SDK authors a group's members together, so a new run with some members copied and one missing waits forever: the Go, Python and TypeScript SDKs all did in tests. The reason also covers a completed group when the run's workers use the Go SDK or none, because only the PHP, Python, Rust and TypeScript SDKs replay a copied member. |
| `unsupported_history` | The history has a step the plan doesn't read: a condition wait, a cancelled activity or timer, a selection, a cancellation scope, a service call or a continued message stream. A condition's result depends on handlers that ran between steps, and the copies don't keep those positions. The PHP and Python SDKs wait for signals through conditions, so their signal waits are refused here. |
| `service_redrive_history_not_qualified` | An applied update. Its handler ran between two steps, and could have changed what the workflow did next. With workflow turn enrollment on, the same reason covers signal waits, child calls, caught failures, local activities and upserts, because the turn copy keeps the original interleaving and is checked only for single-event steps. |
| `unsupported_child_outcome` | A child call failed, or was cancelled or terminated. No SDK has been checked against a copied child failure. |
| `workflow_definition_unavailable_or_changed` | The run recorded no definition fingerprint, or the workers report another one. Replaying history with other code can take a different path. |
| `unsupported_source_metadata`, `unsupported_source_link_or_payload` | The run is a child, and its parent already received the failure. A new run would have nobody to report to. The second reason also covers a run whose external input is no longer registered. |
| `unsupported_pending_signal`, `unsupported_pending_update`, `unsupported_open_child` | A message or child was still open when the run failed. The new run can't take over a signal the old run accepted, or a child that reports to the old run. |
| `unsupported_local_activity` | The run's workers use the Go SDK or none, and the Go SDK doesn't replay a copied local activity. On the other SDKs, the reason covers a local activity in a group or a cancellation scope. |
| `unsupported_timer`, `unsupported_signal_wait`, `unsupported_child_workflow` | The step belongs to a cancellation scope or has a timeout, or a timer or signal wait is in a parallel group, or a child was retried. Its result depends on other steps. |
| `external_activity_payload_not_supported`, `external_signal_payload_not_supported`, `external_update_payload_not_supported` | A payload other than a result is in external storage: an activity's arguments or failure, a signal's arguments or an update's. Retention doesn't look for those in history, so it could delete an object the new run needs. |
| `external_activity_result_not_supported`, `external_side_effect_result_not_supported`, `external_child_result_not_supported` | The result names storage in a form other than the Server's own reference, for example one written by an embedded Workflow package. Retention can't find it in history. |
| `unsupported_visibility_metadata` | A memo or search attribute has a value that no copied upsert explains, or an upsert's value is in external storage. |
| `execution_deadline_elapsed` | The deadline covers the whole execution, redrives included, so the new run would time out at once. |

### Refusals about the request

`run_not_failed`, `source_run_not_current`, `already_redriven`,
`request_id_already_used` and `run_not_found` say that there is nothing to
redrive, or that it was done already.

### Refusals about a damaged history

The Server writes none of these histories itself. They protect against an
imported or edited one, where guessing could skip a step or run it twice:
`missing_start`, `duplicate_start`, `unexpected_start`,
`missing_terminal_history`, `events_after_failure`, `invalid_failed_step`,
`invalid_step_sequence`, `invalid_activity_sequence`,
`duplicate_step_sequence`, `activity_sequence_gap`,
`incomplete_activity_prefix`, `incomplete_signal_step`,
`incomplete_timer_step`, `incomplete_update_step`,
`invalid_activity_retry_history`, `missing_activity_type`,
`activity_type_mismatch`, `duplicate_activity_completion`,
`missing_activity_result`, `unavailable_activity_result`,
`unavailable_child_result`, `unavailable_update_payload`,
`mismatched_signal_receipt`, `mismatched_update_history` and
`redrive_turn_projection_not_qualified`.

Four of them also describe valid runs. `invalid_step_sequence` is a signal
that arrived when the workflow wasn't waiting for it. `activity_sequence_gap`
is a parallel group whose failed member wasn't its last, and
`incomplete_activity_prefix` is an activity still open at the failure, or a
caught failure inside a group. `unavailable_activity_result` is a result whose
external payload is gone. The first three need the steps' original order,
which the copies don't keep.

## Verified

- `tests/execution/redrive_records.rs`: one run with every copied step is
  redriven twice and completes, with no completed step offered to a worker
  again; a timed-out step; and the group and local activity refusals.
- `tests/execution/external_payloads/redrive.rs`: the new run keeps its
  external payloads after retention prunes the failed run.
- Workers built from each SDK's current source ran the same workflow on
  SQLite: fail, redrive, fail again, redrive, complete. Go, PHP, Python, Rust
  and TypeScript each replayed activities, side effects, upserts, child calls
  and caught failures, and ran each completed step once. PHP, Python, Rust and
  TypeScript replayed completed groups and local activities, including one
  whose failure workflow code caught. Go, Rust and TypeScript replayed signal
  waits. PHP, Python, Rust and TypeScript replayed results from external
  storage. Go and Python were redriven after a timeout. Go's refusals for
  local activities and groups were checked the same way.
