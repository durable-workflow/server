//! Reads what Server 3.76.0 stored in another form.
//!
//! The condition waits of a run that was started there: a signal that left a condition false closed its wait, and the workflow opened
//! it again under the same `condition_wait_occurrence_id`, at a new sequence.
//! The open one is an open wait like any other. Only its place in a race or a
//! group is the first one's.
//!
//! The timeouts of a schedule's action: a number sent as text was stored as
//! text.
//!
//! This module and its callers go away with 3.78.0.
use super::{Result, backend::Backend, refuse, selections, store::Store, transaction::Transaction};
use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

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

pub(super) fn reopened_condition(payload: &Value) -> bool {
    payload["parallel_group_mode"] == "select"
        && payload["selection_member_kind"] == "condition"
        && matches!(
            (payload["sequence"].as_i64(), payload["selection_member_base_sequence"].as_i64()),
            (Some(physical), Some(logical)) if physical > logical
        )
}

impl<DB: Backend> Store<DB>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    DB::Arguments: IntoArguments<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> Option<&'q str>: Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: Encode<'q, DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB>,
    usize: ColumnIndex<DB::Row>,
{
    /// The wait that first stood in this member's place of a race.
    pub(super) async fn selection_condition_identity(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        entry: &Value,
        wait_id: &str,
    ) -> Result<String> {
        let waits = Self::waits(tx, run_id).await?;
        let mismatch = || refuse(StatusCode::CONFLICT, "selection_resolution_mismatch");
        let opening = waits.condition_opening(wait_id).ok_or_else(mismatch)?;
        if !reopened_condition(&opening.payload) {
            return Ok(wait_id.into());
        }
        waits.condition(selections::member_position(entry))
            .filter(|(_, first)| occurrence(&first.payload) == occurrence(&opening.payload))
            .map(|(wait, _)| wait.id.clone()).ok_or_else(mismatch)
    }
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
