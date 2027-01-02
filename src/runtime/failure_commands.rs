//! The names of the failures the Server creates itself, and portable
//! published FailureFactory rules shared by worker commands.
//!
//! Server #2114: a failure carries a class name only if a program sent one.
//! The Server's own failures have a type from the constants below. The row in
//! `workflow_failures` has no type column. It holds an empty class then, which
//! [`recorded_class`] reads as none.

/// The worker of an activity was lost: its lease expired or it deregistered.
/// `failure_reason` says which.
pub(super) const ACTIVITY_LEASE_EXPIRED: &str = "activity_lease_expired";
/// The activity needed a worker session that has ended and that no other worker
/// may go on with. `worker_session_reason` says what ended it.
pub(super) const WORKER_SESSION_ENDED: &str = "worker_session_ended";
pub(super) const ACTIVITY_TIMED_OUT: &str = "activity_timed_out";
pub(super) const WORKFLOW_TIMED_OUT: &str = "workflow_timed_out";
pub(super) const WORKFLOW_CANCELLED: &str = "workflow_cancelled";
pub(super) const WORKFLOW_TERMINATED: &str = "workflow_terminated";
pub(super) const STRUCTURAL_LIMIT_EXCEEDED: &str = "structural_limit_exceeded";

/// A failure row's class, if a program sent one.
pub(super) fn recorded_class(stored: Option<String>) -> Option<String> {
    stored.filter(|class| !class.is_empty())
}

pub(super) fn category(exception_class: &str, message: &str) -> &'static str {
    let class = exception_class
        .trim_start_matches('\\')
        .to_ascii_lowercase();
    match class.as_str() {
        "workflow\\v2\\exceptions\\structurallimitexceededexception" => "structural_limit",
        "workflow\\v2\\exceptions\\unsupportedworkflowyieldexception"
        | "workflow\\v2\\exceptions\\straightlineworkflowrequiredexception" => "task_failure",
        "illuminate\\database\\queryexception"
        | "pdoexception"
        | "illuminate\\queue\\maxattemptsexceededexception" => "internal",
        _ => {
            let lower = message.to_ascii_lowercase();
            if [
                "timed out",
                "timeout exceeded",
                "execution deadline",
                "run deadline",
            ]
            .iter()
            .any(|marker| lower.contains(marker))
            {
                "timeout"
            } else if message.starts_with("Structural limit exceeded:") {
                "structural_limit"
            } else {
                "application"
            }
        }
    }
}

pub(super) fn default_non_retryable(class: &str) -> bool {
    class
        .trim_start_matches('\\')
        .eq_ignore_ascii_case("Workflow\\Exceptions\\NonRetryableException")
}
