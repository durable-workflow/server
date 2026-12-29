//! Optional, scoped hints. Readiness observation never claims another task kind.
use super::cross_kind_wakes::PollWakeSnapshot;
use super::{Result, backend::Backend, store::Store, text};
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Encode, Executor, IntoArguments, Type};

macro_rules! poll_wake_tasks_sql {
    ($tables:literal) => {
        concat!("SELECT t.id,t.namespace,t.queue ", $tables, " ON r.id=t.workflow_run_id WHERE t.namespace=$1 AND t.queue=$2 AND t.task_type!=$3 AND t.task_type IN ('workflow','activity') AND t.status IN ('ready','leased') AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) AND (t.status='ready' OR (t.status='leased' AND t.task_type='workflow' AND t.lease_expires_at<=$4)) AND (t.available_at IS NULL OR t.available_at<=$5) ORDER BY t.available_at,t.id LIMIT 100")
    };
}
pub(super) use poll_wake_tasks_sql;
pub(super) const TASKS_SQL: &str = poll_wake_tasks_sql!("FROM workflow_tasks t JOIN workflow_runs r");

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
    pub(super) async fn poll_wake_snapshot(
        &self,
        connection: &mut DB::Connection,
        body: &Value,
        kind: &str,
    ) -> Result<Option<PollWakeSnapshot>> {
        let Some(current) = self.read_poll_wake_snapshot(connection, body, kind).await? else {
            return Ok(None);
        };
        let worker_id = text(body, "worker_id")?;
        let queue = text(body, "task_queue")?;
        Ok(Some(self.cross_kind_wakes.baseline(&self.namespace, worker_id, queue, kind, current)))
    }

    async fn read_poll_wake_snapshot(
        &self,
        connection: &mut DB::Connection,
        body: &Value,
        kind: &str,
    ) -> Result<Option<PollWakeSnapshot>> {
        let worker_id = text(body, "worker_id")?;
        let queue = text(body, "task_queue")?;
        let worker = Self::query("SELECT w.capabilities,w.namespace,w.task_queue,w.worker_id,i.token FROM workflow_worker_registrations w JOIN dw_worker_registration_incarnations i ON i.namespace=w.namespace AND i.worker_id=w.worker_id AND i.status='active' WHERE w.namespace=$1 AND w.worker_id=$2 AND w.task_queue=$3 AND w.status='active'")
            .bind(self.namespace.as_ref()).bind(text(body,"worker_id")?).bind(text(body,"task_queue")?)
            .fetch_optional(&mut *connection).await?;
        let Some(worker) = worker else {
            return Ok(None);
        };
        if DB::string(&worker, "namespace")? != self.namespace.as_ref()
            || DB::string(&worker, "task_queue")? != queue
            || DB::string(&worker, "worker_id")? != worker_id
        {
            return Ok(None);
        }
        if !DB::optional_document_row(&worker, "capabilities")?.is_some_and(|caps| {
            caps.as_array()
                .is_some_and(|caps| caps.iter().any(|cap| cap == "cross_kind_poll_wake"))
        }) {
            return Ok(None);
        }
        // Only bounded routing metadata leaves the database, never task payloads or query
        // history snapshots. The same reads observe independent server nodes.
        let at = super::store::now();
        // A workflow poll's hints are the queue's activity tasks. While the
        // queue's activity dispatch is paused (Server #577) none can be
        // claimed, so none wakes the poll.
        let rows = if kind == "workflow" && Self::activity_dispatch_paused(&mut *connection, self.namespace.as_ref(), queue).await? {
            Vec::new()
        } else {
            Self::query(DB::POLL_WAKE_TASKS_SQL)
                .bind(self.namespace.as_ref())
                .bind(text(body, "task_queue")?)
                .bind(kind)
                .bind(DB::bind_time(at))
                .bind(DB::bind_time(at))
                .fetch_all(&mut *connection)
                .await?
        };
        let mut ready = Vec::new();
        for row in rows {
            // Keep the indexed SQL scope filter, then compare exact bytes:
            // the preserved MySQL collation folds case and accents.
            if DB::string(&row, "namespace")? == self.namespace.as_ref()
                && DB::string(&row, "queue")? == queue
            {
                ready.push(format!("task:{}", DB::string(&row, "id")?));
            }
        }
        if kind != "query" {
            // Query timing uses the immutable UTC6 authority fields. This
            // readiness hint still grants no claim or execution authority.
            // Read by key from the namespace's open set (Server #964).
            ready.extend(
                self.ready_query_keys(&mut *connection, text(body, "task_queue")?)
                    .await?
                    .into_iter()
                    .map(|key| format!("query:{key}")),
            );
        }
        Ok(Some(PollWakeSnapshot {
            registration: DB::string(&worker, "token")?,
            ready,
        }))
    }

    pub(super) async fn poll_queue_changed(
        &self,
        connection: &mut DB::Connection,
        body: &Value,
        kind: &str,
        previous: &mut Option<PollWakeSnapshot>,
    ) -> Result<bool> {
        let Some(before) = previous else {
            return Ok(false);
        };
        let Some(current) = self.read_poll_wake_snapshot(connection, body, kind).await? else {
            *previous = None;
            return Ok(false);
        };
        // A replacement registration cannot lend its opt-in to a held poll.
        // The original claim path still owns all registration/lease fences.
        if current.registration != before.registration {
            *previous = None;
            return Ok(false);
        }
        let changed = current.ready.iter().any(|id| !before.ready.contains(id));
        if let (Ok(worker_id), Ok(queue)) = (text(body, "worker_id"), text(body, "task_queue")) {
            self.cross_kind_wakes.remember(&self.namespace, worker_id, queue, kind, current.clone());
        }
        *previous = Some(current);
        Ok(changed)
    }
}
