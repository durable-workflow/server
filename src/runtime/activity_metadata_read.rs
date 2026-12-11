use super::{Result, RuntimeError, activity_metadata::{Identities, OrderKey}, backend::Backend, refuse, store::Store};
use axum::http::StatusCode;
use chrono::SecondsFormat;
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};
use std::collections::{BTreeMap, BTreeSet};

/// The most history events, or attempts, one listing page reads.
const MAX_ROWS: usize = 10_000;
/// The most stored activity history JSON one listing page reads.
const MAX_HISTORY_BYTES: i64 = 8 * 1024 * 1024;
/// The default and largest activity listing page: as many activities as the
/// listing answered whole before it was paged (Server #1691).
pub(crate) const ACTIVITY_PAGE_SIZE: usize = MAX_ROWS;

/// A page's activity rows and their attempts, by the page's ids in a JSON
/// array, as each backend expands one.
macro_rules! page_rows {
    ($columns:literal, $table:literal, $key:literal, $limit:literal) => {
        [
            concat!("SELECT ", $columns, " FROM ", $table, " WHERE workflow_run_id=$1 AND ", $key,
                " IN (SELECT jsonb_array_elements_text(CAST($2 AS jsonb))) ORDER BY id LIMIT ", $limit),
            concat!("SELECT ", $columns, " FROM ", $table, " WHERE workflow_run_id=$1 AND ", $key,
                " IN (SELECT ids.id FROM JSON_TABLE($2, '$[*]' COLUMNS (id VARCHAR(255) COLLATE utf8mb4_unicode_ci PATH '$')) ids) ORDER BY id LIMIT ", $limit),
            concat!("SELECT ", $columns, " FROM ", $table, " WHERE workflow_run_id=$1 AND ", $key,
                " IN (SELECT value FROM json_each($2)) ORDER BY id LIMIT ", $limit),
        ]
    };
}

const PAGE_EXECUTIONS: [&str; 3] = page_rows!("id,workflow_run_id,sequence,activity_type,activity_class,status,attempt_count,current_attempt_id,retry_policy,activity_options,parallel_group_path,connection,queue,created_at,started_at,last_heartbeat_at,closed_at",
    "activity_executions", "id", "10001");
const PAGE_ATTEMPTS: [&str; 3] = page_rows!("id,activity_execution_id,workflow_run_id,workflow_task_id,worker_attempt_id,attempt_number,status,lease_owner,lease_expires_at,started_at,last_heartbeat_at,closed_at",
    "activity_attempts", "activity_execution_id", "10001");

fn dialect<DB: Backend>(statements: &[&'static str; 3]) -> &'static str {
    match DB::NAME {
        "PostgreSQL" => statements[0],
        "MySQL" => statements[1],
        _ => statements[2],
    }
}

/// One requested page of a run's activities.
pub(crate) struct ActivityPage {
    pub(crate) size: usize,
    /// The page continues after the activity with this order key.
    pub(crate) after: Option<OrderKey>,
}

impl ActivityPage {
    /// The whole listing, as far as one page reaches.
    pub(crate) fn first() -> Self {
        Self { size: ACTIVITY_PAGE_SIZE, after: None }
    }

    /// `page_size` and `next_page_token` from a request's query.
    pub(crate) fn requested(query: &std::collections::HashMap<String, String>) -> Result<Self> {
        let page = super::list_pages::Page::requested(query, ACTIVITY_PAGE_SIZE)?;
        let after = match page.after {
            None => None,
            Some(token) => Some(serde_json::from_str::<OrderKey>(&token).map_err(|_| super::list_pages::invalid_token())?),
        };
        Ok(Self { size: page.size, after })
    }

    /// The continuation after an activity.
    pub(crate) fn token(key: &OrderKey) -> String {
        super::list_pages::token(&serde_json::to_string(key).expect("order keys serialize"))
    }
}

/// One page's projection input: its history events and activity rows, the
/// page's activity ids, and the key a following page continues after.
pub(crate) struct ActivityPageInput {
    pub(crate) events: Vec<Value>,
    pub(crate) executions: Vec<Value>,
    pub(crate) ids: BTreeSet<String>,
    pub(crate) next: Option<OrderKey>,
}

fn budget() -> RuntimeError {
    refuse(StatusCode::PAYLOAD_TOO_LARGE, "activity_metadata_exceeds_read_budget")
}

fn rfc3339(value: Option<chrono::DateTime<chrono::Utc>>) -> Value {
    json!(value.map(|v| v.to_rfc3339_opts(SecondsFormat::Micros, true)))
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
    /// One page of a run's activity metadata (Server #1691). The run's
    /// activity history and row identities are streamed once to order every
    /// activity as `project` does; only the page's activities are then read
    /// in full, so a page holds at most [`MAX_ROWS`] events and attempts and
    /// [`MAX_HISTORY_BYTES`] of history, and a run of any size is listed in
    /// pages. A page over that budget is refused whole, never truncated.
    pub(crate) async fn activity_metadata_input(
        &self,
        workflow_id: &str,
        run_id: &str,
        page: &ActivityPage,
    ) -> Result<ActivityPageInput> {
        let missing = || RuntimeError::Protocol {
            status: StatusCode::NOT_FOUND,
            response: json!({"workflow_id":workflow_id,"run_id":run_id,
                "reason":"run_not_found","message":"Workflow run not found."}),
        };
        // A read transaction does not take the runtime's writer-admission lock.
        // History, executions and attempts must come from one committed state;
        // PostgreSQL's default READ COMMITTED would give each statement its own.
        let mut tx = self.pool.begin_with(DB::READ_SNAPSHOT_BEGIN).await?;
        let run = Self::query("SELECT id,workflow_instance_id,namespace FROM workflow_runs WHERE id=$1 AND workflow_instance_id=$2 AND namespace=$3")
            .bind(run_id).bind(workflow_id).bind(self.namespace.as_ref())
            .fetch_optional(&mut *tx).await?.ok_or_else(missing)?;
        if DB::string(&run, "id")? != run_id
            || DB::string(&run, "workflow_instance_id")? != workflow_id
            || DB::optional_string(&run, "namespace")?.as_deref() != Some(self.namespace.as_ref())
        {
            return Err(missing());
        }
        // Order every activity. Unrelated history and mutable
        // argument/result/exception blobs are not selected.
        let mut identities = Identities::default();
        {
            let mut rows = Self::query(DB::ACTIVITY_METADATA_SCAN).bind(run_id).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                identities.event(&Self::activity_event(&row)?.0);
            }
        }
        {
            let mut rows = Self::query("SELECT id,workflow_run_id,sequence,created_at FROM activity_executions WHERE workflow_run_id=$1")
                .bind(run_id).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                if DB::string(&row, "workflow_run_id")? == run_id {
                    let created_at = rfc3339(DB::optional_instant(&row, "created_at")?);
                    identities.row(DB::string(&row, "id")?, json!(DB::number(&row, "sequence")?), &created_at);
                }
            }
        }
        let mut remaining = identities
            .ordered()
            .into_iter()
            .filter(|key| page.after.as_ref().is_none_or(|after| key > after));
        let listed: Vec<OrderKey> = remaining.by_ref().take(page.size).collect();
        let next = remaining.next().and(listed.last().cloned());
        let ids: BTreeSet<String> = listed.into_iter().map(|(_, _, id)| id).collect();
        if ids.is_empty() {
            tx.commit().await?;
            return Ok(ActivityPageInput { events: Vec::new(), executions: Vec::new(), ids, next });
        }
        // The page's history, within its budget.
        let mut events = Vec::new();
        let mut bytes = 0_i64;
        {
            let mut rows = Self::query(DB::ACTIVITY_METADATA_SCAN).bind(run_id).fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                let (event, size) = Self::activity_event(&row)?;
                if super::activity_metadata::event_names_any(&event, &ids) {
                    bytes = bytes.saturating_add(size);
                    events.push(event);
                    if events.len() > MAX_ROWS || bytes > MAX_HISTORY_BYTES {
                        return Err(budget());
                    }
                }
            }
        }
        let page_ids = serde_json::to_string(&ids)?;
        let rows = Self::query(dialect::<DB>(&PAGE_EXECUTIONS))
            .bind(run_id).bind(page_ids.as_str()).fetch_all(&mut *tx).await?;
        if rows.len() > MAX_ROWS {
            return Err(budget());
        }
        let mut executions = Vec::new();
        let mut execution_indices = BTreeMap::new();
        for row in rows {
            let id = DB::string(&row, "id")?;
            // Collations that ignore case can name another row; keep exact ids.
            if DB::string(&row, "workflow_run_id")? != run_id || !ids.contains(&id) {
                continue;
            }
            let mut value = json!({"sequence":DB::number(&row,"sequence")?,"attempt_count":DB::number(&row,"attempt_count")?,"attempts":[]});
            for field in [
                "id",
                "activity_type",
                "activity_class",
                "status",
                "current_attempt_id",
                "connection",
                "queue",
            ] {
                value[field] = json!(DB::optional_string(&row, field)?);
            }
            for field in ["retry_policy", "activity_options", "parallel_group_path"] {
                value[field] = json!(DB::optional_document_row(&row, field)?);
            }
            for field in ["created_at", "started_at", "last_heartbeat_at", "closed_at"] {
                value[field] = rfc3339(DB::optional_instant(&row, field)?);
            }
            execution_indices.insert(id, executions.len());
            executions.push(value);
        }
        let rows = Self::query(dialect::<DB>(&PAGE_ATTEMPTS))
            .bind(run_id).bind(page_ids.as_str()).fetch_all(&mut *tx).await?;
        if rows.len() > MAX_ROWS {
            return Err(budget());
        }
        for row in rows {
            if DB::string(&row, "workflow_run_id")? != run_id {
                continue;
            }
            let activity_id = DB::string(&row, "activity_execution_id")?;
            let Some(index) = execution_indices.get(&activity_id) else {
                continue;
            };
            let execution = &mut executions[*index];
            let mut attempt = json!({"attempt_number":DB::number(&row,"attempt_number")?});
            for field in [
                "id",
                "workflow_task_id",
                "worker_attempt_id",
                "status",
                "lease_owner",
            ] {
                attempt[field] = json!(DB::optional_string(&row, field)?);
            }
            for field in [
                "lease_expires_at",
                "started_at",
                "last_heartbeat_at",
                "closed_at",
            ] {
                attempt[field] = rfc3339(DB::optional_instant(&row, field)?);
            }
            execution["attempts"].as_array_mut().unwrap().push(attempt);
        }
        tx.commit().await?;
        Ok(ActivityPageInput { events, executions, ids, next })
    }

    /// One activity history row as the projection reads it, with its stored
    /// payload size. A missing payload is refused as before.
    fn activity_event(row: &DB::Row) -> Result<(Value, i64)> {
        let payload = DB::optional_document_row(row, "payload")?.ok_or_else(budget)?;
        let event = json!({
            "sequence":DB::number(row,"sequence")?,"event_type":DB::string(row,"event_type")?,
            "payload":payload,"workflow_task_id":DB::optional_string(row,"workflow_task_id")?,
            "recorded_at":DB::instant(row,"recorded_at")?.to_rfc3339_opts(SecondsFormat::Micros,true),
        });
        Ok((event, DB::optional_number(row, "payload_bytes")?.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::super::backend::Backend;
    use serde_json::json;
    use sqlx::Sqlite;

    fn start(workflow_id: &str) -> serde_json::Value {
        json!({"workflow_id":workflow_id,"workflow_type":"echo","task_queue":"test",
            "input":{"codec":"avro","blob":"wwHioz3/VYAiNwA="}})
    }

    #[tokio::test]
    async fn sqlite_metadata_snapshot_ignores_commits_after_its_first_read() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = super::super::Runtime::open(
            directory.path().join("snapshot.sqlite").to_str().unwrap(),
            "test-token".into(),
        )
        .await
        .unwrap();
        runtime.start(start("snapshot-first"), None).await.unwrap();
        let pool = runtime.sqlite_pool();
        let count = "SELECT COUNT(*) FROM workflow_history_events";
        let mut read = pool.begin_with(Sqlite::READ_SNAPSHOT_BEGIN).await.unwrap();
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        // A real runtime write commits on another WAL connection meanwhile.
        runtime.start(start("snapshot-second"), None).await.unwrap();
        let during: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        assert_eq!(during, before);
        read.rollback().await.unwrap();
        let after: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
        assert!(after > before);
    }
}
