//! Reads the condition waits of a run that Server 3.76.0 started. There a
//! signal that left a condition false closed its wait, and the workflow opened
//! it again under the same `condition_wait_occurrence_id`, at a new sequence.
//! The open one is an open wait like any other. Only its place in a race or a
//! group is the first one's.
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
