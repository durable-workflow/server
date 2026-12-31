//! After a workflow task failed, the same task is offered again after a pause
//! that grows with each try. A run that no worker can replay is never given up:
//! its pauses grow further, and a new worker process on its queue shortens them
//! (Server #2109).
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub(super) const CONSECUTIVE_FAULTS: &str = "workflow_task_consecutive_faults";

/// How many tries in a row fail before the run counts as blocked, whatever
/// they report. The fifth comes after about 15 seconds, so that a short outage
/// marks nothing.
pub(super) const BLOCKING_FAULTS: i64 = 5;

pub(super) fn next_fault_count(payload: &Value) -> i64 {
    payload[CONSECUTIVE_FAULTS]
        .as_i64()
        .unwrap_or_default()
        .max(0)
        .saturating_add(1)
}

/// A number below 256 that is the run's own.
pub(super) fn spread(run_id: &str) -> i64 {
    i64::from(Sha256::digest(run_id.as_bytes())[0])
}

/// Removes what [`note_report`] and the count of failed tries added.
pub(super) fn forget_tries(payload: &mut Value) {
    use super::refused_commands::MARK;
    if let Some(task) = payload.as_object_mut() {
        task.retain(|field, _| ![CONSECUTIVE_FAULTS, MARK, "failure_type", "failure_reason", "failure_sequence"].contains(&field.as_str()));
    }
}

/// Keeps what the worker reported with its task, for the run's diagnostics.
pub(super) fn note_report(task: &mut Map<String, Value>, failure: &Map<String, Value>) {
    for (field, target) in [("type", "failure_type"), ("reason", "failure_reason"), ("sequence", "failure_sequence")] {
        let value = match failure.get(field) {
            // The task's payload is no history, so this is a column, too.
            Some(Value::String(value)) => Some(value.trim()).filter(|value| !value.is_empty())
                .map(|value| super::report_columns::name(value).into()),
            value => value.filter(|value| value.is_i64()).cloned(),
        };
        match value {
            Some(value) => task.insert(target.into(), value),
            None => task.remove(target),
        };
    }
}

/// The pause before a failed task is offered again: a second, doubling up to a
/// minute, or up to five if no worker could replay the run. It differs from run
/// to run, so that many runs that failed together don't come back together.
pub(super) fn fault_delay_ms(run_id: &str, faults: i64, blocked: bool) -> i64 {
    let doubled = 1_000 << faults.saturating_sub(1).clamp(0, 9);
    if blocked {
        let pause = doubled.min(LONGEST_BLOCKED_PAUSE_MS);
        pause + pause * spread(run_id) / 1_024
    } else {
        (doubled + spread(run_id)).min(60_000)
    }
}

/// Four minutes, and with the spread of up to a quarter at most five.
const LONGEST_BLOCKED_PAUSE_MS: i64 = 240_000;

// Keep in sync with PHP WorkerController::STRUCTURED_REPLAY_FAILURE_REASONS.
const REPLAY_REASONS: &[&str] = &[
    "activity_execution_mode_mismatch",
    "activity_identity_mismatch",
    "activity_retry_policy_mismatch",
    "activity_task_queue_mismatch",
    "child_workflow_identity_mismatch",
    "condition_wait_definition_history_mismatch",
    "condition_wait_definition_invalid",
    "condition_wait_id_mismatch",
    "condition_wait_id_missing",
    "condition_wait_key_mismatch",
    "condition_wait_occurrence_history_mismatch",
    "condition_wait_occurrence_id_missing",
    "condition_wait_occurrence_mismatch",
    "condition_wait_predicate_fingerprint_missing",
    "condition_wait_predicate_mismatch",
    "condition_wait_reopened_after_timeout",
    "condition_wait_terminal_conflict",
    "condition_wait_timeout_delay_mismatch",
    "condition_wait_timeout_history_invalid",
    "condition_wait_timeout_identity_mismatch",
    "condition_wait_timeout_mismatch",
    "continue_as_new_sequence_missing",
    "duplicate_memo_upsert_record",
    "duplicate_version_marker",
    "duplicate_version_marker_record",
    "durable_command_sequence_collision",
    "durable_command_sequence_invalid",
    "durable_command_sequence_mismatch",
    "durable_command_sequence_missing",
    // A signal that doesn't fit, but that the workflow has already acted on.
    super::withdrawn_events::UNFIT,
    "memo_entries_invalid",
    "memo_entries_missing",
    "memo_merged_projection_invalid",
    "memo_merged_projection_missing",
    "memo_sequence_invalid",
    "memo_sequence_missing",
    "memo_update_mismatch",
    "parallel_group_history_conflict",
    "parallel_group_metadata_invalid",
    "parallel_group_metadata_missing",
    "parallel_group_missing_from_workflow",
    "parallel_group_partially_scheduled",
    "parallel_group_shape_mismatch",
    // A recorded value that this worker can't read. Another one can (Server #2223).
    "payload_type_mismatch",
    "recorded_command_detail_mismatch",
    "recorded_command_mismatch",
    "recorded_commands_unconsumed",
    "recorded_continue_as_new_unconsumed",
    "search_attribute_type_mismatch",
    "search_attribute_update_missing",
    "search_attribute_value_mismatch",
    "side_effect_result_missing",
    "side_effect_type_mismatch",
    "signal_wait_identity_mismatch",
    "signal_wait_name_missing",
    "timer_delay_mismatch",
    "timer_history_delay_mismatch",
    "timer_history_field_missing",
    "timer_identity_mismatch",
    "unsupported_payload_codec",
    "version_change_id_invalid",
    "version_change_id_mismatch",
    "version_marker_field_missing",
    "version_marker_history_range_invalid",
    "version_marker_incompatible_range",
    "version_marker_kind_mismatch",
    "version_marker_sequence_invalid",
    "version_range_invalid",
    "workflow_entry_arguments_mismatch",
    "workflow_nondeterministic",
];

pub(super) fn blocks_replay(failure: &Value) -> bool {
    let reason = failure["reason"].as_str().unwrap_or("").trim();
    if !reason.is_empty() {
        return REPLAY_REASONS.iter().any(|known| reason.eq_ignore_ascii_case(known));
    }
    // Reasons from newer workers take precedence over diagnostic text.
    // Retain the PHP heuristic for legacy reports without a usable reason.
    // PHP substr() truncates bytes, including a partial UTF-8 character.
    // Searching bytes preserves that boundary without broadening the prefix.
    let mut text = Vec::with_capacity(4609);
    for (field, limit) in [("type", 512), ("message", 4096)] {
        if field == "message" {
            text.push(b' ');
        }
        text.extend(
            failure[field]
                .as_str()
                .unwrap_or("")
                .bytes()
                .take(limit)
                .map(|byte| byte.to_ascii_lowercase()),
        );
    }
    [
        "nondetermin",
        "non-determin",
        "determinism",
        "replay error",
        "replay failed",
        "history shape",
        "history mismatch",
        "invalidargument",
        "servererror",
        "unexpected history",
        "validationexception",
        "cannot decode workflow start input",
        "cannot replay workflow history",
        "unsupported payload codec",
        "unsupported_payload_codec",
        "workflow task completion failed after commands were produced",
        "no workflow registered",
    ]
    .iter()
    .any(|needle| {
        text.windows(needle.len())
            .any(|window| window == needle.as_bytes())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_task_that_takes_over_starts_without_the_failed_tries() {
        let wake = json!({"resume_source_kind":"timer","resume_source_id":"t","scope_id":"s"});
        let mut task = wake.clone();
        task[super::super::refused_commands::MARK] = json!({"message":"no"});
        task[CONSECUTIVE_FAULTS] = json!(next_fault_count(&task));
        note_report(task.as_object_mut().unwrap(), json!({"type":"T","reason":"r","sequence":7}).as_object().unwrap());
        assert_eq!(task.as_object().unwrap().len(), 8);
        forget_tries(&mut task);
        assert_eq!(task, wake);
    }

    #[test]
    fn fault_retry_delay_grows_monotonically_and_stays_capped() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/Fixtures/workflow-task-fault-backoff-v1.json")).unwrap();
        let run_id = fixture["run_id"].as_str().unwrap();
        let expected = fixture["delay_milliseconds"].as_array().unwrap();
        let mut payload = json!({});
        let mut delays = Vec::new();
        for _ in expected {
            let faults = next_fault_count(&payload);
            delays.push(json!(fault_delay_ms(run_id, faults, false)));
            payload[CONSECUTIVE_FAULTS] = json!(faults);
        }
        assert_eq!(payload[CONSECUTIVE_FAULTS], 10);
        assert_eq!(&delays, expected);
        assert_eq!(next_fault_count(&json!({CONSECUTIVE_FAULTS: "old"})), 1);
        assert_eq!(next_fault_count(&json!({CONSECUTIVE_FAULTS: i64::MAX})), i64::MAX);
    }

    /// Server #2109: a blocked run is tried again for weeks, so the pauses go
    /// on growing to five minutes, spread by run, and never end. The shared case
    /// `payload-decode-recovery-v1` promises a first pause of at least a second.
    #[test]
    fn a_blocked_run_pauses_for_up_to_five_minutes() {
        let mut longest = std::collections::BTreeSet::new();
        for run in 0..200 {
            let run_id = format!("run-{run}");
            let delays: Vec<i64> = (1..=12).map(|tries| fault_delay_ms(&run_id, tries, true)).collect();
            assert!((1_000..1_250).contains(&delays[0]) && delays.is_sorted(), "{delays:?}");
            assert!((240_000..300_000).contains(&delays[11]) && delays[9] == delays[11], "{delays:?}");
            assert_eq!(fault_delay_ms(&run_id, i64::MAX, true), delays[11]);
            longest.insert(delays[11]);
        }
        assert!(longest.len() > 100, "the pauses of many runs are spread: {}", longest.len());
    }

    #[test]
    fn an_explicit_task_failure_reason_takes_precedence_over_diagnostic_text() {
        assert!(blocks_replay(&json!({"reason":"payload_type_mismatch","message":"The recorded result can't be read."})));
        assert!(!blocks_replay(&json!({
            "reason":"another_reason",
            "message":"Recorded result does not match the expected type ApplicationServerError",
        })));
        assert!(!blocks_replay(&json!({
            "reason":"new_worker_fault",
            "type":"ValidationException",
        })));
        assert!(blocks_replay(&json!({
            "reason":" \t ",
            "type":"InvalidArgumentException",
        })));
    }

    #[test]
    fn recorded_entry_argument_mismatch_requires_replay_repair() {
        let mut failure = json!({
            "type":"WorkflowEntryArgumentsMismatch",
            "message":"The recorded input cannot bind to the deployed entry.",
        });
        assert!(!blocks_replay(&failure));
        failure["reason"] = json!("workflow_entry_arguments_mismatch");
        assert!(blocks_replay(&failure));
    }

    #[test]
    fn replay_admission_reads_a_bounded_prefix() {
        assert!(blocks_replay(
            &json!({"reason":" \tDUPLICATE_VERSION_MARKER\n","message":"ordinary"})
        ));
        assert!(blocks_replay(&json!({"type":"REPLAY","message":"FAILED"})));
        assert!(blocks_replay(
            &json!({"message":format!("{}replay failed", "λ".repeat(2041))})
        ));
        assert!(!blocks_replay(
            &json!({"message":format!("{}replay failed", "λ".repeat(2048))})
        ));
        assert!(!blocks_replay(
            &json!({"type":format!("{}ServerError", "λ".repeat(256)),"message":"ordinary"})
        ));
        assert!(blocks_replay(
            &json!({"type":"ServerError","message":"ordinary"})
        ));
        assert!(!blocks_replay(
            &json!({"type":"RuntimeException","message":"temporary processor unavailable λ"})
        ));
    }
}
