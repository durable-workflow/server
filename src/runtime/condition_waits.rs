//! A condition wait opens once and ends once.
//!
//! The worker evaluates every open condition in each workflow task. It names
//! a wait whose condition is true ([`RESOLVE`]) and says nothing about the
//! others, which stay open. A wait ends with what is recorded first: its
//! condition, its time limit, another member of its race, or a cancellation.
//! Every path asks [`Waits::open_condition`] whether it is open.
//! See `docs/contracts/condition-waits.md`.
use super::{
    Result,
    backend::Backend,
    cooperative::{CLAIM_HISTORY_CUT, CLAIM_KEY, CLAIM_STARTED_AT},
    refuse,
    store::{Store, now},
    transaction::Transaction,
};
#[cfg(doc)]
use super::wait_history::Waits;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::BTreeSet;

/// The command that ends an open condition wait whose condition is true.
pub(super) const RESOLVE: &str = "resolve_condition_wait";
/// The named wait ended after the worker claimed the task. The task is
/// delivered again with the new history.
pub(super) const ENDED: &str = "condition_wait_ended";
/// The worker names a wait that wasn't open in the history it had.
const NOT_OPEN: &str = "condition_wait_not_open";

/// The wait a [`RESOLVE`] command names, by the sequence of its opening. The
/// worker knows it even for a wait that the same completion opens.
pub(super) fn resolved(command: &Value) -> Result<i64> {
    command["sequence"].as_i64().filter(|sequence| *sequence > 0)
        .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_condition_wait_sequence"))
}

/// The waits a completion's [`RESOLVE`] commands name.
pub(super) fn resolved_waits(commands: &[Value]) -> BTreeSet<i64> {
    commands.iter().filter(|command| command["type"] == RESOLVE).filter_map(|command| command["sequence"].as_i64()).collect()
}

/// Whether the command at `index` opens a wait that the next one ends, because
/// its condition was already true. Nothing waits then. `authored` is the run's
/// last sequence before these commands: a lower one names an older wait.
pub(super) fn opens_already_true(commands: &[Value], index: usize, authored: i64) -> bool {
    commands[index]["type"] == "open_condition_wait"
        && commands.get(index + 1).is_some_and(|next| {
            next["type"] == RESOLVE && next["sequence"].as_i64().is_some_and(|sequence| sequence > authored)
        })
}

/// The payload of `ConditionWaitOpened`: an optional key and fingerprint are
/// trimmed, and left out when empty.
pub(super) fn normalize_opening(payload: &mut Value) {
    for field in ["condition_key", "condition_definition_fingerprint"] {
        match payload[field].as_str().map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => payload[field] = json!(value),
            None => {
                payload.as_object_mut().unwrap().remove(field);
            }
        }
    }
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
    /// The history sequence at which a wait ended that these commands name
    /// and that was open in the history of the task's claim. An end that the
    /// task itself recorded is the repetition of a checkpoint.
    pub(super) async fn condition_ended_since_claim(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        commands: &[Value],
    ) -> Result<Option<i64>> {
        if !commands.iter().any(|command| command["type"] == RESOLVE) {
            return Ok(None);
        }
        let waits = Self::waits(tx, run_id).await?;
        let cut = DB::document_row(task, "payload")?[CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64();
        let task_id = DB::string(task, "id")?;
        for ended in resolved_waits(commands).into_iter().filter_map(|sequence| waits.condition_ended_at(sequence))
            .filter(|ended| cut.is_some_and(|cut| *ended > cut))
        {
            let event = Self::query("SELECT workflow_task_id FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(run_id).bind(ended).fetch_one(&mut **tx).await?;
            if DB::optional_string(&event, "workflow_task_id")?.as_ref() != Some(&task_id) {
                return Ok(Some(ended));
            }
        }
        Ok(None)
    }

    /// Ends the wait that a [`RESOLVE`] command names. The event keeps what
    /// the worker had when it evaluated the condition: the last event of its
    /// history and the time of its claim. Replay shows the condition the same
    /// signals, and the workflow goes on with the same time.
    pub(super) async fn resolve_condition_wait(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        command: &Value,
    ) -> Result<()> {
        // The run's waits aren't held across the writes below, or each further
        // reading would copy all of them.
        let (wait, opening) = Self::waits(tx, run_id).await?.open_condition(resolved(command)?)
            .map(|(wait, opening)| (wait.clone(), opening.clone()))
            .ok_or_else(|| refuse(StatusCode::CONFLICT, NOT_OPEN))?;
        let claim = &DB::document_row(task, "payload")?[CLAIM_KEY];
        let mut event = wait.satisfied(&opening);
        event["history_sequence"] = claim[CLAIM_HISTORY_CUT].clone();
        event["resolved_at"] = claim[CLAIM_STARTED_AT].clone();
        let task_id = &DB::string(task, "id")?;
        Self::append(tx, run_id, "ConditionWaitSatisfied", event, Some(task_id), None).await?;
        let group = super::activity_metadata::payload_for_path(&opening.payload);
        Self::wake_group_closed_during_claim(tx, run_id, task, &group).await?;
        Self::claim_wait_selection(tx, run_id, &group, "condition", &wait.id, "ConditionWaitSatisfied").await?;
        Self::cancel_wait_timeout(tx, run_id, &json!({"sequence": wait.sequence, "condition_wait_id": wait.id}), task_id, now()).await
    }

    /// The task that ended a group's wait can close the group with it. If
    /// another member ended after the task was claimed, its worker doesn't
    /// know that, and that member woke nobody because the group was still
    /// open. The workflow then gets another task.
    pub(super) async fn wake_group_closed_during_claim(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        task: &DB::Row,
        group: &serde_json::Map<String, Value>,
    ) -> Result<()> {
        let Some(path) = group.get("parallel_group_path").and_then(Value::as_array) else { return Ok(()) };
        if path.iter().any(super::selections::is_selection) {
            return Ok(());
        }
        let payload = DB::document_row(task, "payload")?;
        let Some(cut) = payload[CLAIM_KEY][CLAIM_HISTORY_CUT].as_i64() else { return Ok(()) };
        let mut closed_meanwhile = false;
        for event in Self::query(super::step_outcomes::RESOLUTION_AFTER_CUT_SQL).bind(run_id).bind(cut).bind(DB::string(task, "id")?)
            .fetch_all(&mut **tx).await?
        {
            closed_meanwhile |= super::activity_metadata::path(&DB::document_row(&event, "payload")?).iter()
                .any(|member| path.iter().any(|entry| entry["parallel_group_id"] == member["parallel_group_id"]));
        }
        let metadata = Value::Object(group.clone());
        if closed_meanwhile && Self::all_groups_closed(tx, run_id, &metadata).await? {
            Self::selection_resume(tx, run_id, &DB::string(task, "queue")?, json!({}), &metadata, true).await?;
        }
        Ok(())
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_names_its_wait_by_a_sequence() {
        assert_eq!(resolved(&json!({"type": RESOLVE, "sequence": 4})).unwrap(), 4);
        for sequence in [json!(null), json!(0), json!(-1), json!("4"), json!(1.5)] {
            assert!(resolved(&json!({"type": RESOLVE, "sequence": sequence})).is_err(), "{sequence}");
        }
        assert!(resolved(&json!({"type": RESOLVE})).is_err());
    }
}
