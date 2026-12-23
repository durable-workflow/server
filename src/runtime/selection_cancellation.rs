//! Cancel one retained activity or timer loser of a bounded Native selection.
use super::{Result, RuntimeError, memo_limits::COMMAND_BATCH_SIZE, refuse, selections, store::now, transaction::Transaction};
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
    /// The selection's first sequence and its number of leaves, from the
    /// group id. A group of children member makes it more than two.
    base: i64,
    size: i64,
    kind: &'a str,
    /// The worker doesn't know the ID of a step that the same completion
    /// started. The group and the sequence name it.
    identity: Option<&'a str>,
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
            .filter(|sequence| *sequence > index)
            .ok_or_else(invalid)?;
        let kind = command["operation_kind"]
            .as_str()
            .filter(|kind| matches!(*kind, "activity" | "timer"))
            .ok_or_else(invalid)?;
        let identity = match &command["operation_identity"] {
            Value::Null => None,
            identity => Some(identity.as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?),
        };
        // `select-calls:{base}:{size}`, in its canonical spelling. Member 0
        // opens the selection and member 1 closes it.
        let (base, size) = group
            .strip_prefix("select-calls:")
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(base, size)| Some((base.parse::<i64>().ok()?, size.parse::<i64>().ok()?)))
            .filter(|(base, size)| *base >= 1 && (2..=COMMAND_BATCH_SIZE).contains(size))
            .ok_or_else(invalid)?;
        let last = base.checked_add(size - 1).ok_or_else(invalid)?;
        if command["member_size"] != 1
            || group != format!("select-calls:{base}:{size}")
            || sequence != if index == 0 { base } else { last }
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
            base,
            size,
            kind,
            identity,
        })
    }

    fn matches_schedule(&self, id: &str, metadata: &Value) -> bool {
        self.identity.is_none_or(|identity| identity == id)
            && metadata["parallel_group_id"] == self.group
            && metadata["parallel_group_kind"] == "mixed"
            && metadata["parallel_group_mode"] == "select"
            && metadata["parallel_group_index"] == self.sequence - self.base
            && metadata["selection_member_index"] == self.index
            && metadata["selection_member_key"] == *self.key
            && metadata["selection_member_base_sequence"] == self.sequence
            && metadata["selection_member_kind"] == self.kind
            && metadata["selection_member_size"] == 1
    }

    /// The recorded winner is the other member, of a kind this loser may be
    /// paired with (Server #1808: a timer also loses to a child, a group of
    /// children or a condition wait).
    fn lost_to(&self, winner: &Value) -> bool {
        let winner_index = 1 - self.index;
        let winner_base = if self.index == 0 { self.base + 1 } else { self.base };
        winner["selection_group_id"] == self.group
            && winner["selection_group_base_sequence"] == self.base
            && winner["selection_group_size"] == self.size
            && winner["member_index"] == winner_index
            && winner["member_base_sequence"] == winner_base
            && winner["member_size"] == self.size - 1
            && winner["member_key"] != *self.key
            && winner["operation_kind"].as_str().is_some_and(|kind| {
                kind != self.kind && selections::pair_kind(self.kind, kind).is_some()
            })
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
        let identity;
        if member.kind == "activity" {
            let execution = Self::query("SELECT * FROM activity_executions WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(run_id).bind(member.sequence).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
            let metadata = selections::activity_metadata(DB::optional_document_row(&execution, "parallel_group_path")?)?;
            identity = DB::string(&execution, "id")?;
            if !member.matches_schedule(&identity, &metadata) {
                return Err(mismatch());
            }
            if !matches!(DB::string(&execution, "status")?.as_str(), "pending" | "running") {
                return Ok(());
            }
            let attempt = if let Some(id) = DB::optional_string(&execution, "current_attempt_id")? {
                Some(Self::query("SELECT * FROM activity_attempts WHERE workflow_run_id=$1 AND activity_execution_id=$2 AND id=$3")
                    .bind(run_id).bind(&identity).bind(&id).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?)
            } else {
                None
            };
            let updates_attempt = attempt.as_ref().map(|row| DB::string(row, "status")).transpose()?
                .is_some_and(|status| !matches!(status.as_str(), "cancelled" | "completed" | "failed"));
            tx.charge_rows(2 + usize::from(updates_attempt))?;
            let (payload, activity_task) = Self::cancel_activity_execution(tx, run_id, &execution, attempt.as_ref(), at, None, None).await?;
            Self::append(tx, run_id, "ActivityCancelled", payload, Some(&activity_task), None).await?;
        } else {
            let timer = Self::query("SELECT * FROM workflow_run_timers WHERE workflow_run_id=$1 AND sequence=$2")
                .bind(run_id).bind(member.sequence).fetch_optional(&mut **tx).await?.ok_or_else(mismatch)?;
            let payload = Self::timer_cancellation_payload(tx, run_id, &timer, at).await?;
            identity = DB::string(&timer, "id")?;
            if !member.matches_schedule(&identity, &payload) {
                return Err(mismatch());
            }
            if DB::string(&timer, "status")? != "pending" {
                return Ok(());
            }
            tx.charge_rows(2)?;
            Self::record_timer_cancellation(tx, run_id, &identity, payload, Some(task_id)).await?;
        }
        let receipt = json!({
            "selection_group_id": member.group, "member_key": member.key, "member_index": member.index,
            "member_base_sequence": member.sequence, "member_size": 1, "operation_kind": member.kind,
            "operation_identity": identity, "cancelled_at": super::cancellation_scopes::iso(at),
        });
        Self::append(tx, run_id, "SelectionOperationCancelled", receipt, Some(task_id), None).await
    }
}
