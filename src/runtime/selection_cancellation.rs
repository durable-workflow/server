//! Cancel one retained loser of the bounded Native activity/timer selection.
use super::{Result, RuntimeError, refuse, selections, store::now, transaction::Transaction};
use axum::http::StatusCode;
use serde_json::{Value, json};

pub(super) const COMMAND: &str = "cancel_selection_operation";
pub(super) const FIELDS: &[&str] = &[
    "type",
    "selection_group_id",
    "member_key",
    "member_index",
    "member_base_sequence",
    "member_size",
    "operation_kind",
    "operation_identity",
];

struct Member<'a> {
    group: &'a str,
    key: &'a Value,
    index: i64,
    sequence: i64,
    kind: &'a str,
    identity: &'a str,
}

fn invalid() -> RuntimeError {
    refuse(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_selection_cancellation",
    )
}

fn mismatch() -> RuntimeError {
    refuse(
        StatusCode::CONFLICT,
        "selection_cancellation_member_mismatch",
    )
}

impl<'a> Member<'a> {
    fn parse(command: &'a Value) -> Result<Self> {
        super::store::reject_fields(command, FIELDS)?;
        let group = command["selection_group_id"].as_str().ok_or_else(invalid)?;
        let key = &command["member_key"];
        let index = command["member_index"]
            .as_i64()
            .filter(|index| (0..2).contains(index))
            .ok_or_else(invalid)?;
        let sequence = command["member_base_sequence"]
            .as_i64()
            .filter(|base| *base > index)
            .ok_or_else(invalid)?;
        let kind = command["operation_kind"]
            .as_str()
            .filter(|kind| matches!(*kind, "activity" | "timer"))
            .ok_or_else(invalid)?;
        let identity = command["operation_identity"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(invalid)?;
        let base = sequence - index;
        if command["member_size"] != 1
            || base.checked_add(2).is_none()
            || group != format!("select-calls:{base}:2")
            || !(key.as_str().is_some_and(|key| !key.is_empty())
                || key.as_i64().is_some_and(|key| key >= 0))
        {
            return Err(invalid());
        }
        Ok(Self {
            group,
            key,
            index,
            sequence,
            kind,
            identity,
        })
    }

    fn matches_schedule(&self, physical_sequence: i64, metadata: &Value) -> bool {
        physical_sequence == self.sequence
            && metadata["parallel_group_id"] == self.group
            && metadata["parallel_group_kind"] == "mixed"
            && metadata["parallel_group_mode"] == "select"
            && metadata["parallel_group_index"] == self.index
            && metadata["selection_member_index"] == self.index
            && metadata["selection_member_key"] == *self.key
            && metadata["selection_member_base_sequence"] == self.sequence
            && metadata["selection_member_kind"] == self.kind
            && metadata["selection_member_size"] == 1
    }

    fn lost_to(&self, winner: &Value) -> bool {
        let base = self.sequence - self.index;
        let winner_index = 1 - self.index;
        let winner_kind = if self.kind == "activity" {
            "timer"
        } else {
            "activity"
        };
        winner["selection_group_id"] == self.group
            && winner["selection_group_base_sequence"] == base
            && winner["selection_group_size"] == 2
            && winner["member_index"] == winner_index
            && winner["member_base_sequence"] == base + winner_index
            && winner["member_size"] == 1
            && winner["member_key"] != *self.key
            && winner["operation_kind"] == winner_kind
            && winner["operation_identity"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
    }
}

pub(super) fn validate(command: &Value) -> Result<()> {
    Member::parse(command).map(|_| ())
}

store_methods! {
    pub(super) async fn cancel_selection_operation(
        tx: &mut Transaction<'_, DB>, run_id: &str, task_id: &str, command: &Value,
    ) -> Result<()> {
        let member = Member::parse(command)?;
        let winner = Self::query(DB::SELECTION_RESOLUTION_SQL).bind(run_id).bind(member.group)
            .fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
        if !member.lost_to(&DB::document_row(&winner, "payload")?) {
            return Err(mismatch());
        }
        let at = now();
        if member.kind == "activity" {
            let execution = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND id=$2")
                .bind(run_id).bind(member.identity).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
            let metadata = selections::activity_metadata(DB::optional_document_row(&execution, "parallel_group_path")?)?;
            if DB::string(&execution, "id")? != member.identity
                || !member.matches_schedule(DB::number(&execution, "sequence")?, &metadata)
            {
                return Err(mismatch());
            }
            if !matches!(DB::string(&execution, "status")?.as_str(), "pending" | "running") {
                return Ok(());
            }
            let attempt = if let Some(id) = DB::optional_string(&execution, "current_attempt_id")? {
                Some(Self::query("SELECT * FROM activity_attempts WHERE workflow_run_id=$1 AND activity_execution_id=$2 AND id=$3")
                    .bind(run_id).bind(member.identity).bind(&id).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?)
            } else {
                None
            };
            let updates_attempt = attempt.as_ref().map(|row| DB::string(row, "status")).transpose()?
                .is_some_and(|status| !matches!(status.as_str(), "cancelled" | "completed" | "failed"));
            tx.charge_rows(2 + usize::from(updates_attempt))?;
            let (payload, activity_task) = Self::cancel_activity_execution(tx, run_id, &execution, attempt.as_ref(), at, None, None).await?;
            Self::append(tx, run_id, "ActivityCancelled", payload, Some(&activity_task), None).await?;
        } else {
            let timer = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND id=$2")
                .bind(run_id).bind(member.identity).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
            let payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
            if DB::string(&timer, "id")? != member.identity
                || !member.matches_schedule(DB::number(&timer, "sequence")?, &payload)
            {
                return Err(mismatch());
            }
            if DB::string(&timer, "status")? != "pending" {
                return Ok(());
            }
            tx.charge_rows(2)?;
            Self::record_timer_cancellation(tx, run_id, member.identity, payload, Some(task_id)).await?;
        }
        let receipt = json!({
            "selection_group_id": member.group, "member_key": member.key, "member_index": member.index,
            "member_base_sequence": member.sequence, "member_size": 1, "operation_kind": member.kind,
            "operation_identity": member.identity, "cancelled_at": super::cancellation_scopes::iso(at),
        });
        Self::append(tx, run_id, "SelectionOperationCancelled", receipt, Some(task_id), None).await
    }
}
