//! Run snapshots are written after the transition's final durable state.
use super::transaction::Transaction;
use super::{
    Result, backend::Backend, history_budget,
    run_observation::command_contract, run_observation_store::terminal, store::Store,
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
pub(super) const SUMMARY_UPSERT_SQL: &str = summary_projection_sql!("INSERT", " ON CONFLICT(id) DO UPDATE SET workflow_instance_id=excluded.workflow_instance_id,run_number=excluded.run_number,is_current_run=excluded.is_current_run,engine_source=excluded.engine_source,projection_schema_version=excluded.projection_schema_version,class=excluded.class,workflow_type=excluded.workflow_type,namespace=excluded.namespace,compatibility=excluded.compatibility,declared_entry_mode=excluded.declared_entry_mode,declared_contract_source=excluded.declared_contract_source,business_key=excluded.business_key,visibility_labels=excluded.visibility_labels,status=excluded.status,status_bucket=excluded.status_bucket,closed_reason=excluded.closed_reason,connection=excluded.connection,queue=excluded.queue,started_at=excluded.started_at,sort_timestamp=excluded.sort_timestamp,sort_key=excluded.sort_key,closed_at=excluded.closed_at,archived_at=excluded.archived_at,archive_command_id=excluded.archive_command_id,archive_reason=excluded.archive_reason,duration_ms=excluded.duration_ms,liveness_state=excluded.liveness_state,liveness_reason=excluded.liveness_reason,repair_blocked_reason=excluded.repair_blocked_reason,repair_attention=excluded.repair_attention,task_problem=excluded.task_problem,exception_count=excluded.exception_count,history_event_count=excluded.history_event_count,history_size_bytes=excluded.history_size_bytes,history_fan_out=excluded.history_fan_out,continue_as_new_recommended=excluded.continue_as_new_recommended,history_budget_pressure=excluded.history_budget_pressure,created_at=excluded.created_at,updated_at=excluded.updated_at,wait_kind=excluded.wait_kind,wait_reason=excluded.wait_reason,wait_started_at=excluded.wait_started_at,wait_deadline_at=excluded.wait_deadline_at,open_wait_id=excluded.open_wait_id,resume_source_kind=excluded.resume_source_kind,resume_source_id=excluded.resume_source_id,next_task_at=excluded.next_task_at,next_task_id=excluded.next_task_id,next_task_type=excluded.next_task_type,next_task_status=excluded.next_task_status,next_task_lease_expires_at=excluded.next_task_lease_expires_at");
/// MySQL and MariaDB update the existing summary row in place. `REPLACE`
/// deleted and reinserted it on every projection: every secondary index
/// entry was rewritten, both delete and insert checkpoint triggers fired, and
/// purge had the deleted record left to clean up (Server #1683). Assignment
/// targets name the table, because the joined run and instance share column
/// names with it.
pub(super) const MYSQL_SUMMARY_UPSERT_SQL: &str = summary_projection_sql!("INSERT", " ON DUPLICATE KEY UPDATE workflow_run_summaries.workflow_instance_id=VALUES(workflow_instance_id),workflow_run_summaries.run_number=VALUES(run_number),workflow_run_summaries.is_current_run=VALUES(is_current_run),workflow_run_summaries.engine_source=VALUES(engine_source),workflow_run_summaries.projection_schema_version=VALUES(projection_schema_version),workflow_run_summaries.class=VALUES(class),workflow_run_summaries.workflow_type=VALUES(workflow_type),workflow_run_summaries.namespace=VALUES(namespace),workflow_run_summaries.compatibility=VALUES(compatibility),workflow_run_summaries.declared_entry_mode=VALUES(declared_entry_mode),workflow_run_summaries.declared_contract_source=VALUES(declared_contract_source),workflow_run_summaries.business_key=VALUES(business_key),workflow_run_summaries.visibility_labels=VALUES(visibility_labels),workflow_run_summaries.status=VALUES(status),workflow_run_summaries.status_bucket=VALUES(status_bucket),workflow_run_summaries.closed_reason=VALUES(closed_reason),workflow_run_summaries.connection=VALUES(connection),workflow_run_summaries.queue=VALUES(queue),workflow_run_summaries.started_at=VALUES(started_at),workflow_run_summaries.sort_timestamp=VALUES(sort_timestamp),workflow_run_summaries.sort_key=VALUES(sort_key),workflow_run_summaries.closed_at=VALUES(closed_at),workflow_run_summaries.archived_at=VALUES(archived_at),workflow_run_summaries.archive_command_id=VALUES(archive_command_id),workflow_run_summaries.archive_reason=VALUES(archive_reason),workflow_run_summaries.duration_ms=VALUES(duration_ms),workflow_run_summaries.liveness_state=VALUES(liveness_state),workflow_run_summaries.liveness_reason=VALUES(liveness_reason),workflow_run_summaries.repair_blocked_reason=VALUES(repair_blocked_reason),workflow_run_summaries.repair_attention=VALUES(repair_attention),workflow_run_summaries.task_problem=VALUES(task_problem),workflow_run_summaries.exception_count=VALUES(exception_count),workflow_run_summaries.history_event_count=VALUES(history_event_count),workflow_run_summaries.history_size_bytes=VALUES(history_size_bytes),workflow_run_summaries.history_fan_out=VALUES(history_fan_out),workflow_run_summaries.continue_as_new_recommended=VALUES(continue_as_new_recommended),workflow_run_summaries.history_budget_pressure=VALUES(history_budget_pressure),workflow_run_summaries.created_at=VALUES(created_at),workflow_run_summaries.updated_at=VALUES(updated_at),workflow_run_summaries.wait_kind=VALUES(wait_kind),workflow_run_summaries.wait_reason=VALUES(wait_reason),workflow_run_summaries.wait_started_at=VALUES(wait_started_at),workflow_run_summaries.wait_deadline_at=VALUES(wait_deadline_at),workflow_run_summaries.open_wait_id=VALUES(open_wait_id),workflow_run_summaries.resume_source_kind=VALUES(resume_source_kind),workflow_run_summaries.resume_source_id=VALUES(resume_source_id),workflow_run_summaries.next_task_at=VALUES(next_task_at),workflow_run_summaries.next_task_id=VALUES(next_task_id),workflow_run_summaries.next_task_type=VALUES(next_task_type),workflow_run_summaries.next_task_status=VALUES(next_task_status),workflow_run_summaries.next_task_lease_expires_at=VALUES(next_task_lease_expires_at)");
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
    /// Gives an open run its next turn if nothing is left that could start one
    /// (Server #2225), after a task whose commands recorded something: the
    /// next one may go on from there. The Server stops once a task records
    /// nothing, so each further turn has added to the history.
    pub(super) async fn next_turn_of_idle_run(tx: &mut Transaction<'_, DB>, run_id: &str, queue: &str) -> Result<Option<String>> {
        let Some(run) = Self::optional_run_row(tx, run_id).await? else { return Ok(None) };
        let census = Self::summary_census(tx, run_id).await?;
        let summary = Self::open_run_summary(tx, &run, &census).await?;
        if summary.wait.is_some() || !matches!(summary.state.as_str(), "repair_needed" | super::claims::WAITS_FOR_UNKNOWN) {
            return Ok(None);
        }
        Self::create_task(tx, run_id, queue, "workflow", serde_json::json!({super::claims::IDLE_REPAIR: true})).await.map(Some)
    }

    /// Writes the run's summary from its rows and its history's counts.
    pub(super) async fn project_run_summary(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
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
        let last = DB::number(&run, "last_history_sequence")?;
        let Some(history) = Self::summary_history(tx, run_id, closed, last).await? else {
            return Self::delete_run_summary(tx, run_id).await;
        };
        let SummaryHistory {
            count,
            bytes,
            fan_out,
            mut failures,
            started,
            ..
        } = history;
        let census = if closed { None } else { Some(Self::summary_census(tx, run_id).await?) };
        let active = match &census {
            Some(census) => Some(Self::open_run_summary(tx, &run, census).await?),
            None => None,
        };
        // Large pages: PostgreSQL has no index on a run's failures in ID order,
        // so each page can sort all the IDs after the last one.
        const FAILURE_PAGE: usize = 10_000;
        let mut after = String::new();
        while census.as_ref().is_none_or(|census| census.failures > 0) {
            let page = Self::query("SELECT id FROM workflow_failures WHERE workflow_run_id=$1 AND id>$2 ORDER BY id LIMIT 10000").bind(run_id).bind(&after).fetch_all(&mut **tx).await?;
            if page.is_empty() {
                break;
            }
            let short = page.len() < FAILURE_PAGE;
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
        let wait = active.as_ref().and_then(|summary| summary.wait.as_ref());
        let written = Self::query(DB::SUMMARY_UPSERT_SQL)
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
        if DB::affected(written) == 0 {
            // Retention can delete the run after it was read above.
            if Self::scalar("SELECT COUNT(*) FROM workflow_runs WHERE id=$1").bind(run_id).fetch_one(&mut **tx).await? == 0 {
                return Self::delete_run_summary(tx, run_id).await;
            }
            // Its instance is missing, or the database answered wrongly. The
            // former summary stays, and the projector tries again.
            return Err(sqlx::Error::RowNotFound.into());
        }
        if let Some(engine) = import_engine {
            Self::query("UPDATE workflow_run_summaries SET engine_source=$1 WHERE id=$2")
                .bind(engine)
                .bind(run_id)
                .execute(&mut **tx)
                .await?;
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
        for missing in ["history","run"] {
            let mut tx = self.begin().await.unwrap();
            let before = Self::projection_snapshot(&mut tx,run_id).await.unwrap();
            assert!(before.is_some(),"seed a real stored row before {missing} removal");
            match missing {
                "history" => {
                    Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=1")
                        .bind(run_id).execute(&mut *tx).await.unwrap();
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
            assert_eq!(counts.count(DB::SUMMARY_UPSERT_SQL),0,"{missing}");
            tx.rollback().await.unwrap();
            let mut restored = self.begin().await.unwrap();
            assert_eq!(Self::projection_snapshot(&mut restored,run_id).await.unwrap(),before,
                "rolling back {missing} cleanup must restore the entire previous row");
            restored.rollback().await.unwrap();
        }
        // A summary that can't be written is an error, never a lost summary.
        let mut tx = self.begin().await.unwrap();
        let before = Self::projection_snapshot(&mut tx,run_id).await.unwrap();
        Self::query("DELETE FROM workflow_instances WHERE id=$1").bind(workflow_id).execute(&mut *tx).await.unwrap();
        assert!(Self::project_run_summary(&mut tx,run_id).await.is_err());
        assert_eq!(Self::projection_snapshot(&mut tx,run_id).await.unwrap(),before);
        tx.rollback().await.unwrap();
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
        let full = async |tx: &mut Transaction<'_, DB>| Self::fold_history(tx, run_id, SummaryHistory::empty()).await.unwrap();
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
        let expected = full(&mut tx).await.unwrap();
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
        let expected = full(&mut tx).await.unwrap();
        assert_eq!(reread, expected);
        assert_eq!(tx.summary_folds.as_ref().unwrap().cached_count(run_id), Some(49));
        // A closed projection reads everything, so it notices a missing row.
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=5")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        assert!(Self::summary_history(&mut tx, run_id, true, last).await.unwrap().is_none());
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
        let folded = Self::fold_history(tx, run_id, start.unwrap_or_else(SummaryHistory::empty)).await?;
        #[cfg(debug_assertions)]
        if resumed && VERIFY_FOLDS.with(std::cell::Cell::get) {
            // Debug builds (every test binary) check each resumed fold against a full read.
            let full = Self::fold_history(tx, run_id, SummaryHistory::empty()).await?;
            assert_eq!(folded, full, "a resumed summary fold must equal the full fold");
        }
        #[cfg(not(debug_assertions))]
        let _ = resumed;
        let Some(history) = folded else { return Ok(None) };
        if history.count != last || history.count == 0 {
            return Ok(None);
        }
        if let Some(folds) = folds
            && history.count >= FOLD_CACHE_MIN_EVENTS
        {
            folds.put(run_id, history.clone());
        }
        Ok(Some(history))
    }

    /// Folds the run's history rows after `history.count` onto `history`.
    /// `None` when the retained rows do not continue its sequence.
    async fn fold_history(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        mut history: SummaryHistory,
    ) -> Result<Option<SummaryHistory>> {
        loop {
            // Bound hydrated history to sixteen events. The transaction already
            // owns this run; sequence continuity detects missing retained rows.
            let page = Self::query(DB::SUMMARY_HISTORY_SQL)
                .bind(run_id)
                .bind(history.count)
                .bind(history.count + 16)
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
                history.record(&kind, &raw)?;
                history.count = sequence;
                history.last_id = id;
            }
            if short { break; }
        }
        Ok(Some(history))
    }

    /// Whether the run's committed history still has `last_id` at sequence
    /// `count`, and so everything before it.
    /// Event ids are never reused, so a prefix folded by a transaction that
    /// rolled back, or replaced by another writer, cannot match.
    async fn fold_prefix_intact(tx: &mut Transaction<'_, DB>, run_id: &str, count: i64, last_id: &str) -> Result<bool> {
        let row = Self::query(FOLD_PREFIX_SQL).bind(count).bind(run_id).fetch_optional(&mut **tx).await?;
        Ok(row.map(|row| DB::string(&row, "id")).transpose()?.as_deref() == Some(last_id))
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// Whether a resumed fold is checked against a full read. A test that
    /// counts statements turns it off and compares the folds itself.
    static VERIFY_FOLDS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// `fold_prefix_intact`'s single indexed read of the last cached event.
pub(super) const FOLD_PREFIX_SQL: &str = "SELECT id FROM workflow_history_events WHERE sequence=$1 AND workflow_run_id=$2";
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
}

impl SummaryHistory {
    fn empty() -> Self {
        Self::default()
    }

    fn record(&mut self, kind: &str, raw: &str) -> Result<()> {
        let payload: Value = serde_json::from_str(raw)?;
        self.bytes += (kind.len() + super::history_meter::json_len(&payload)) as i64;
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
