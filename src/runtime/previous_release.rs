//! Reads the condition waits of a run that Server 3.76.0 started. There a
//! signal that left a condition false closed its wait, and the workflow opened
//! it again under the same `condition_wait_occurrence_id`, at a new sequence.
//! The open one is an open wait like any other. Only its place in a race or a
//! group is the first one's.
//!
//! This module, its callers and `selection_condition_identity` go away with
//! 3.78.0.
use serde_json::Value;

/// The logical wait an opening belongs to. Later Servers record none.
pub(super) fn occurrence(opening: &Value) -> Option<&str> {
    opening["condition_wait_occurrence_id"].as_str().filter(|id| !id.is_empty())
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
