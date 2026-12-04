use axum::http::StatusCode;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

use super::{Result, backend::Backend, refuse, store::Store, transaction::Transaction};

pub(super) const ENROLLMENT: &str = "_server_workflow_turn_enrollment";
pub(super) const CLAIM_ORDINAL: &str = "_server_workflow_turn_ordinal";

pub(super) enum Claim {
    Legacy,
    Open(i64),
    OtherWriter,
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
    #[cfg(debug_assertions)]
    pub(super) fn with_workflow_turn_recording(&self) -> Self {
        let mut store = self.in_namespace(&self.namespace);
        store.record_workflow_turns = true;
        store
    }

    /// Use the same transition as the lease. The start cut belongs to the
    /// first attempt, and later claims of the same open turn keep it.
    pub(super) async fn record_workflow_turn_claim(
        tx: &mut Transaction<'_, DB>,
        run: &DB::Row,
        task_id: &str,
        enrolled_at_start: bool,
    ) -> Result<Claim> {
        let run_id = DB::string(run, "id")?;
        let latest = Self::query("SELECT turn_sequence,writing_task_id FROM dw_workflow_turns WHERE workflow_run_id=$1 ORDER BY turn_sequence DESC LIMIT 1")
            .bind(&run_id).fetch_optional(&mut **tx).await?;
        let ordinal = match latest {
            None if !enrolled_at_start => return Ok(Claim::Legacy),
            None => 1,
            Some(row) => {
                let ordinal = DB::number(&row, "turn_sequence")?;
                if let Some(writer) = DB::optional_string(&row, "writing_task_id")? {
                    return Ok(if writer == task_id {
                        Claim::Open(ordinal)
                    } else {
                        Claim::OtherWriter
                    });
                }
                ordinal.checked_add(1).ok_or_else(|| {
                    refuse(StatusCode::CONFLICT, "workflow_turn_sequence_exhausted")
                })?
            }
        };
        let cut = DB::number(run, "last_history_sequence")?;
        Self::query("INSERT INTO dw_workflow_turns(workflow_run_id,turn_sequence,history_start_sequence,writing_task_id,open_guard) VALUES ($1,$2,$3,$4,1)")
            .bind(&run_id).bind(ordinal).bind(cut).bind(task_id).execute(&mut **tx).await?;
        Ok(Claim::Open(ordinal))
    }

    pub(super) async fn record_workflow_turn_input(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        event_id: &str,
    ) -> Result<()> {
        tx.charge_rows(1)?;
        let changed = Self::query("INSERT INTO dw_workflow_turn_inputs(workflow_run_id,history_sequence,turn_sequence) SELECT t.workflow_run_id,e.sequence,t.turn_sequence FROM dw_workflow_turns t JOIN workflow_history_events e ON e.workflow_run_id=t.workflow_run_id AND e.workflow_task_id=t.writing_task_id WHERE t.workflow_run_id=$1 AND t.turn_sequence=$2 AND t.writing_task_id=$3 AND t.open_guard=1 AND e.id=$4")
            .bind(run_id).bind(ordinal).bind(task_id).bind(event_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_application_mismatch",
            ));
        }
        Ok(())
    }

    pub(super) async fn transfer_workflow_turn(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
        replacement_id: &str,
    ) -> Result<()> {
        let changed = Self::query("UPDATE dw_workflow_turns SET writing_task_id=$1 WHERE workflow_run_id=$2 AND turn_sequence=$3 AND writing_task_id=$4 AND open_guard=1")
            .bind(replacement_id).bind(run_id).bind(ordinal).bind(task_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_writer_mismatch",
            ));
        }
        Ok(())
    }

    /// Close after applying the completion and before claiming any carried
    /// successor. The task's existing attempt receipt fences exact retries.
    pub(super) async fn advance_workflow_turn(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        ordinal: i64,
        task_id: &str,
    ) -> Result<()> {
        tx.charge_rows(1)?;
        let changed = Self::query("UPDATE dw_workflow_turns SET history_end_sequence=(SELECT last_history_sequence FROM workflow_runs WHERE id=$1),writing_task_id=NULL,open_guard=NULL WHERE workflow_run_id=$2 AND turn_sequence=$3 AND writing_task_id=$4 AND open_guard=1")
            .bind(run_id).bind(run_id).bind(ordinal).bind(task_id).execute(&mut **tx).await?;
        if DB::affected(changed) != 1 {
            return Err(refuse(
                StatusCode::CONFLICT,
                "workflow_turn_writer_mismatch",
            ));
        }
        Ok(())
    }
}
