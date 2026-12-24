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
use axum::http::StatusCode;
use serde_json::json;
use sqlx::Error;

/// How many tasks one poll sets aside before it gives up. The next poll goes on
/// from there.
pub(super) const TRIES: usize = 20;

/// The reason of a run whose history is too long to work out a cancellation.
pub(super) const TOO_LONG: &str = "cancellation_inventory_exceeds_budget";

/// The task a poll is working on.
#[derive(Debug, Clone)]
pub(super) struct HandOut {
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
            "error": error.storage_diagnostic().unwrap_or_else(|| json!(error.safe_reason()))});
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
            if error.storage_diagnostic().is_some() {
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
        RuntimeError::Refused { status, reason } => refused(*status, reason).then(|| format!("Its history or its task breaks a rule: {reason}.")),
        RuntimeError::Protocol { status, response } => {
            let reason = response["reason"].as_str().unwrap_or("no reason given");
            refused(*status, reason).then(|| format!("Its history or its task breaks a rule: {reason}."))
        }
        _ => None,
    }
}

/// Class 22 is a data exception: the statement is right, and a stored value
/// doesn't fit. PostgreSQL and MySQL use the same class.
fn sqlstate(code: &str) -> bool {
    code.len() == 5 && code.starts_with("22")
}

/// SQLite has no code of its own for stored JSON that it can't read. A wrong
/// statement has the same code, so the message decides.
fn sqlite(code: &str, message: &str) -> bool {
    code == "1" && message == "malformed JSON"
}

/// A refusal about the worker or its poll isn't the task's fault, and neither
/// is one that asks to come back later.
fn refused(status: StatusCode, reason: &str) -> bool {
    reason == TOO_LONG
        || status.is_client_error()
            && !matches!(reason, "worker_not_registered" | "task_queue_mismatch" | "poll_cached_task_expired" | "worker_draining"
                | "poll_request_task_kinds_conflict" | "stale_worker_registration" | "lease_registration_token_required"
                | "worker_registration_lost_authority" | "sdk_behavior_flags_reader_not_negotiated" | "staged_workflow_patches_not_negotiated")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn refusal(status: StatusCode, reason: &'static str) -> RuntimeError {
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
            ("a history that is too long", refusal(StatusCode::SERVICE_UNAVAILABLE, TOO_LONG), true),
            ("an event that is too large", refusal(StatusCode::PAYLOAD_TOO_LARGE, "history_event_exceeds_page_budget"), true),
            ("a task payload of another shape", refusal(StatusCode::CONFLICT, "invalid_workflow_task_payload"), true),
            ("a refusal with an answer", RuntimeError::Protocol { status: StatusCode::CONFLICT, response: json!({"reason": "child_call_mismatch"}) }, true),
            ("another worker", refusal(StatusCode::CONFLICT, "worker_not_registered"), false),
            ("storage under pressure", refusal(StatusCode::SERVICE_UNAVAILABLE, "storage_pressure"), false),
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
        for (code, own) in [("22P05", true), ("22021", true), ("22032", true), ("22003", true), ("08006", false), ("40001", false), ("40P01", false),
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
