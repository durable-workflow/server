//! Run snapshots are written after the transition's final durable state.
use super::activity_summary::ActivitySummaryHistory;
use super::child_summary::ChildSummaryHistory;
use super::transaction::Transaction;
use super::update_summary::UpdateSummaryHistory;
use super::{
    Result, backend::Backend, external_wait_summary::ExternalWaitHistory, history_budget,
    run_observation::command_contract, run_observation_store::terminal, store::Store,
    timer_summary::TimerSummaryHistory,
};
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::BTreeSet;

// MySQL's summary table has only the id primary key as a unique key.
// Every projected column is supplied; replacing/updating a row clears stale
// nullable wait and next-task fields just as the old DELETE + INSERT did.
macro_rules! summary_projection_sql {
    ($verb:literal, $suffix:literal) => {
        concat!($verb, " INTO workflow_run_summaries(id,workflow_instance_id,run_number,is_current_run,engine_source,projection_schema_version,class,workflow_type,namespace,compatibility,declared_entry_mode,declared_contract_source,business_key,visibility_labels,status,status_bucket,closed_reason,connection,queue,started_at,sort_timestamp,sort_key,closed_at,archived_at,archive_command_id,archive_reason,duration_ms,liveness_state,liveness_reason,repair_blocked_reason,repair_attention,task_problem,exception_count,history_event_count,history_size_bytes,history_fan_out,continue_as_new_recommended,history_budget_pressure,created_at,updated_at,wait_kind,wait_reason,wait_started_at,wait_deadline_at,open_wait_id,resume_source_kind,resume_source_id,next_task_at,next_task_id,next_task_type,next_task_status,next_task_lease_expires_at) SELECT r.id,r.workflow_instance_id,r.run_number,CASE WHEN i.current_run_id=r.id THEN TRUE ELSE FALSE END,'v2',2,r.workflow_class,r.workflow_type,COALESCE(r.namespace,i.namespace),r.compatibility,$1,$2,COALESCE(r.business_key,i.business_key),COALESCE(r.visibility_labels,i.visibility_labels),r.status,CASE WHEN r.status='completed' THEN 'completed' WHEN r.status IN ('failed','cancelled','terminated') THEN 'failed' ELSE 'running' END,r.closed_reason,r.connection,r.queue,r.started_at,$3,$4,r.closed_at,r.archived_at,r.archive_command_id,r.archive_reason,CASE WHEN r.started_at IS NULL OR r.closed_at IS NULL THEN NULL ELSE $5 END,$6,$7,CASE WHEN i.current_run_id=r.id THEN $8 ELSE 'selected_run_not_current' END,CASE WHEN $9=1 THEN TRUE ELSE FALSE END,CASE WHEN $10=1 THEN TRUE ELSE FALSE END,$11,$12,$13,$14,CASE WHEN $15='continue_as_new_recommended' THEN TRUE ELSE FALSE END,$16,r.created_at,COALESCE(r.closed_at,r.last_progress_at,r.updated_at),$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28 FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$29", $suffix)
    };
}
pub(super) use summary_projection_sql;
pub(super) const SUMMARY_UPSERT_SQL: &str = summary_projection_sql!("INSERT", " ON CONFLICT(id) DO UPDATE SET workflow_instance_id=excluded.workflow_instance_id,run_number=excluded.run_number,is_current_run=excluded.is_current_run,engine_source=excluded.engine_source,projection_schema_version=excluded.projection_schema_version,class=excluded.class,workflow_type=excluded.workflow_type,namespace=excluded.namespace,compatibility=excluded.compatibility,declared_entry_mode=excluded.declared_entry_mode,declared_contract_source=excluded.declared_contract_source,business_key=excluded.business_key,visibility_labels=excluded.visibility_labels,status=excluded.status,status_bucket=excluded.status_bucket,closed_reason=excluded.closed_reason,connection=excluded.connection,queue=excluded.queue,started_at=excluded.started_at,sort_timestamp=excluded.sort_timestamp,sort_key=excluded.sort_key,closed_at=excluded.closed_at,archived_at=excluded.archived_at,archive_command_id=excluded.archive_command_id,archive_reason=excluded.archive_reason,duration_ms=excluded.duration_ms,liveness_state=excluded.liveness_state,liveness_reason=excluded.liveness_reason,repair_blocked_reason=excluded.repair_blocked_reason,repair_attention=excluded.repair_attention,task_problem=excluded.task_problem,exception_count=excluded.exception_count,history_event_count=excluded.history_event_count,history_size_bytes=excluded.history_size_bytes,history_fan_out=excluded.history_fan_out,continue_as_new_recommended=excluded.continue_as_new_recommended,history_budget_pressure=excluded.history_budget_pressure,created_at=excluded.created_at,updated_at=excluded.updated_at,wait_kind=excluded.wait_kind,wait_reason=excluded.wait_reason,wait_started_at=excluded.wait_started_at,wait_deadline_at=excluded.wait_deadline_at,open_wait_id=excluded.open_wait_id,resume_source_kind=excluded.resume_source_kind,resume_source_id=excluded.resume_source_id,next_task_at=excluded.next_task_at,next_task_id=excluded.next_task_id,next_task_type=excluded.next_task_type,next_task_status=excluded.next_task_status,next_task_lease_expires_at=excluded.next_task_lease_expires_at");
/// MySQL and MariaDB update the existing summary row in place. `REPLACE`
/// deleted and reinserted it on every projection: every secondary index
/// entry was rewritten, both delete and insert checkpoint triggers fired, and
/// purge had the deleted record left to clean up (Server #1683). Assignment
/// targets name the table, because the joined run and instance share column
/// names with it.
pub(super) const MYSQL_SUMMARY_UPSERT_SQL: &str = summary_projection_sql!("INSERT", " ON DUPLICATE KEY UPDATE workflow_run_summaries.workflow_instance_id=VALUES(workflow_instance_id),workflow_run_summaries.run_number=VALUES(run_number),workflow_run_summaries.is_current_run=VALUES(is_current_run),workflow_run_summaries.engine_source=VALUES(engine_source),workflow_run_summaries.projection_schema_version=VALUES(projection_schema_version),workflow_run_summaries.class=VALUES(class),workflow_run_summaries.workflow_type=VALUES(workflow_type),workflow_run_summaries.namespace=VALUES(namespace),workflow_run_summaries.compatibility=VALUES(compatibility),workflow_run_summaries.declared_entry_mode=VALUES(declared_entry_mode),workflow_run_summaries.declared_contract_source=VALUES(declared_contract_source),workflow_run_summaries.business_key=VALUES(business_key),workflow_run_summaries.visibility_labels=VALUES(visibility_labels),workflow_run_summaries.status=VALUES(status),workflow_run_summaries.status_bucket=VALUES(status_bucket),workflow_run_summaries.closed_reason=VALUES(closed_reason),workflow_run_summaries.connection=VALUES(connection),workflow_run_summaries.queue=VALUES(queue),workflow_run_summaries.started_at=VALUES(started_at),workflow_run_summaries.sort_timestamp=VALUES(sort_timestamp),workflow_run_summaries.sort_key=VALUES(sort_key),workflow_run_summaries.closed_at=VALUES(closed_at),workflow_run_summaries.archived_at=VALUES(archived_at),workflow_run_summaries.archive_command_id=VALUES(archive_command_id),workflow_run_summaries.archive_reason=VALUES(archive_reason),workflow_run_summaries.duration_ms=VALUES(duration_ms),workflow_run_summaries.liveness_state=VALUES(liveness_state),workflow_run_summaries.liveness_reason=VALUES(liveness_reason),workflow_run_summaries.repair_blocked_reason=VALUES(repair_blocked_reason),workflow_run_summaries.repair_attention=VALUES(repair_attention),workflow_run_summaries.task_problem=VALUES(task_problem),workflow_run_summaries.exception_count=VALUES(exception_count),workflow_run_summaries.history_event_count=VALUES(history_event_count),workflow_run_summaries.history_size_bytes=VALUES(history_size_bytes),workflow_run_summaries.history_fan_out=VALUES(history_fan_out),workflow_run_summaries.continue_as_new_recommended=VALUES(continue_as_new_recommended),workflow_run_summaries.history_budget_pressure=VALUES(history_budget_pressure),workflow_run_summaries.created_at=VALUES(created_at),workflow_run_summaries.updated_at=VALUES(updated_at),workflow_run_summaries.wait_kind=VALUES(wait_kind),workflow_run_summaries.wait_reason=VALUES(wait_reason),workflow_run_summaries.wait_started_at=VALUES(wait_started_at),workflow_run_summaries.wait_deadline_at=VALUES(wait_deadline_at),workflow_run_summaries.open_wait_id=VALUES(open_wait_id),workflow_run_summaries.resume_source_kind=VALUES(resume_source_kind),workflow_run_summaries.resume_source_id=VALUES(resume_source_id),workflow_run_summaries.next_task_at=VALUES(next_task_at),workflow_run_summaries.next_task_id=VALUES(next_task_id),workflow_run_summaries.next_task_type=VALUES(next_task_type),workflow_run_summaries.next_task_status=VALUES(next_task_status),workflow_run_summaries.next_task_lease_expires_at=VALUES(next_task_lease_expires_at)");
#[cfg(test)]
const SUMMARY_INSERT_SQL: &str = summary_projection_sql!("INSERT", "");

#[derive(Clone, Copy)]
enum ProjectionMode {
    Current,
    /// The projector's write after the transition committed (Server #1683,
    /// `DW_ASYNC_RUN_SUMMARY`): the same row, but no child-summary
    /// checkpoint is certified. A certificate proves a summary written in
    /// the transaction of the state it summarizes, which this one is not;
    /// the summary write's own trigger leaves any older one stale, so the
    /// barrier fast path fails closed.
    Deferred,
    #[cfg(test)]
    Reference,
    #[cfg(test)]
    DeleteInsert,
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
    pub(super) async fn project_run_summary(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<()> {
        Self::project_run_summary_mode(tx, run_id, ProjectionMode::Current).await
    }

    /// The projector's recomputation of a deferred summary (Server #1683).
    pub(super) async fn project_deferred_run_summary(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
    ) -> Result<()> {
        Self::project_run_summary_mode(tx, run_id, ProjectionMode::Deferred).await
    }

    async fn project_run_summary_mode(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        mode: ProjectionMode,
    ) -> Result<()> {
        let run = Self::optional_run_row(tx, run_id).await?;
        let Some(run) = run else {
            return Self::delete_run_summary(tx, run_id).await;
        };
        let status = DB::string(&run, "status")?;
        let closed = terminal(&status);
        // Retention and v1 projections need their separately qualified
        // counters. Never label a partial scan as a complete stored summary.
        // An embedded v2 import is a complete v2 history, projected as PHP's
        // `RunSummaryProjector` projects it, from the imported rows.
        let import_source = DB::optional_string(&run, "import_source")?;
        let import_engine = match import_source.as_deref() {
            Some(super::workflow_import::IMPORT_SOURCE) => Some(super::workflow_import::ENGINE_SOURCE),
            Some(super::workflow_import::PORTABLE_IMPORT_SOURCE) => Some(super::workflow_import::PORTABLE_ENGINE_SOURCE),
            _ => None,
        };
        if DB::optional_instant(&run, "details_pruned_at")?.is_some() || (import_source.is_some() && import_engine.is_none()) {
            return Ok(());
        }
        // Test-only predecessors retain their original delete-before-read.
        // Production deletes only a missing/unqualified projection.
        let upsert = matches!(mode, ProjectionMode::Current | ProjectionMode::Deferred);
        if !upsert {
            Self::delete_run_summary(tx, run_id).await?;
        }
        let last = DB::number(&run, "last_history_sequence")?;
        let Some(history) = Self::summary_history(tx, run_id, closed, last).await? else {
            if upsert { Self::delete_run_summary(tx, run_id).await?; }
            return Ok(());
        };
        let SummaryHistory {
            count,
            bytes,
            fan_out,
            mut failures,
            started,
            active_history_supported,
            external_waits,
            timers,
            activities,
            children,
            updates,
            ..
        } = history;
        let census = if closed { None } else { Some(match mode {
            ProjectionMode::Current | ProjectionMode::Deferred => Self::projection_census(tx, run_id).await?,
            #[cfg(test)]
            ProjectionMode::Reference => Self::projection_census_reference(tx, run_id).await?,
            #[cfg(test)]
            ProjectionMode::DeleteInsert => Self::projection_census(tx, run_id).await?,
        }) };
        let active = if closed {
            None
        } else {
            if !active_history_supported {
                if upsert { Self::delete_run_summary(tx, run_id).await?; }
                return Ok(());
            }
            match Self::active_task_summary(
                tx,
                &run,
                census.as_ref().expect("active census"),
                &external_waits,
                &timers,
                &activities,
                &children,
                &updates,
            )
            .await?
            {
                Some(summary) => Some(summary),
                None => {
                    if upsert { Self::delete_run_summary(tx, run_id).await?; }
                    return Ok(());
                }
            }
        };
        let mut after = String::new();
        while census.as_ref().is_none_or(|census| census.failures > 0) {
            let page = Self::query("SELECT id FROM workflow_failures WHERE workflow_run_id=$1 AND id>$2 ORDER BY id LIMIT 100").bind(run_id).bind(&after).fetch_all(&mut **tx).await?;
            if page.is_empty() {
                break;
            }
            let short = page.len() < 100;
            for row in page {
                after = DB::string(&row, "id")?;
                failures.insert(after.clone());
            }
            if short { break; }
        }
        let contract = command_contract(started.as_ref());
        let duration = match (
            DB::optional_instant(&run, "started_at")?,
            DB::optional_instant(&run, "closed_at")?,
        ) {
            (Some(start), Some(end)) => (end - start).num_milliseconds().max(0),
            _ => 0,
        };
        let sort_time = DB::optional_instant(&run, "started_at")?
            .or(DB::optional_instant(&run, "created_at")?)
            .or(DB::optional_instant(&run, "updated_at")?);
        let sort_key =
            sort_time.map(|time| format!("{}#{run_id}", time.format("%Y-%m-%dT%H:%M:%S%.6fZ")));
        let reason = match active.as_ref() {
            Some(summary) => summary.reason.clone(),
            None => format!(
                "Run closed as {}.",
                DB::optional_string(&run, "closed_reason")?.as_deref().unwrap_or(&status)
            ),
        };
        let pressure = tx.history_budget.summarize(count, bytes, fan_out).pressure;
        let state = active
            .as_ref()
            .map_or("closed", |summary| summary.state.as_str());
        let repair_blocked = active
            .as_ref()
            .map_or(Some("run_closed"), |summary| summary.repair_blocked);
        // Server #1683: a deferred projection's reads are done; the
        // out-of-order qualification holds it here, before its write.
        #[cfg(test)]
        if let Some(gate) = tx.summary_gate.take() {
            gate.entered.notify_one();
            gate.resume.notified().await;
        }
        match mode {
            // Frozen pre-1056 INSERT and active-field UPDATE, paired with the
            // unpruned detail reads. No reference path exists in production.
            #[cfg(test)]
            ProjectionMode::Reference => {
                Self::query("INSERT INTO workflow_run_summaries(id,workflow_instance_id,run_number,is_current_run,engine_source,projection_schema_version,class,workflow_type,namespace,compatibility,declared_entry_mode,declared_contract_source,business_key,visibility_labels,status,status_bucket,closed_reason,connection,queue,started_at,sort_timestamp,sort_key,closed_at,archived_at,archive_command_id,archive_reason,duration_ms,liveness_state,liveness_reason,repair_blocked_reason,repair_attention,task_problem,exception_count,history_event_count,history_size_bytes,history_fan_out,continue_as_new_recommended,history_budget_pressure,created_at,updated_at) SELECT r.id,r.workflow_instance_id,r.run_number,CASE WHEN i.current_run_id=r.id THEN TRUE ELSE FALSE END,'v2',2,r.workflow_class,r.workflow_type,COALESCE(r.namespace,i.namespace),r.compatibility,$1,$2,COALESCE(r.business_key,i.business_key),COALESCE(r.visibility_labels,i.visibility_labels),r.status,CASE WHEN r.status='completed' THEN 'completed' WHEN r.status IN ('failed','cancelled','terminated') THEN 'failed' ELSE 'running' END,r.closed_reason,r.connection,r.queue,r.started_at,$3,$4,r.closed_at,r.archived_at,r.archive_command_id,r.archive_reason,CASE WHEN r.started_at IS NULL OR r.closed_at IS NULL THEN NULL ELSE $5 END,$6,$7,CASE WHEN i.current_run_id=r.id THEN $8 ELSE 'selected_run_not_current' END,FALSE,FALSE,$9,$10,$11,$12,CASE WHEN $13='continue_as_new_recommended' THEN TRUE ELSE FALSE END,$14,r.created_at,COALESCE(r.closed_at,r.last_progress_at,r.updated_at) FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$15")
                    .bind(contract["entry_mode"].as_str()).bind(contract["source"].as_str()).bind(DB::optional_time(sort_time)).bind(sort_key.as_deref()).bind(duration).bind(state).bind(reason).bind(repair_blocked)
                    .bind(failures.len() as i64).bind(count).bind(bytes).bind(fan_out).bind(pressure).bind(pressure).bind(run_id).execute(&mut **tx).await?;
                if let Some(active) = active.as_ref() {
                    Self::write_active_summary_fields(tx, run_id, active).await?;
                }
            }
            _ => {
                let wait = active.as_ref().and_then(|summary| summary.wait.as_ref());
                let sql = DB::SUMMARY_UPSERT_SQL;
                #[cfg(test)]
                let sql = if upsert { sql } else { SUMMARY_INSERT_SQL };
                let written = Self::query(sql)
                    .bind(contract["entry_mode"].as_str()).bind(contract["source"].as_str()).bind(DB::optional_time(sort_time)).bind(sort_key.as_deref()).bind(duration).bind(state).bind(reason).bind(repair_blocked)
                    .bind(i64::from(active.as_ref().is_some_and(|summary| summary.repair_blocked == Some("unsupported_history"))))
                    .bind(i64::from(active.as_ref().is_some_and(|summary| summary.problem)))
                    .bind(failures.len() as i64).bind(count).bind(bytes).bind(fan_out).bind(pressure).bind(pressure)
                    .bind(wait.map(|w| w.kind)).bind(wait.map(|w| w.reason.as_str()))
                    .bind(DB::optional_time(wait.and_then(|w| w.started_at))).bind(DB::optional_time(wait.and_then(|w| w.deadline_at)))
                    .bind(wait.map(|w| w.id.as_str())).bind(wait.map(|w| w.source_kind)).bind(wait.and_then(|w| w.source_id.as_deref()))
                    .bind(DB::optional_time(active.as_ref().and_then(|summary| summary.available_at)))
                    .bind(active.as_ref().and_then(|summary| summary.task_id.as_deref()))
                    .bind(active.as_ref().and_then(|summary| summary.task_type.as_deref()))
                    .bind(active.as_ref().and_then(|summary| summary.task_status.as_deref()))
                    .bind(DB::optional_time(active.as_ref().and_then(|summary| summary.lease_expires_at)))
                    .bind(run_id).execute(&mut **tx).await?;
                if upsert && DB::affected(written) == 0 {
                    // The joined instance disappeared or is missing. Do not
                    // retain an older snapshot when INSERT ... SELECT is empty.
                    Self::delete_run_summary(tx, run_id).await?;
                }
            }
        }
        if let Some(engine) = import_engine {
            Self::query("UPDATE workflow_run_summaries SET engine_source=$1 WHERE id=$2")
                .bind(engine)
                .bind(run_id)
                .execute(&mut **tx)
                .await?;
        }
        if matches!(mode, ProjectionMode::Current)
            && import_source.is_none()
            && status == "waiting"
            && active.as_ref().is_some_and(|summary| {
                summary.state == "waiting_for_child" && summary.task_id.is_none() && !summary.problem
            })
            && let Some(group_id) = children.checkpoint_group()
        {
            Self::verify_child_summary_checkpoint(tx, run_id, group_id, count).await?;
        }
        Ok(())
    }
    async fn delete_run_summary(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        Self::query("DELETE FROM workflow_run_summaries WHERE id=$1")
            .bind(run_id).execute(&mut **tx).await?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn projection_snapshot(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<String>> {
        let row = Self::query("SELECT * FROM workflow_run_summaries WHERE id=$1")
            .bind(run_id).fetch_optional(&mut **tx).await?;
        let Some(row) = row else { return Ok(None); };
        let placeholder = if DB::NAME == "MySQL" { "?" } else { "$1" };
        let sql = if DB::NAME == "PostgreSQL" {
            format!("SELECT row_to_json(s)::text AS snapshot FROM workflow_run_summaries s WHERE id={placeholder}")
        } else {
            let quote = if DB::NAME == "MySQL" { '`' } else { '"' };
            let columns = sqlx::Row::columns(&row).iter().map(|column| {
                let name = sqlx::Column::name(column);
                assert!(name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
                format!("'{name}',{quote}{name}{quote}")
            }).collect::<Vec<_>>().join(",");
            let object = format!("JSON_OBJECT({columns})");
            let object = if DB::NAME == "MySQL" { format!("CAST({object} AS CHAR)") } else { object };
            format!("SELECT {object} AS snapshot FROM workflow_run_summaries WHERE id={placeholder}")
        };
        let row = sqlx::query::<DB>(sqlx::AssertSqlSafe(sql)).bind(run_id).fetch_one(&mut **tx).await?;
        Ok(Some(DB::string(&row,"snapshot")?))
    }

    #[cfg(test)]
    pub(super) async fn compare_projection_bytes(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<(usize,usize)> {
        let (fast, fast_count) = super::sql_counts::measure(Self::project_run_summary(tx, run_id)).await;
        fast?;
        let expected = Self::projection_snapshot(tx, run_id).await?;
        let (replaced, replaced_count) = super::sql_counts::measure(
            Self::project_run_summary_mode(tx, run_id, ProjectionMode::DeleteInsert),
        ).await;
        replaced?;
        assert_eq!(Self::projection_snapshot(tx, run_id).await?, expected,
            "upsert and the exact DELETE + INSERT writer must store every column identically");
        if fast_count.count(DB::SUMMARY_UPSERT_SQL) == 1 && expected.is_some() {
            assert_eq!(fast_count.count("DELETE FROM workflow_run_summaries WHERE id=$1"), 0);
            assert_eq!(replaced_count.count("DELETE FROM workflow_run_summaries WHERE id=$1"), 1);
            // The second projection's run read is the run snapshot's (Server #1683).
            let run = super::run_snapshot::RUN_ROW_SQL;
            assert_eq!(replaced_count.total() - replaced_count.count(run), fast_count.total() - fast_count.count(run) + 1,
                "the writer alone must save exactly one statement");
        }
        let (old, old_count) = super::sql_counts::measure(Self::project_run_summary_mode(tx, run_id, ProjectionMode::Reference)).await;
        old?;
        let actual = Self::projection_snapshot(tx, run_id).await?;
        assert_eq!(actual, expected, "complete stored row, backend={}", DB::NAME);
        Ok((fast_count.total(),old_count.total()))
    }

    #[cfg(test)]
    pub(super) async fn qualify_summary_projection_absence(&self, run_id: &str, workflow_id: &str) {
        // The run's summary as its last transition left it, also when that
        // transition deferred it (`DW_ASYNC_RUN_SUMMARY`, Server #1683).
        self.run_summary_settled(run_id).await;
        let delete = "DELETE FROM workflow_run_summaries WHERE id=$1";
        // Retention and unqualified imports keep their previous projection.
        // They must not pass through either the writer or invalid-state delete.
        for sql in [
            "UPDATE workflow_runs SET details_pruned_at='2035-01-01 00:00:00' WHERE id=$1",
            "UPDATE workflow_runs SET import_source='unqualified' WHERE id=$1",
        ] {
            let mut tx = self.begin().await.unwrap();
            let before = Self::projection_snapshot(&mut tx,run_id).await.unwrap();
            assert!(before.is_some());
            Self::query(sql).bind(run_id).execute(&mut *tx).await.unwrap();
            let (result,counts) = super::sql_counts::measure(Self::project_run_summary(&mut tx,run_id)).await;
            result.unwrap();
            assert_eq!(Self::projection_snapshot(&mut tx,run_id).await.unwrap(),before);
            assert_eq!(counts.count(delete),0);
            assert_eq!(counts.count(DB::SUMMARY_UPSERT_SQL),0);
            tx.rollback().await.unwrap();
        }
        for missing in ["history","instance","run"] {
            let mut tx = self.begin().await.unwrap();
            let before = Self::projection_snapshot(&mut tx,run_id).await.unwrap();
            assert!(before.is_some(),"seed a real stored row before {missing} removal");
            match missing {
                "history" => {
                    Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=1")
                        .bind(run_id).execute(&mut *tx).await.unwrap();
                }
                "instance" => {
                    Self::query("DELETE FROM workflow_instances WHERE id=$1")
                        .bind(workflow_id).execute(&mut *tx).await.unwrap();
                    assert_eq!(Self::scalar("SELECT COUNT(*) FROM workflow_runs WHERE id=$1")
                        .bind(run_id).fetch_one(&mut *tx).await.unwrap(),1);
                }
                "run" => {
                    Self::query("DELETE FROM workflow_runs WHERE id=$1")
                        .bind(run_id).execute(&mut *tx).await.unwrap();
                }
                _ => unreachable!(),
            }
            assert_eq!(Self::projection_snapshot(&mut tx,run_id).await.unwrap(),before,
                "the fixture must leave a stale row for the writer to remove");
            let (result,counts) = super::sql_counts::measure(Self::project_run_summary(&mut tx,run_id)).await;
            result.unwrap();
            assert!(Self::projection_snapshot(&mut tx,run_id).await.unwrap().is_none(),"{missing}");
            assert_eq!(counts.count(delete),1,"{missing}");
            assert_eq!(counts.count(DB::SUMMARY_UPSERT_SQL),usize::from(missing=="instance"),"{missing}");
            tx.rollback().await.unwrap();
            let mut restored = self.begin().await.unwrap();
            assert_eq!(Self::projection_snapshot(&mut restored,run_id).await.unwrap(),before,
                "rolling back {missing} cleanup must restore the entire previous row");
            restored.rollback().await.unwrap();
        }
    }

    #[cfg(test)]
    pub(super) async fn qualify_summary_history_pages(&self) {
        let input = crate::codec::ValueCodec::new().unwrap().encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(serde_json::json!({"workflow_id":"projection-pages","workflow_type":"projection",
            "task_queue":"projection","input":{"codec":"avro","blob":input}}), std::collections::BTreeMap::new(), None, None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        let mut tx = self.begin().await.unwrap();
        // A normal native start writes StartAccepted and WorkflowStarted.
        // Isolate a one-event paging fixture, then restore the real prefix.
        let saved = tx.poll_savepoint().await.unwrap();
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>1").bind(run_id).execute(&mut *tx).await.unwrap();
        let (one, counts) = super::sql_counts::measure(Self::summary_history(&mut tx, run_id, true, 1)).await;
        assert_eq!(one.unwrap().unwrap().count, 1);
        assert_eq!(counts.count(DB::SUMMARY_HISTORY_SQL), 1);
        tx.rollback_poll_claim(saved).await.unwrap();
        let original = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut *tx).await.unwrap();
        let mut last = DB::number(&original,"last_history_sequence").unwrap();
        assert_eq!(last, 2, "the native acceptance/start prefix is retained");
        for (total, pages) in [(15,1),(16,2),(17,2),(32,3)] {
            while last < total {
                Self::append(&mut tx, run_id, "SideEffectRecorded", serde_json::json!({"sequence":last,"result":null}), None, None).await.unwrap();
                last += 1;
            }
            let (result, counts) = super::sql_counts::measure(Self::summary_history(&mut tx, run_id, true, last)).await;
            assert_eq!(result.unwrap().unwrap().count, total);
            assert_eq!(counts.count(DB::SUMMARY_HISTORY_SQL), pages, "{total} events");
        }
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=17")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        assert!(Self::summary_history(&mut tx, run_id, true, last).await.unwrap().is_none(), "a missing event cannot become a complete short page");
        tx.rollback().await.unwrap();
    }

    /// Server #1683 (D): an open run's projection resumes from the cached
    /// fold, reading only the rows written since, and never resumes from a
    /// prefix the committed history no longer holds.
    #[cfg(test)]
    pub(super) async fn qualify_summary_fold_cache(&self) {
        async fn measured<F: std::future::Future>(future: F) -> (F::Output, super::sql_counts::Counts) {
            VERIFY_FOLDS.with(|verify| verify.set(false));
            let measured = super::sql_counts::measure(future).await;
            VERIFY_FOLDS.with(|verify| verify.set(true));
            measured
        }
        let input = crate::codec::ValueCodec::new().unwrap().encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(serde_json::json!({"workflow_id":"projection-folds","workflow_type":"projection",
            "task_queue":"projection","input":{"codec":"avro","blob":input}}), std::collections::BTreeMap::new(), None, None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        let grow = async |tx: &mut Transaction<'_, DB>, last: &mut i64, total: i64| {
            while *last < total {
                Self::append(tx, run_id, "SideEffectRecorded", serde_json::json!({"sequence":*last,"result":null}), None, None).await.unwrap();
                *last += 1;
            }
        };
        let full = async |tx: &mut Transaction<'_, DB>| Self::fold_history(tx, run_id, false, SummaryHistory::empty()).await.unwrap();
        let mut tx = self.begin().await.unwrap();
        let mut last = DB::number(&Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut *tx).await.unwrap(), "last_history_sequence").unwrap();
        // Below the threshold nothing is cached: the full read is as cheap.
        grow(&mut tx, &mut last, 31).await;
        let (result, counts) = measured(Self::summary_history(&mut tx, run_id, false, last)).await;
        assert_eq!(result.unwrap().unwrap().count, 31);
        assert_eq!((counts.count(FOLD_PREFIX_SQL), counts.count(DB::SUMMARY_HISTORY_SQL)), (0, 2));
        assert_eq!(tx.summary_folds.as_ref().unwrap().cached_count(run_id), None);
        // At 40 events the full read (three pages) caches the fold.
        grow(&mut tx, &mut last, 40).await;
        let (result, counts) = measured(Self::summary_history(&mut tx, run_id, false, last)).await;
        assert_eq!(result.unwrap().unwrap().count, 40);
        assert_eq!((counts.count(FOLD_PREFIX_SQL), counts.count(DB::SUMMARY_HISTORY_SQL)), (0, 3));
        assert_eq!(tx.summary_folds.as_ref().unwrap().cached_count(run_id), Some(40));
        // Three more events: one prefix check and one short page, and the
        // resumed fold equals the full one.
        grow(&mut tx, &mut last, 43).await;
        let (result, counts) = measured(Self::summary_history(&mut tx, run_id, false, last)).await;
        let resumed = result.unwrap().unwrap();
        assert_eq!((counts.count(FOLD_PREFIX_SQL), counts.count(DB::SUMMARY_HISTORY_SQL)), (1, 1));
        let mut expected = full(&mut tx).await.unwrap();
        expected.active_history_supported &= expected.selections.complete();
        expected.active_history_supported &= expected.barriers.complete();
        assert_eq!(resumed, expected);
        // A closed projection never resumes.
        let (_, counts) = measured(Self::summary_history(&mut tx, run_id, true, last)).await;
        assert_eq!((counts.count(FOLD_PREFIX_SQL), counts.count(DB::SUMMARY_HISTORY_SQL)), (0, 3));
        tx.commit().await.unwrap();
        // A fold cached by a transaction that rolled back never validates:
        // its events' ids were never committed.
        let mut rolled = self.begin().await.unwrap();
        let mut rolled_last = last;
        grow(&mut rolled, &mut rolled_last, 48).await;
        Self::summary_history(&mut rolled, run_id, false, rolled_last).await.unwrap().unwrap();
        assert_eq!(rolled.summary_folds.as_ref().unwrap().cached_count(run_id), Some(48));
        rolled.rollback().await.unwrap();
        let mut tx = self.begin().await.unwrap();
        grow(&mut tx, &mut last, 49).await;
        let (result, counts) = measured(Self::summary_history(&mut tx, run_id, false, last)).await;
        let reread = result.unwrap().unwrap();
        assert_eq!((counts.count(FOLD_PREFIX_SQL), counts.count(DB::SUMMARY_HISTORY_SQL)), (1, 4));
        let mut expected = full(&mut tx).await.unwrap();
        expected.active_history_supported &= expected.selections.complete();
        expected.active_history_supported &= expected.barriers.complete();
        assert_eq!(reread, expected);
        assert_eq!(tx.summary_folds.as_ref().unwrap().cached_count(run_id), Some(49));
        // A retained row missing from the cached prefix is still detected.
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=5")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        let (result, counts) = measured(Self::summary_history(&mut tx, run_id, false, last)).await;
        assert!(result.unwrap().is_none(), "a resumed fold cannot hide a missing prefix row");
        assert_eq!(counts.count(FOLD_PREFIX_SQL), 1);
        tx.rollback().await.unwrap();
    }

    pub(super) async fn workflow_history_budget(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        last: i64,
    ) -> Result<history_budget::Budget> {
        let summary = Self::query("SELECT history_event_count,history_size_bytes,history_fan_out FROM workflow_run_summaries WHERE id=$1")
            .bind(run_id).fetch_optional(&mut **tx).await?;
        if let Some(summary) = summary {
            let count = DB::number(&summary, "history_event_count")?;
            let bytes = DB::number(&summary, "history_size_bytes")?;
            let fan_out = DB::number(&summary, "history_fan_out")?;
            if count == last
                && count >= 0
                && bytes >= 0
                && fan_out >= 0
                && ((count == 0 && bytes == 0 && fan_out == 0) || (count > 0 && bytes > 0))
            {
                return Ok(tx.history_budget.summarize(count, bytes, fan_out));
            }
        }
        // Missing/incomplete summaries use the same bounded canonical scan.
        // This calculation does not persist or repair any projection.
        let history = Self::summary_history(tx, run_id, true, last)
            .await?
            .ok_or_else(|| {
                super::refuse(
                    axum::http::StatusCode::CONFLICT,
                    "history_budget_unavailable",
                )
            })?;
        Ok(tx
            .history_budget
            .summarize(history.count, history.bytes, history.fan_out))
    }

    async fn summary_history(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        closed: bool,
        last: i64,
    ) -> Result<Option<SummaryHistory>> {
        // Server #1683 (D): an open run's fold continues from the store's
        // cached prefix when that prefix is still the committed one. Closed
        // runs (terminal attribution, retention, imports) always read in full.
        let folds = if closed { None } else { tx.summary_folds.clone() };
        let cached = folds.as_ref().and_then(|folds| folds.get(run_id))
            .filter(|cached| cached.count >= FOLD_CACHE_MIN_EVENTS && cached.count <= last);
        let start = match cached {
            Some(cached) if Self::fold_prefix_intact(tx, run_id, cached.count, &cached.last_id).await? => {
                Some(SummaryHistory::clone(&cached))
            }
            _ => None,
        };
        let resumed = start.is_some();
        let folded = Self::fold_history(tx, run_id, closed, start.unwrap_or_else(SummaryHistory::empty)).await?;
        #[cfg(debug_assertions)]
        if resumed && VERIFY_FOLDS.with(std::cell::Cell::get) {
            // Debug builds (every test binary) check each resumed fold against a full read.
            let full = Self::fold_history(tx, run_id, closed, SummaryHistory::empty()).await?;
            assert_eq!(folded, full, "a resumed summary fold must equal the full fold");
        }
        #[cfg(not(debug_assertions))]
        let _ = resumed;
        let Some(mut history) = folded else { return Ok(None) };
        if history.count != last || history.count == 0 {
            return Ok(None);
        }
        if let Some(folds) = folds
            && history.count >= FOLD_CACHE_MIN_EVENTS
        {
            folds.put(run_id, history.clone());
        }
        history.active_history_supported &= history.selections.complete();
        history.active_history_supported &= history.barriers.complete();
        Ok(Some(history))
    }

    /// Folds the run's history rows after `history.count` onto `history`.
    /// `None` when the retained rows do not continue its sequence.
    async fn fold_history(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        closed: bool,
        mut history: SummaryHistory,
    ) -> Result<Option<SummaryHistory>> {
        loop {
            // Bound hydrated history to sixteen events. The transaction already
            // owns this run; sequence continuity detects missing retained rows.
            let page = Self::query(DB::SUMMARY_HISTORY_SQL)
                .bind(run_id)
                .bind(history.count)
                .fetch_all(&mut **tx)
                .await?;
            if page.is_empty() {
                break;
            }
            let short = page.len() < 16;
            for event in page {
                let sequence = DB::number(&event, "sequence")?;
                if sequence != history.count + 1 {
                    return Ok(None);
                }
                let kind = DB::string(&event, "event_type")?;
                let raw =
                    DB::optional_string(&event, "payload_json")?.unwrap_or_else(|| "null".into());
                let id = DB::string(&event, "id")?;
                history.record(&id, &kind, &raw, closed)?;
                history.count = sequence;
                history.last_id = id;
            }
            if short { break; }
        }
        Ok(Some(history))
    }

    /// Whether the run's committed history still holds exactly the cached
    /// prefix: `count` rows through sequence `count`, ending in `last_id`.
    /// Event ids are never reused, so a prefix folded by a transaction that
    /// rolled back, or replaced by another writer, cannot match.
    async fn fold_prefix_intact(tx: &mut Transaction<'_, DB>, run_id: &str, count: i64, last_id: &str) -> Result<bool> {
        let row = Self::query(FOLD_PREFIX_SQL).bind(run_id).bind(count).bind(run_id).bind(count).fetch_one(&mut **tx).await?;
        Ok(DB::number(&row, "prefix_rows")? == count && DB::optional_string(&row, "prefix_last_id")?.as_deref() == Some(last_id))
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// Whether a resumed fold is checked against a full read. A test that
    /// counts statements turns it off and compares the folds itself.
    static VERIFY_FOLDS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// `fold_prefix_intact`'s single indexed read of the cached prefix.
pub(super) const FOLD_PREFIX_SQL: &str = "SELECT (SELECT id FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=$2) AS prefix_last_id,COUNT(*) AS prefix_rows FROM workflow_history_events WHERE workflow_run_id=$3 AND sequence<=$4";
/// A run's fold is cached once its history reaches this many events. Below
/// it the full read is at most two statements, as cheap as the cached path.
const FOLD_CACHE_MIN_EVENTS: i64 = 32;
/// The most runs a store keeps a cached fold for.
const FOLD_CACHE_RUNS: usize = 256;

/// Server #1683 (D): each store's cache of open runs' summary folds, so a
/// projection reads only the history appended since the previous one
/// instead of the whole history under the writer lock.
#[derive(Default)]
pub(super) struct SummaryFolds {
    entries: std::sync::Mutex<FoldEntries>,
}

#[derive(Default)]
struct FoldEntries {
    tick: u64,
    by_run: std::collections::HashMap<String, (u64, std::sync::Arc<SummaryHistory>)>,
}

impl SummaryFolds {
    fn get(&self, run_id: &str) -> Option<std::sync::Arc<SummaryHistory>> {
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.tick += 1;
        let tick = entries.tick;
        entries.by_run.get_mut(run_id).map(|(used, history)| {
            *used = tick;
            history.clone()
        })
    }

    fn put(&self, run_id: &str, history: SummaryHistory) {
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.tick += 1;
        let tick = entries.tick;
        entries.by_run.insert(run_id.to_owned(), (tick, std::sync::Arc::new(history)));
        if entries.by_run.len() > FOLD_CACHE_RUNS
            && let Some(oldest) = entries.by_run.iter().min_by_key(|(_, (used, _))| *used).map(|(run, _)| run.clone())
        {
            entries.by_run.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub(super) fn cached_count(&self, run_id: &str) -> Option<i64> {
        self.entries.lock().unwrap().by_run.get(run_id).map(|(_, history)| history.count)
    }
}

#[derive(Clone, Default)]
#[cfg_attr(debug_assertions, derive(PartialEq, Debug))]
pub(super) struct SummaryHistory {
    count: i64,
    /// The id of the event at `count`.
    last_id: String,
    bytes: i64,
    fan_out: i64,
    groups: BTreeSet<String>,
    failures: BTreeSet<String>,
    started: Option<Value>,
    active_history_supported: bool,
    external_waits: ExternalWaitHistory,
    timers: TimerSummaryHistory,
    activities: ActivitySummaryHistory,
    children: ChildSummaryHistory,
    updates: UpdateSummaryHistory,
    selections: super::selection_summary::SelectionHistory,
    barriers: super::all_groups::AllHistory,
}

impl SummaryHistory {
    fn empty() -> Self {
        Self { active_history_supported: true, ..Self::default() }
    }

    fn record(&mut self, id: &str, kind: &str, raw: &str, closed: bool) -> Result<()> {
        let payload: Value = serde_json::from_str(raw)?;
        self.bytes += history_budget::parsed_event_size(kind, raw, &payload)? as i64;
        if !closed {
            if kind == "SignalWaitOpened"
                || (kind == "ConditionWaitOpened" && !super::selections::reopened_condition(&payload))
            {
                self.children.supersede_selection_await();
            }
            self.active_history_supported &= self.barriers.apply(kind, &payload);
            let supported_selection = self.selections.apply(id, kind, &payload);
            self.active_history_supported &= supported_selection;
            let supported = if kind == "SelectionResolved" {
                if supported_selection {
                    self.children.selection_winner(&payload);
                }
                true
            } else if matches!(kind, "TimerScheduled" | "TimerFired" | "TimerCancelled") {
                if matches!(
                    payload["timer_kind"].as_str(),
                    Some("signal_timeout" | "condition_timeout")
                ) {
                    self.external_waits.apply(kind, &payload)
                } else {
                    self.timers.apply(kind, &payload)
                }
            } else if kind.starts_with("Activity") {
                self.activities.apply(kind, &payload)
            } else if kind.starts_with("Child") {
                self.children.apply(kind, &payload)
            } else if kind.starts_with("Update") {
                self.updates.apply(kind, &payload)
            } else {
                self.external_waits.apply(kind, &payload)
            };
            self.active_history_supported &= supported;
        }
        if kind == "WorkflowStarted" && self.started.is_none() {
            self.started = Some(payload.clone());
        }
        self.record_fan_out(&payload);
        self.record_failure(kind, &payload);
        Ok(())
    }

    fn record_fan_out(&mut self, payload: &Value) {
        let Some(group) = payload["parallel_group_id"]
            .as_str()
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let size = payload["parallel_group_size"]
            .as_i64()
            .or_else(|| payload["parallel_group_size"].as_f64().map(|v| v as i64))
            .or_else(|| {
                payload["parallel_group_size"]
                    .as_str()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v as i64)
            });
        if let Some(size) = size {
            if self.groups.insert(group.to_owned()) {
                self.fan_out = self.fan_out.max(size);
            }
        }
    }

    fn record_failure(&mut self, kind: &str, payload: &Value) {
        if matches!(
            kind,
            "ActivityFailed"
                | "ActivityTimedOut"
                | "ChildRunFailed"
                | "ChildRunCancelled"
                | "ChildRunTerminated"
                | "WorkflowFailed"
                | "WorkflowTimedOut"
                | "WorkflowCancelled"
                | "WorkflowTerminated"
                | "UpdateCompleted"
        ) {
            if let Some(id) = payload["failure_id"].as_str().filter(|s| !s.is_empty()) {
                self.failures.insert(id.to_owned());
            }
        }
    }
}
