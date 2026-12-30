//! A completion that no repeat can make valid (.github#989).
//!
//! The Server marks its run as blocked, as one that no worker can replay: the
//! run says why, its tries get a growing pause, and it goes on once the code is
//! corrected. In doubt a refusal isn't permanent, and the task comes again as
//! before.
use super::RuntimeError;
use axum::http::StatusCode;
use serde_json::{Value, json};

/// What the workflow task's payload keeps of the refusal, for the worker's
/// report about the same attempt.
pub(super) const MARK: &str = "refused_completion";

/// How many tries in a row fail with the same text before the run counts as
/// blocked. The fifth comes after about 15 seconds, so that a short outage
/// marks nothing.
pub(super) const SAME_FAILURES: i64 = 5;
const SAME: &str = "workflow_task_same_failures";

/// The reasons that are about a command's own values. A command, a field or an
/// option that this Server doesn't know isn't among them: a newer Server may.
const VALUES: &[&str] = &[
    "invalid_activity_failure_identity",
    "invalid_activity_retry_policy",
    "invalid_child_retry_policy",
    "invalid_child_selection_await",
    "invalid_child_timeout",
    "invalid_child_timeout_cleanup",
    "invalid_condition_timeout",
    "invalid_condition_wait_sequence",
    "invalid_continue_as_new_arguments",
    "invalid_payload_envelope",
    "invalid_scope_cancellation_request",
    "invalid_selection_cancellation",
    "invalid_signal_arguments",
    "invalid_signal_external_target",
    "invalid_signal_name",
    "invalid_signal_timeout",
    "invalid_timer_delay",
    "invalid_update_failure",
    "invalid_update_result",
    "invalid_version_marker",
    "invalid_workflow_failure",
    "invalid_workflow_failure_interruption",
    "invalid_workflow_stream_command",
    "structural_limit_exceeded",
    "workflow_memo_validation_failed",
    "workflow_timeout_storage_range",
];

/// The other reasons that a completion can answer with a 422. They depend on
/// the worker, on this Server or on the storage, or it isn't certain. None of
/// them marks a run. `scripts/ci/claim_refusals.py` fails if a reason is on
/// neither list.
const OTHERS: &[&str] = &[
    "cancellation_delivery_boundary_not_available",
    "development_parallel_group_unqualified",
    "development_selection_shape_unqualified",
    "external_payload_integrity_mismatch",
    "external_payload_unsupported",
    "invalid_cancellation_delivery",
    "invalid_cancellation_reason",
    "invalid_child_payload_codec",
    "invalid_commands",
    "invalid_continuation_tail",
    "invalid_external_payload_datum",
    "invalid_page_size",
    "invalid_request",
    "invalid_target_build",
    "invalid_update_arguments",
    "invalid_worker_definition",
    "invalid_worker_session",
    "parallel_group_wait_cancellation_unqualified",
    "payload_envelope_unsupported",
    "promoted_build_unavailable",
    "protected_signal_contract_validation_unavailable",
    "protected_update_result_required",
    "sticky_history_suffix_not_supported",
    "timeout_cleanup_not_supported",
    "unsupported_child_options",
    "unsupported_payload_codec",
    "unsupported_request_field",
    "unsupported_target_build",
    "unsupported_version_marker_field",
    "unsupported_workflow_command",
    "validation_failed",
];

pub(super) struct Refusal {
    /// For the run's page.
    pub(super) text: String,
    /// The first refused command, if the refusal says it.
    pub(super) index: Option<usize>,
}

/// The refusal of a completion because of its commands' values.
pub(super) fn permanent(error: &RuntimeError) -> Option<Refusal> {
    let unnamed = |reason: &str| {
        debug_assert!(VALUES.contains(&reason) || OTHERS.contains(&reason), "say in refused_commands.rs whether a repeat can help: {reason}");
        VALUES.contains(&reason)
            .then(|| Refusal { text: format!("The Server refuses a command of this workflow task: {reason}."), index: None })
    };
    match error {
        RuntimeError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, reason } => unnamed(reason),
        RuntimeError::Protocol { status: StatusCode::UNPROCESSABLE_ENTITY, response } => {
            let Some(fields) = response["validation_errors"].as_object().filter(|fields| !fields.is_empty()) else {
                let refusal = unnamed(response["reason"].as_str()?)?;
                return Some(match response["message"].as_str() {
                    Some(message) => Refusal { text: message.to_owned(), ..refusal },
                    None => refusal,
                });
            };
            // An error of the claim's own fields says nothing about the workflow.
            let index = |field: &String| field.strip_prefix("commands.")?.split('.').next()?.parse::<usize>().ok();
            let first = fields.keys().map(index).collect::<Option<Vec<_>>>()?.into_iter().min();
            let messages: Vec<&str> = fields.values().filter_map(Value::as_array).flatten().filter_map(Value::as_str).collect();
            Some(Refusal { text: messages.join(" "), index: first })
        }
        _ => None,
    }
}

/// The refusal of a checkpoint whose commands don't begin where the history
/// ends: it may have them already.
pub(super) const OTHER_START: &str = "local_activity_checkpoint_sequence_mismatch";

/// The refusals that say that the claim or the run is over.
const OVER: &[&str] = &["task_not_leased", "lease_expired", "lease_owner_mismatch", "workflow_task_attempt_mismatch", "stale_worker_registration",
    "workflow_claim_mismatch", "workflow_claim_expired", "run_closed", "run_deadline_expired", "cancellation_deadline_expired"];

/// The reason for which the finished local activities of a refused completion
/// or checkpoint are recorded, or `None`. A fault of the storage isn't a
/// refusal: the worker sends the same request again.
pub(super) fn answered(error: &RuntimeError) -> Option<&str> {
    let (status, reason) = match error {
        RuntimeError::Refused { status, reason } => (*status, *reason),
        RuntimeError::Protocol { status, response } => (*status, response["reason"].as_str().unwrap_or("refused")),
        _ => return None,
    };
    (matches!(status, StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY)
        && !OVER.contains(&reason) && !reason.ends_with("_checkpoint_sequence_mismatch") && !reason.ends_with("_checkpoint_mismatch")).then_some(reason)
}

/// What a refusal needs of its completion or checkpoint: the claim, and the
/// commands up to the last finished local activity. Only these are copied, so
/// that a completion without local activities copies none of its commands. A
/// new behavior flag goes with its whole completion, and so do the commands
/// that were made under it.
pub(super) fn claim_and_finished(body: &Value) -> Value {
    let commands = body["commands"].as_array().filter(|_| body.get("sdk_behavior_flags").is_none())
        .map(Vec::as_slice).unwrap_or_default();
    json!({"lease_owner": body["lease_owner"], "workflow_task_attempt": body["workflow_task_attempt"],
        "registration_token": body["registration_token"], "start_sequence": body["start_sequence"], "commands": &commands[..finished(commands)]})
}

/// Where the commands end after their last finished local activity, or 0.
pub(super) fn finished(commands: &[Value]) -> usize {
    commands.iter().rposition(|command| command["type"] == "record_local_activity").map_or(0, |index| index + 1)
}

/// The text of the refusal of this attempt's completion.
pub(super) fn of_attempt<'a>(payload: &'a Value, attempt: &Value) -> Option<&'a str> {
    payload[MARK]["message"].as_str().filter(|_| payload[MARK]["workflow_task_attempt"] == *attempt)
}

/// Counts a failed try and says whether the run failed often enough with the
/// same text. Another text begins again, and a success ends the task.
pub(super) fn repeats(payload: &mut Value, last: Option<&str>, text: &str) -> bool {
    let before = payload[SAME].as_i64().filter(|_| last == Some(text) && !text.is_empty()).unwrap_or(0);
    let now = before.saturating_add(1);
    payload[SAME] = json!(now);
    now >= SAME_FAILURES
}

/// Another task of the run takes over the count.
pub(super) fn carry(from: &Value, to: &mut Value) {
    to[SAME] = from[SAME].clone();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(errors: Value) -> RuntimeError {
        RuntimeError::Protocol { status: StatusCode::UNPROCESSABLE_ENTITY,
            response: json!({"reason":"validation_failed","validation_errors":errors}) }
    }

    #[test]
    fn only_a_commands_own_values_are_permanent() {
        let refusal = permanent(&refused(json!({"commands.12.queue":["A."],"commands.3.activity_type":["B."]}))).unwrap();
        assert_eq!((refusal.text.len(), refusal.index), (5, Some(3)));
        for error in [
            refused(json!({"commands.0.queue":["A."],"lease_owner":["B."]})),
            refused(json!({"commands":["The commands field is required."]})),
            RuntimeError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, reason: "unsupported_workflow_command" },
            RuntimeError::Refused { status: StatusCode::CONFLICT, reason: "invalid_timer_delay" },
            RuntimeError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, reason: "external_payload_integrity_mismatch" },
        ] {
            assert!(permanent(&error).is_none(), "{error:?}");
        }
        assert!(permanent(&RuntimeError::Refused { status: StatusCode::UNPROCESSABLE_ENTITY, reason: "invalid_timer_delay" })
            .is_some_and(|refusal| refusal.text.contains("invalid_timer_delay") && refusal.index.is_none()));
    }

    #[test]
    fn the_same_text_five_times_in_a_row_counts() {
        let mut payload = json!({});
        let mut last: Option<&str> = None;
        let mut fails = |text: &'static str| { let often = repeats(&mut payload, last, text); last = Some(text); often };
        assert_eq!([fails("a"), fails("a"), fails("a"), fails("a"), fails("b")], [false; 5]);
        assert_eq!([fails("a"), fails("a"), fails("a"), fails("a"), fails("a"), fails("a")], [false, false, false, false, true, true]);
        assert_eq!([(); 6].map(|()| fails("")), [false; 6], "a report without a text says nothing");
    }
}
