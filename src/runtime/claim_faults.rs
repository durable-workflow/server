//! Whose fault is it when the Server can't hand out a task (Server #2210)?
//!
//! A run that can't be handled must never keep the other runs of its queue
//! from getting tasks. So a task that fails for a reason of its own is set
//! aside for a while, and the poll takes the next one. If the storage is
//! unavailable, the poll fails as a whole and nothing is set aside: otherwise a
//! short outage would mark every run.
//!
//! In doubt it isn't the task's fault.
use super::RuntimeError;
use serde_json::json;
use sqlx::Error;

/// How many tasks one poll sets aside before it gives up. The next poll goes on
/// from there.
pub(super) const TRIES: usize = 20;

/// The reason of a run whose history is too long to work out the cancellation of a scope.
pub(super) const TOO_LONG: &str = "history_too_long_for_cancellation_scope";

/// The refusals that name what is stored for the run: its history, its task, or
/// what belongs to them.
///
/// `scripts/ci/claim_refusals.py` walks through everything that a poll can answer
/// after it has chosen a task. It fails if a reason is on neither list.
const OWN: &[&str] = &[
    TOO_LONG,
    "cancellation_inventory_exceeds_budget",
    "cancellation_deadline_expired",
    "cancellation_deadline_missing",
    "cancellation_parent_context_unavailable",
    "cancellation_request_missing",
    "cancellation_scope_activity_fence_not_recorded",
    "cancellation_scope_authority_expired",
    "cancellation_scope_history_invalid",
    "cancellation_scope_not_recorded",
    "cancellation_scope_parent_mismatch",
    "cancellation_scope_parent_request_unavailable",
    "cancellation_scope_request_history_invalid",
    "child_call_mismatch",
    "command_sequence_exhausted",
    "development_parallel_group_unqualified",
    "development_selection_shape_unqualified",
    "history_budget_unavailable",
    "history_event_exceeds_page_budget",
    "history_sequence_exhausted",
    "invalid_activity_retry_policy",
    "invalid_bound_command_contract",
    "invalid_cancellation_reason",
    "invalid_child_retry_policy",
    "invalid_child_timeout",
    "invalid_history_sequence",
    "invalid_request",
    "invalid_sdk_behavior_flags_history",
    "invalid_stored_activity_retry_policy",
    "invalid_stored_wait",
    "invalid_worker_session",
    "invalid_workflow_task_payload",
    "query_task_attempt_exhausted",
    "run_closed",
    "selection_resolution_mismatch",
    "task_attempt_exhausted",
    "unsupported_child_parent_links",
    "unsupported_stored_integer",
    "unsupported_stored_timestamp",
    "workflow_memo_validation_failed",
    "workflow_turn_activity_outcome_mismatch",
    "workflow_turn_application_mismatch",
    "workflow_turn_application_ordinal_exhausted",
    "workflow_turn_child_outcome_mismatch",
    "workflow_turn_command_outcome_mismatch",
    "workflow_turn_group_wake_mismatch",
    "workflow_turn_history_gap",
    "workflow_turn_sequence_exhausted",
    "workflow_turn_timer_outcome_mismatch",
];

/// The refusals that are about the worker, its poll or this Server, or where it
/// isn't certain. None of them sets a task aside.
const OTHERS: &[&str] = &[
    "cancellation_codec_unavailable",
    "group_commit_boundary",
    "invalid_query_configuration",
    "invalid_worker_definition",
    "query_task_not_found",
    "root_scope_requires_run_cancellation",
    "rust_capability_not_implemented",
    "task_queue_mismatch",
    "update_closure_requires_terminal_run",
    "validation_failed",
    "wait_position_not_applied",
    "worker_registration_identity_unavailable",
    "worker_registration_lost_authority",
];

/// What a poll is working on: a row of `workflow_tasks`, or a query or a
/// validation. Those two end by themselves after seconds, so a failed one gets
/// no mark; it is left out in memory, under this name.
#[derive(Debug, Clone)]
pub(super) struct HandOut {
    pub(super) short_lived: Option<&'static str>,
    pub(super) task_id: String,
    pub(super) run_id: String,
}

/// A task that can't be handed out, and why.
#[derive(Debug)]
pub struct Fault {
    pub(super) task: HandOut,
    pub(super) why: String,
    pub(super) cause: RuntimeError,
}

impl HandOut {
    /// The log line of a failure: the task and the kind of error, and nothing
    /// that is stored.
    pub(super) fn log(&self, event: &str, error: &RuntimeError) {
        let line = json!({"event": event, "task_id": self.task_id, "run_id": self.run_id,
            "error": error.bounded()});
        eprintln!("{line}");
    }
}

/// `error` with the task that caused it, if it is the task's own fault. If it
/// is the storage's, or in doubt, the log names the task.
pub(super) fn blame(task: Option<HandOut>, error: RuntimeError) -> RuntimeError {
    let Some(task) = task else { return error };
    match of_task(&error) {
        Some(why) => RuntimeError::TaskFault(Box::new(Fault { task, why, cause: error })),
        None => {
            let unknown = refusal(&error).is_some_and(|reason| !OTHERS.contains(&reason));
            debug_assert!(!unknown, "say in claim_faults.rs whose fault it is: {error:?}");
            if unknown || error.storage_diagnostic().is_some() {
                task.log("task_hand_out_failed", &error);
            }
            error
        }
    }
}

/// Why this task can't be handed out, in words for the run's page, or nothing
/// when it isn't the task's fault. It never has text from the driver or from
/// stored data.
pub(super) fn of_task(error: &RuntimeError) -> Option<String> {
    let unreadable = |detail: &str| Some(format!("Something that is stored for this run can't be read ({detail})."));
    match error {
        RuntimeError::Json(_) => unreadable("invalid JSON"),
        RuntimeError::Database(Error::ColumnDecode { .. } | Error::Decode(_)) => unreadable("unexpected type or format"),
        RuntimeError::Database(Error::RowNotFound) => Some("Something that belongs to this run is missing.".into()),
        RuntimeError::Database(Error::Database(error)) => {
            let code = error.code().unwrap_or_default().into_owned();
            if error.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
                return sqlite(&code, error.message()).then(|| unreadable("invalid JSON")).flatten();
            }
            sqlstate(&code).then(|| unreadable(&format!("SQLSTATE {code}"))).flatten()
        }
        _ => refusal(error).filter(|reason| OWN.contains(reason)).map(|reason| format!("Its history or its task breaks a rule: {reason}.")),
    }
}

pub(super) fn too_long(error: &RuntimeError) -> bool {
    refusal(error) == Some(TOO_LONG)
}

/// The reason of a refusal, without its answer.
fn refusal(error: &RuntimeError) -> Option<&str> {
    match error {
        RuntimeError::Refused { reason, .. } => Some(reason),
        RuntimeError::Protocol { response, .. } => Some(response["reason"].as_str().unwrap_or_default()),
        _ => None,
    }
}

/// Class 22 is a data exception: the statement is right, and a stored value
/// doesn't fit. PostgreSQL and MySQL use the same class. A text that is too long
/// (22001) is one that is being written, and it can come from the poll.
fn sqlstate(code: &str) -> bool {
    code.len() == 5 && code.starts_with("22") && code != "22001"
}

/// SQLite has no code of its own for stored JSON that it can't read. A wrong
/// statement has the same code, so the message decides.
fn sqlite(code: &str, message: &str) -> bool {
    code == "1" && message == "malformed JSON"
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use serde_json::json;

    fn refused(status: StatusCode, reason: &'static str) -> RuntimeError {
        RuntimeError::Refused { status, reason }
    }

    #[test]
    fn a_broken_row_is_the_tasks_fault_and_an_outage_is_not() {
        let json = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let io = || std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        for (what, error, own) in [
            ("a payload that can't be parsed", RuntimeError::Json(json), true),
            ("a column of another type", RuntimeError::Database(Error::Decode("x".into())), true),
            ("a missing row", RuntimeError::Database(Error::RowNotFound), true),
            ("a history that is too long", refused(StatusCode::UNPROCESSABLE_ENTITY, TOO_LONG), true),
            ("an event that is too large", refused(StatusCode::PAYLOAD_TOO_LARGE, "history_event_exceeds_page_budget"), true),
            ("a task payload of another shape", refused(StatusCode::CONFLICT, "invalid_workflow_task_payload"), true),
            ("a refusal with an answer", RuntimeError::Protocol { status: StatusCode::CONFLICT, response: json!({"reason": "child_call_mismatch"}) }, true),
            // On neither list, whatever its status.
            ("a refusal that nobody has thought about", refused(StatusCode::CONFLICT, "added_next_month"), false),
            ("another worker", refused(StatusCode::CONFLICT, "worker_not_registered"), false),
            ("storage under pressure", refused(StatusCode::SERVICE_UNAVAILABLE, "storage_pressure"), false),
            ("a lost connection", RuntimeError::Database(Error::Io(io())), false),
            ("no free connection", RuntimeError::Database(Error::PoolTimedOut), false),
            ("a missing column", RuntimeError::Database(Error::ColumnNotFound("x".into())), false),
            ("a file", RuntimeError::Io(io()), false),
            ("a full queue of transitions", RuntimeError::TransitionQueueTimeout, false),
        ] {
            assert_eq!(of_task(&error).is_some(), own, "{what}");
        }
    }

    #[test]
    fn only_a_data_exception_is_the_rows_fault() {
        // PostgreSQL and MySQL.
        for (code, own) in [("22P05", true), ("22021", true), ("22032", true), ("22003", true), ("22001", false), ("08006", false), ("40001", false), ("40P01", false),
            ("42703", false), ("42S22", false), ("42000", false), ("53100", false), ("57014", false), ("28000", false), ("HY000", false), ("XX001", false), ("", false)]
        {
            assert_eq!(sqlstate(code), own, "{code}");
        }
        for (code, message, own) in [("1", "malformed JSON", true), ("1", "no such column: x", false), ("5", "database is locked", false),
            ("13", "database or disk is full", false), ("11", "database disk image is malformed", false)]
        {
            assert_eq!(sqlite(code, message), own, "{code} {message}");
        }
    }
}
