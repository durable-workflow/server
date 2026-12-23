//! Reads what Server 3.76.0 stored in another form.
//!
//! The condition waits of a run that was started there: a signal that left a
//! condition false closed its wait, and the workflow opened it again under the
//! same `condition_wait_occurrence_id`, at a new sequence. The open one is an
//! open wait like any other. Only its place in a race or a group is the first
//! one's.
//!
//! The timeouts of a schedule's action: a number sent as text was stored as
//! text.
//!
//! This module, its callers and `selection_condition_identity` go away with
//! 3.78.0.
use serde_json::Value;

/// The logical wait an opening belongs to. Later Servers record none.
pub(super) fn occurrence(opening: &Value) -> Option<&str> {
    opening["condition_wait_occurrence_id"].as_str().filter(|id| !id.is_empty())
}

/// A schedule's stored action, with its timeouts as numbers.
pub(super) fn schedule_action(mut action: Value) -> Value {
    for field in ["execution_timeout_seconds", "run_timeout_seconds"] {
        if let Some(seconds) = action[field].as_str().and_then(|text| text.trim().parse::<i64>().ok()) {
            action[field] = Value::from(seconds);
        }
    }
    action
}

/// Where the condition wait stands that first opened at `sequence`: at the last
/// opening of its occurrence. Any other step stays at its sequence.
pub(super) fn last_opening<'a>(openings: impl Iterator<Item = &'a Value> + Clone, sequence: i64) -> i64 {
    let Some(wait) = openings.clone().find(|opening| opening["sequence"] == sequence).and_then(occurrence) else {
        return sequence;
    };
    openings.filter(|opening| occurrence(opening) == Some(wait)).filter_map(|opening| opening["sequence"].as_i64()).max().unwrap_or(sequence)
}

pub(super) fn reopened_condition(payload: &Value) -> bool {
    payload["parallel_group_mode"] == "select"
        && payload["selection_member_kind"] == "condition"
        && matches!(
            (payload["sequence"].as_i64(), payload["selection_member_base_sequence"].as_i64()),
            (Some(physical), Some(logical)) if physical > logical
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_schedules_timeout_stored_as_text_is_a_number() {
        let read = schedule_action(json!({"workflow_type":"echo","execution_timeout_seconds":"90","run_timeout_seconds":30}));
        assert_eq!(read, json!({"workflow_type":"echo","execution_timeout_seconds":90,"run_timeout_seconds":30}));
        let without = json!({"workflow_type":"echo"});
        assert_eq!(schedule_action(without.clone()), without);
    }
}
