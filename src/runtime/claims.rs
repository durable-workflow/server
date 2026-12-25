//! What a workflow task's payload keeps about its claim.
use serde_json::Value;

/// The claim in the payload.
pub(super) const CLAIM_KEY: &str = "_server_workflow_claim";
/// The history that a workflow task was handed out with, as the run's last
/// history sequence then.
pub(super) const CLAIM_HISTORY_CUT: &str = "workflow_update_claim_history_sequence";
/// When the claim began. The workflow goes on with this time after a
/// condition that this claim found true.
pub(super) const CLAIM_STARTED_AT: &str = "started_at";
/// Marks the workflow task that a run got while nothing was open: from a repair,
/// or after a task that recorded something (Server #2225).
pub(super) const IDLE_REPAIR: &str = "idle_repair";
/// What the closing event keeps of a cancellation that the workflow was never
/// given: it had ended by itself.
pub(super) const TOO_LATE: &str = "cancellation_too_late";
/// The state of a run that got a turn while nothing was open, and still has
/// nothing open after it.
pub(super) const WAITS_FOR_UNKNOWN: &str = "waiting_for_unknown";

/// The last history event the claim was handed out with. A worker may have read
/// newer ones since.
pub(super) fn known_history(payload: &Value) -> i64 {
    payload[CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64().unwrap_or(0)
}
