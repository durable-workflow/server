//! What a workflow task's payload keeps about its claim.
use super::{Result, refuse};
use axum::http::StatusCode;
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

/// Which of a run's claims came later: the one that knows more of the history.
/// A Server whose clock is behind hands out several tasks at the time of the
/// run's last event, and another Server can have made them. So neither their
/// times nor their IDs tell.
pub(super) fn order_of_claims(payload: Option<&Value>) -> i64 {
    payload.and_then(|payload| payload[CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64()).unwrap_or(i64::MAX)
}

/// The latest of a run's tasks that were handed out at the same time, with its payload.
pub(super) fn last_claim<T>(tasks: Vec<T>, payload: impl Fn(&T) -> Result<Option<Value>>) -> Result<Option<(T, Option<Value>)>> {
    let tasks: Vec<_> = tasks.into_iter().map(|task| payload(&task).map(|payload| (task, payload))).collect::<Result<_>>()?;
    Ok(tasks.into_iter().max_by_key(|(_, payload)| order_of_claims(payload.as_ref())))
}

/// More than one at the same time: see [`last_claim`].
pub(super) const LAST_FINISHED_SQL: &str = "SELECT payload FROM workflow_tasks WHERE workflow_run_id=$1 AND task_type='workflow' AND status='completed' \
    AND leased_at=(SELECT MAX(leased_at) FROM workflow_tasks WHERE workflow_run_id=$2 AND task_type='workflow' AND status='completed')";

/// On the run and on each application: the last history event that the workflow
/// knew when its last task left the run waiting. An SDK needs it to place the
/// message (`docs/contracts/workflow-messages.md`).
pub(super) const SEEN_THROUGH: &str = "seen_through";

/// The last history event that the workflow's code was given in this task: the
/// `history_through` of a worker that read history again meanwhile, or the one
/// that the task was handed out with. `last` is the run's last event.
pub(super) fn given_history(payload: &Value, body: &Value, last: i64) -> Result<i64> {
    let known = known_history(payload);
    match body.get("history_through") {
        None | Some(Value::Null) => Ok(known),
        Some(through) => through.as_i64().filter(|through| (known..=last).contains(through))
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_history_through")),
    }
}
