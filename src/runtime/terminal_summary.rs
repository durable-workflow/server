//! Run snapshots are written after the transition's final durable state.
use super::transaction::Transaction;
use super::{
    Result, backend::Backend, history_budget,
    run_observation::command_contract, run_observation_store::terminal, store::Store,
};
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

// MySQL's summary table has only the id primary key as a unique key.
// Every projected column is supplied; replacing/updating a row clears stale
// nullable wait and next-task fields just as the old DELETE + INSERT did.
macro_rules! summary_projection_sql {
    ($verb:literal, $suffix:literal) => {
        concat!($verb, " INTO workflow_run_summaries(id,workflow_instance_id,run_number,is_current_run,engine_source,projection_schema_version,class,workflow_type,namespace,compatibility,declared_entry_mode,declared_contract_source,business_key,visibility_labels,status,status_bucket,closed_reason,connection,queue,started_at,sort_timestamp,sort_key,closed_at,archived_at,archive_command_id,archive_reason,duration_ms,liveness_state,liveness_reason,repair_blocked_reason,repair_attention,task_problem,exception_count,history_event_count,history_size_bytes,history_fan_out,continue_as_new_recommended,history_budget_pressure,created_at,updated_at,wait_kind,wait_reason,wait_started_at,wait_deadline_at,open_wait_id,resume_source_kind,resume_source_id,next_task_at,next_task_id,next_task_type,next_task_status,next_task_lease_expires_at) SELECT r.id,r.workflow_instance_id,r.run_number,CASE WHEN i.current_run_id=r.id THEN TRUE ELSE FALSE END,'v2',2,r.workflow_class,r.workflow_type,COALESCE(r.namespace,i.namespace),r.compatibility,$1,$2,COALESCE(r.business_key,i.business_key),COALESCE(r.visibility_labels,i.visibility_labels),r.status,CASE WHEN r.status='completed' THEN 'completed' WHEN r.status IN ('failed','cancelled','terminated') THEN 'failed' ELSE 'running' END,r.closed_reason,r.connection,r.queue,r.started_at,$3,$4,r.closed_at,r.archived_at,r.archive_command_id,r.archive_reason,CASE WHEN r.started_at IS NULL OR r.closed_at IS NULL THEN NULL ELSE $5 END,$6,$7,CASE WHEN i.current_run_id=r.id THEN $8 ELSE 'selected_run_not_current' END,CASE WHEN $9=1 THEN TRUE ELSE FALSE END,CASE WHEN $10=1 THEN TRUE ELSE FALSE END,$11,$12,$13,$14,CASE WHEN $15='continue_as_new_recommended' THEN TRUE ELSE FALSE END,$16,r.created_at,COALESCE(r.closed_at,r.last_progress_at,r.updated_at),$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28 FROM workflow_runs r JOIN workflow_instances i ON i.id=r.workflow_instance_id WHERE r.id=$29", $suffix)
    };
}
pub(super) const SUMMARY_UPSERT_SQL: &str = summary_projection_sql!("INSERT", " ON CONFLICT(id) DO UPDATE SET workflow_instance_id=excluded.workflow_instance_id,run_number=excluded.run_number,is_current_run=excluded.is_current_run,engine_source=excluded.engine_source,projection_schema_version=excluded.projection_schema_version,class=excluded.class,workflow_type=excluded.workflow_type,namespace=excluded.namespace,compatibility=excluded.compatibility,declared_entry_mode=excluded.declared_entry_mode,declared_contract_source=excluded.declared_contract_source,business_key=excluded.business_key,visibility_labels=excluded.visibility_labels,status=excluded.status,status_bucket=excluded.status_bucket,closed_reason=excluded.closed_reason,connection=excluded.connection,queue=excluded.queue,started_at=excluded.started_at,sort_timestamp=excluded.sort_timestamp,sort_key=excluded.sort_key,closed_at=excluded.closed_at,archived_at=excluded.archived_at,archive_command_id=excluded.archive_command_id,archive_reason=excluded.archive_reason,duration_ms=excluded.duration_ms,liveness_state=excluded.liveness_state,liveness_reason=excluded.liveness_reason,repair_blocked_reason=excluded.repair_blocked_reason,repair_attention=excluded.repair_attention,task_problem=excluded.task_problem,exception_count=excluded.exception_count,history_event_count=excluded.history_event_count,history_size_bytes=excluded.history_size_bytes,history_fan_out=excluded.history_fan_out,continue_as_new_recommended=excluded.continue_as_new_recommended,history_budget_pressure=excluded.history_budget_pressure,created_at=excluded.created_at,updated_at=excluded.updated_at,wait_kind=excluded.wait_kind,wait_reason=excluded.wait_reason,wait_started_at=excluded.wait_started_at,wait_deadline_at=excluded.wait_deadline_at,open_wait_id=excluded.open_wait_id,resume_source_kind=excluded.resume_source_kind,resume_source_id=excluded.resume_source_id,next_task_at=excluded.next_task_at,next_task_id=excluded.next_task_id,next_task_type=excluded.next_task_type,next_task_status=excluded.next_task_status,next_task_lease_expires_at=excluded.next_task_lease_expires_at");
/// The same for a stored summary whose indexed columns stay as they are, which
/// is most of the time. SQLite rewrites an index when a statement names one of
/// its columns, even with the same value (Server #2366). If this changes no
/// row, [`SUMMARY_UPSERT_SQL`] follows.
pub(super) const SQLITE_UNINDEXED_SUMMARY_SQL: &str = summary_projection_sql!("INSERT", " ON CONFLICT(id) DO UPDATE SET run_number=excluded.run_number,is_current_run=excluded.is_current_run,engine_source=excluded.engine_source,projection_schema_version=excluded.projection_schema_version,class=excluded.class,compatibility=excluded.compatibility,declared_entry_mode=excluded.declared_entry_mode,declared_contract_source=excluded.declared_contract_source,business_key=excluded.business_key,visibility_labels=excluded.visibility_labels,closed_reason=excluded.closed_reason,connection=excluded.connection,started_at=excluded.started_at,sort_key=excluded.sort_key,archived_at=excluded.archived_at,archive_command_id=excluded.archive_command_id,archive_reason=excluded.archive_reason,duration_ms=excluded.duration_ms,liveness_state=excluded.liveness_state,liveness_reason=excluded.liveness_reason,repair_blocked_reason=excluded.repair_blocked_reason,repair_attention=excluded.repair_attention,task_problem=excluded.task_problem,exception_count=excluded.exception_count,history_event_count=excluded.history_event_count,history_size_bytes=excluded.history_size_bytes,history_fan_out=excluded.history_fan_out,continue_as_new_recommended=excluded.continue_as_new_recommended,history_budget_pressure=excluded.history_budget_pressure,created_at=excluded.created_at,updated_at=excluded.updated_at,wait_kind=excluded.wait_kind,wait_reason=excluded.wait_reason,wait_started_at=excluded.wait_started_at,wait_deadline_at=excluded.wait_deadline_at,open_wait_id=excluded.open_wait_id,resume_source_kind=excluded.resume_source_kind,resume_source_id=excluded.resume_source_id,next_task_at=excluded.next_task_at,next_task_id=excluded.next_task_id,next_task_type=excluded.next_task_type,next_task_status=excluded.next_task_status,next_task_lease_expires_at=excluded.next_task_lease_expires_at WHERE workflow_run_summaries.workflow_instance_id IS excluded.workflow_instance_id AND workflow_run_summaries.workflow_type IS excluded.workflow_type AND workflow_run_summaries.namespace IS excluded.namespace AND workflow_run_summaries.status IS excluded.status AND workflow_run_summaries.status_bucket IS excluded.status_bucket AND workflow_run_summaries.queue IS excluded.queue AND workflow_run_summaries.sort_timestamp IS excluded.sort_timestamp AND workflow_run_summaries.closed_at IS excluded.closed_at");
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
        // A run whose details were pruned keeps the summary that it had.
        if DB::optional_instant(&run, "details_pruned_at")?.is_some() {
            return Ok(());
        }
        let import_engine = match DB::optional_string(&run, "import_source")?.as_deref() {
            Some(super::workflow_import::IMPORT_SOURCE) => Some(super::workflow_import::ENGINE_SOURCE),
            Some(super::workflow_import::PORTABLE_IMPORT_SOURCE) => Some(super::workflow_import::PORTABLE_ENGINE_SOURCE),
            _ => None,
        };
        let last = DB::number(&run, "last_history_sequence")?;
        let Some(history) = Self::summary_history(tx, run_id, last).await? else {
            return Self::delete_run_summary(tx, run_id).await;
        };
        let census = if closed { None } else { Some(Self::summary_census(tx, run_id).await?) };
        let active = match &census {
            Some(census) => Some(Self::open_run_summary(tx, &run, census).await?),
            None => None,
        };
        let mut exceptions = match &census {
            Some(census) => census.failures,
            None => Self::scalar("SELECT COUNT(*) FROM workflow_failures WHERE workflow_run_id=$1").bind(run_id).fetch_one(&mut **tx).await?,
        };
        if history.unstored_failures {
            let [failed, timed_out] = if DB::number(&run, "run_number")? > 1 { COPIED_FAILURES } else { [""; 2] };
            exceptions += Self::scalar(DB::UNSTORED_FAILURES_SQL).bind(run_id).bind(failed).bind(timed_out).fetch_one(&mut **tx).await?;
        }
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
        let pressure = tx.history_budget.summarize(history.count, history.bytes, history.fan_out).pressure;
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
        let mut written = 0;
        for sql in DB::SUMMARY_WRITES {
            let result = Self::query(sql)
                .bind(history.entry_mode.as_deref()).bind(history.contract_source.as_deref().unwrap_or("unavailable")).bind(DB::optional_time(sort_time)).bind(sort_key.as_deref()).bind(duration).bind(state).bind(reason.as_str()).bind(repair_blocked)
                .bind(i64::from(active.as_ref().is_some_and(|summary| summary.repair_blocked == Some("unsupported_history"))))
                .bind(i64::from(active.as_ref().is_some_and(|summary| summary.problem)))
                .bind(exceptions).bind(history.count).bind(history.bytes).bind(history.fan_out).bind(pressure).bind(pressure)
                .bind(wait.map(|w| w.kind)).bind(wait.map(|w| w.reason.as_str()))
                .bind(DB::optional_time(wait.and_then(|w| w.started_at))).bind(DB::optional_time(wait.and_then(|w| w.deadline_at)))
                .bind(wait.map(|w| w.id.as_str())).bind(wait.map(|w| w.source_kind)).bind(wait.and_then(|w| w.source_id.as_deref()))
                .bind(DB::optional_time(active.as_ref().and_then(|summary| summary.available_at)))
                .bind(active.as_ref().and_then(|summary| summary.task_id.as_deref()))
                .bind(active.as_ref().and_then(|summary| summary.task_type.as_deref()))
                .bind(active.as_ref().and_then(|summary| summary.task_status.as_deref()))
                .bind(DB::optional_time(active.as_ref().and_then(|summary| summary.lease_expires_at)))
                .bind(run_id).execute(&mut **tx).await?;
            written = DB::affected(result);
            if written != 0 {
                break;
            }
        }
        if written == 0 {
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

    /// How often a statement that writes a summary ran.
    #[cfg(test)]
    pub(super) fn summary_writes(counts: &super::sql_counts::Counts) -> usize {
        DB::SUMMARY_WRITES.iter().map(|sql| counts.count(sql)).sum()
    }

    #[cfg(test)]
    pub(super) async fn qualify_summary_projection_absence(&self, run_id: &str, workflow_id: &str) {
        // The run's summary as its last transition left it, also when that
        // transition deferred it (`DW_ASYNC_RUN_SUMMARY`, Server #1683).
        self.run_summary_settled(run_id).await;
        let delete = "DELETE FROM workflow_run_summaries WHERE id=$1";
        // A pruned run keeps its summary: neither the writer nor the delete runs.
        let mut tx = self.begin().await.unwrap();
        let before = Self::projection_snapshot(&mut tx,run_id).await.unwrap();
        assert!(before.is_some());
        Self::query("UPDATE workflow_runs SET details_pruned_at='2035-01-01 00:00:00' WHERE id=$1").bind(run_id).execute(&mut *tx).await.unwrap();
        let (result,counts) = super::sql_counts::measure(Self::project_run_summary(&mut tx,run_id)).await;
        result.unwrap();
        assert_eq!(Self::projection_snapshot(&mut tx,run_id).await.unwrap(),before);
        assert_eq!(counts.count(delete),0);
        assert_eq!(Self::summary_writes(&counts),0);
        tx.rollback().await.unwrap();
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
            assert_eq!(Self::summary_writes(&counts),0,"{missing}");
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
        // Reading 32 events continues from the stored summary, which can be deferred.
        self.run_summary_settled(run_id).await;
        let mut tx = self.begin().await.unwrap();
        // A normal native start writes StartAccepted and WorkflowStarted.
        // Isolate a one-event paging fixture, then restore the real prefix.
        let saved = tx.poll_savepoint().await.unwrap();
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence>1").bind(run_id).execute(&mut *tx).await.unwrap();
        let (one, counts) = super::sql_counts::measure(Self::summary_history(&mut tx, run_id, 1)).await;
        assert_eq!(one.unwrap().unwrap().count, 1);
        assert_eq!(counts.count(DB::SUMMARY_HISTORY_SQL), 1);
        tx.rollback_poll_claim(saved).await.unwrap();
        let original = Self::query("SELECT last_history_sequence FROM workflow_runs WHERE id=$1")
            .bind(run_id).fetch_one(&mut *tx).await.unwrap();
        let mut last = DB::number(&original,"last_history_sequence").unwrap();
        assert_eq!(last, 2, "the native acceptance/start prefix is retained");
        // The stored summary holds the first two of the 32.
        for (total, pages) in [(15,1),(16,2),(17,2),(32,2)] {
            while last < total {
                Self::append(&mut tx, run_id, "SideEffectRecorded", serde_json::json!({"sequence":last,"result":null}), None, None).await.unwrap();
                last += 1;
            }
            VERIFY_RESUMED.with(|verify| verify.set(false));
            let (result, counts) = super::sql_counts::measure(Self::summary_history(&mut tx, run_id, last)).await;
            VERIFY_RESUMED.with(|verify| verify.set(true));
            assert_eq!(result.unwrap().unwrap().count, total);
            assert_eq!(counts.count(DB::SUMMARY_HISTORY_SQL), pages, "{total} events");
        }
        Self::query("DELETE FROM workflow_history_events WHERE workflow_run_id=$1 AND sequence=17")
            .bind(run_id).execute(&mut *tx).await.unwrap();
        assert!(Self::summary_history(&mut tx, run_id, last).await.unwrap().is_none(), "a missing event cannot become a complete short page");
        tx.rollback().await.unwrap();
    }

    /// A long run's summary, also the one at its close, continues from the
    /// stored one: whichever node wrote that and whenever, only the events
    /// after it are read, and the row equals that of the whole history.
    #[cfg(test)]
    pub(super) async fn qualify_resumed_summaries(&self) {
        let input = crate::codec::ValueCodec::new().unwrap().encode(&crate::codec::Value::Array(vec![])).unwrap();
        let run = self.start(serde_json::json!({"workflow_id":"projection-resumed","workflow_type":"projection",
            "task_queue":"projection","input":{"codec":"avro","blob":input}}), std::collections::BTreeMap::new(), None, None).await.unwrap();
        let run_id = run["run_id"].as_str().unwrap();
        // The projector of a deferred summary must not write beside this test.
        self.run_summary_settled(run_id).await;
        let mut tx = self.begin().await.unwrap();
        let project = async |tx: &mut Transaction<'_, DB>| {
            VERIFY_RESUMED.with(|verify| verify.set(false));
            let (result, counts) = super::sql_counts::measure(Self::project_run_summary(tx, run_id)).await;
            VERIFY_RESUMED.with(|verify| verify.set(true));
            result.unwrap();
            let reads = [STORED_HISTORY_SQL, DB::SUMMARY_HISTORY_SQL, DB::UNSTORED_FAILURES_SQL].map(|sql| counts.count(sql));
            (reads, Self::projection_snapshot(tx, run_id).await.unwrap().unwrap())
        };
        let whole = async |tx: &mut Transaction<'_, DB>| {
            Self::query("DELETE FROM workflow_run_summaries WHERE id=$1").bind(run_id).execute(&mut **tx).await.unwrap();
            project(tx).await
        };
        Self::query("UPDATE workflow_runs SET run_number=2 WHERE id=$1").bind(run_id).execute(&mut *tx).await.unwrap();
        let mut last = 2;
        // The events to append, the run's status, and the statements that read
        // the stored summary, the history's pages and the failures without a row.
        for (total, failure, status, reads) in [
            (31, None, "running", [0, 2, 0]),
            (40, None, "running", [1, 1, 0]),
            (43, Some(("ActivityFailed", "copied", Some("run-before"))), "running", [1, 1, 1]),
            (44, Some(("ActivityFailed", "has a row", None)), "running", [1, 1, 1]),
            (46, None, "waiting", [1, 1, 1]),
            (47, Some(("ChildRunFailed", "child", None)), "waiting", [1, 1, 1]),
            (49, Some(("ChildRunFailed", "child", None)), "completed", [1, 1, 1]),
        ] {
            while last < total {
                Self::append(&mut tx, run_id, "SideEffectRecorded", serde_json::json!({"sequence":last,"result":null,"parallel_group_id":"group","parallel_group_size":3}), None, None).await.unwrap();
                last += 1;
            }
            if let Some((kind, id, source)) = failure {
                let mut payload = serde_json::json!({"sequence":last,"failure_id":id});
                if let Some(source) = source {
                    payload["reused_from_run_id"] = serde_json::json!(source);
                }
                Self::append(&mut tx, run_id, "SideEffectRecorded", payload, None, None).await.unwrap();
                last += 1;
                Self::query("UPDATE workflow_history_events SET event_type=$1 WHERE workflow_run_id=$2 AND sequence=$3")
                    .bind(kind).bind(run_id).bind(last).execute(&mut *tx).await.unwrap();
            }
            Self::query("UPDATE workflow_runs SET status=$1 WHERE id=$2").bind(status).bind(run_id).execute(&mut *tx).await.unwrap();
            let (read, resumed) = project(&mut tx).await;
            assert_eq!(read, reads, "{total} events");
            assert_eq!(whole(&mut tx).await.1, resumed, "{total} events");
        }
        let row = Self::query(STORED_HISTORY_SQL).bind(run_id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(["history_event_count", "history_fan_out", "exception_count"].map(|field| DB::number(&row, field).unwrap()), [last, 3, 2]);
        tx.rollback().await.unwrap();
    }

    pub(super) async fn workflow_history_budget(
        tx: &mut Transaction<'_, DB>,
        run_id: &str,
        last: i64,
    ) -> Result<history_budget::Budget> {
        let history = match Self::stored_history(tx, run_id, last).await? {
            Some(stored) if stored.count == last => stored,
            // This calculation does not persist or repair any projection.
            _ => Self::summary_history(tx, run_id, last).await?
                .ok_or_else(|| super::refuse(axum::http::StatusCode::CONFLICT, "history_budget_unavailable"))?,
        };
        Ok(tx.history_budget.summarize(history.count, history.bytes, history.fan_out))
    }

    /// The totals of the run's `last` events, or `None` when some are missing.
    /// The run's stored summary holds those of the events before it, and a
    /// committed event never changes, so a long history isn't read again.
    async fn summary_history(tx: &mut Transaction<'_, DB>, run_id: &str, last: i64) -> Result<Option<SummaryHistory>> {
        let stored = if last < RESUME_MIN_EVENTS { None } else { Self::stored_history(tx, run_id, last).await? };
        #[cfg(debug_assertions)]
        let resumed = stored.is_some() && VERIFY_RESUMED.with(std::cell::Cell::get);
        let history = Self::fold_history(tx, run_id, stored.unwrap_or_default()).await?;
        #[cfg(debug_assertions)]
        if resumed {
            // Debug builds (every test binary) check each one against a full read.
            let mut full = Self::fold_history(tx, run_id, SummaryHistory::default()).await?;
            // A deferred summary is read outside the lock. If events came in
            // meanwhile, it isn't kept (`project_outbox_run`).
            if full.as_ref().is_none_or(|full| full.count <= last) {
                if let (Some(full), Some(history)) = (&mut full, &history) {
                    assert!(history.unstored_failures || !full.unstored_failures, "a resumed summary must know of failures without a row");
                    full.unstored_failures = history.unstored_failures;
                }
                assert_eq!(history, full, "a resumed summary must equal that of the whole history");
            }
        }
        Ok(history.filter(|history| history.count == last && last > 0))
    }

    /// What the run's stored summary says about its first events.
    async fn stored_history(tx: &mut Transaction<'_, DB>, run_id: &str, last: i64) -> Result<Option<SummaryHistory>> {
        let Some(row) = Self::query(STORED_HISTORY_SQL).bind(run_id).fetch_optional(&mut **tx).await? else { return Ok(None) };
        let stored = SummaryHistory {
            count: DB::number(&row, "history_event_count")?,
            bytes: DB::number(&row, "history_size_bytes")?,
            fan_out: DB::number(&row, "history_fan_out")?,
            entry_mode: DB::optional_string(&row, "declared_entry_mode")?,
            contract_source: DB::optional_string(&row, "declared_contract_source")?,
            unstored_failures: DB::number(&row, "exception_count")? > 0,
        };
        Ok((stored.count > 0 && stored.count <= last && stored.bytes > 0).then_some(stored))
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
                history.record(&kind, &raw)?;
                history.count = sequence;
            }
            if short { break; }
        }
        Ok(Some(history))
    }
}

#[cfg(debug_assertions)]
thread_local! {
    /// Whether a resumed summary is checked against a full read. A test that
    /// counts statements turns it off and compares them itself.
    static VERIFY_RESUMED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(super) const STORED_HISTORY_SQL: &str = "SELECT history_event_count,history_size_bytes,history_fan_out,exception_count,declared_entry_mode,declared_contract_source FROM workflow_run_summaries WHERE id=$1";
/// A shorter history is read in at most two statements, as cheap as resuming.
const RESUME_MIN_EVENTS: i64 = 32;

/// The failures that a redrive copies into the history of its new run.
const COPIED_FAILURES: [&str; 2] = ["ActivityFailed", "ActivityTimedOut"];

/// What a run's summary takes from its history.
#[derive(Default)]
#[cfg_attr(debug_assertions, derive(PartialEq, Debug))]
pub(super) struct SummaryHistory {
    count: i64,
    bytes: i64,
    fan_out: i64,
    entry_mode: Option<String>,
    contract_source: Option<String>,
    /// Whether a failure may be in the history alone. The run's own failures
    /// have rows. A child's belongs to the child's run, and one that a redrive
    /// copied to the run before.
    unstored_failures: bool,
}

impl SummaryHistory {
    fn record(&mut self, kind: &str, raw: &str) -> Result<()> {
        let payload: Value = serde_json::from_str(raw)?;
        self.bytes += (kind.len() + super::history_meter::json_len(&payload)) as i64;
        if kind == "WorkflowStarted" && self.contract_source.is_none() {
            let contract = command_contract(Some(&payload));
            self.entry_mode = contract["entry_mode"].as_str().map(str::to_owned);
            self.contract_source = contract["source"].as_str().map(str::to_owned);
        }
        self.unstored_failures |= matches!(kind, "ChildRunFailed" | "ChildRunCancelled" | "ChildRunTerminated")
            || COPIED_FAILURES.contains(&kind) && payload["reused_from_run_id"].is_string();
        self.record_fan_out(&payload);
        Ok(())
    }

    fn record_fan_out(&mut self, payload: &Value) {
        if payload["parallel_group_id"].as_str().is_none_or(str::is_empty) {
            return;
        }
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
            self.fan_out = self.fan_out.max(size);
        }
    }
}
