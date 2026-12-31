//! A query poll's request ID. The claim that hands a query to a poll notes it
//! under the poll's ID in its own transaction, so a repeat whose first answer
//! was lost gets the same query while its lease lasts. A poll that gets no
//! query writes nothing, and its ID polls again.
//!
//! An ID that got a query never gets another one. A poll can still wait here
//! after its connection died unnoticed. Once a repeat has the query, it ends
//! and doesn't take the next one, whose answer nobody would read.
use super::{
    Backend, ColumnIndex, Decode, Encode, Executor, IntoArguments, QueryClaim, QueryReader, QueryTaskConfig, Result, Store,
    Transaction, Type, Value, authority, json, key, now,
};
use sha2::{Digest, Sha256};

// Distinct from the query task prefix, so query scans never see these rows.
const PREFIX: &str = "dw-native-query-poll:";

pub(super) struct QueryPollRequest<'a> {
    pub(super) id: &'a str,
    key: String,
}

impl<'a> QueryPollRequest<'a> {
    /// `proof` names the worker's registration: a new one starts over.
    pub(super) fn new(namespace: &str, queue: &str, proof: &str, id: &'a str) -> Self {
        // MySQL and MariaDB keys are varchar(64): keep 128 bits of the digest.
        let digest: String = Sha256::digest(json!([namespace, queue, proof, id]).to_string().as_bytes())[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self { id, key: format!("{PREFIX}{digest}") }
    }
}

store_methods! {
    /// Whether this ID already got a query. The claim decides under the lock
    /// what a repeat gets.
    pub(super) async fn query_poll_answered(connection: &mut DB::Connection, request: &QueryPollRequest<'_>) -> Result<bool> {
        Ok(match Self::query(DB::QUERY_CACHE_GET).bind(&request.key).fetch_optional(connection).await? {
            Some(row) => DB::number(&row, "expiration")? > now(),
            None => false,
        })
    }

    /// What an ID that already got a query gets now: that query, while its
    /// lease lasts, and otherwise nothing more.
    pub(super) async fn repeated_query_poll(
        tx: &mut Transaction<'_, DB>, request: &QueryPollRequest<'_>, owner: &str, reader: QueryReader<'_>,
    ) -> Result<Option<QueryClaim>> {
        let Some(row) = Self::query(DB::QUERY_CACHE_GET).bind(&request.key).fetch_optional(&mut **tx).await? else {
            return Ok(None);
        };
        if DB::number(&row, "expiration")? <= now() {
            return Ok(None);
        }
        let note: Value = serde_json::from_str(&DB::string(&row, "value")?)?;
        let Some(row) = Self::query(DB::QUERY_CACHE_GET).bind(key(super::text(&note, "query_task_id")?)?).fetch_optional(&mut **tx).await? else {
            return Ok(Some(QueryClaim::Over));
        };
        let task: Value = serde_json::from_str(&DB::string(&row, "value")?)?;
        let at = authority::now();
        let deliverable = task["status"] == "leased"
            && task["lease_owner"] == owner
            && task["registration_incarnation"] == reader.proof
            && task["poll_request_id"] == request.id
            && authority::timestamp(&task["lease_expires_at"]).is_some_and(|lease| lease > at)
            && authority::deadline(&task).is_some_and(|deadline| deadline > at)
            && (reader.flag_protocol || task[super::FLAGS_READER_REQUIRED] != true);
        Ok(Some(if deliverable {
            QueryClaim::Task(Self::query_delivery(&mut **tx, &task, reader.pages).await?)
        } else {
            QueryClaim::Over
        }))
    }

    /// Notes the query that this ID gets. The note outlasts the lease, and
    /// every poll that was already waiting under the ID.
    pub(super) async fn note_query_poll(
        &self, tx: &mut Transaction<'_, DB>, request: &QueryPollRequest<'_>, task_id: &str, config: &QueryTaskConfig,
    ) -> Result<()> {
        self.sweep_query_polls(tx).await?;
        let kept = config.lease_timeout_seconds.max(1).saturating_add(config.poll_timeout_seconds.max(1)).saturating_add(5);
        Self::query(DB::QUERY_CACHE_PUT).bind(&request.key).bind(json!({"query_task_id": task_id}).to_string()).bind(now().saturating_add(kept))
            .execute(&mut **tx).await?;
        Ok(())
    }

    /// Retires a bounded batch of expired notes once per configured interval.
    pub(in crate::runtime) async fn sweep_query_polls(&self, tx: &mut Transaction<'_, DB>) -> Result<()> {
        if !self.poll_sweeps.due(crate::runtime::poll_sweeps::Kind::Query, self.poll_sweep_config.interval) {
            return Ok(());
        }
        let expired = Self::query(DB::QUERY_POLL_EXPIRED).bind(now()).bind(self.poll_sweep_config.batch).fetch_all(&mut **tx).await?;
        for row in expired {
            Self::query(DB::QUERY_CACHE_DELETE).bind(DB::string(&row, "key")?).execute(&mut **tx).await?;
        }
        Ok(())
    }

    /// Server #1057: whether a claim would find no query and write nothing,
    /// read in one snapshot without the transition lock:
    /// - this request ID has got no query;
    /// - the claim would accept the registration: the same live proof and poll
    ///   fence, on this queue;
    /// - the namespace has no open query task and no query bookkeeping due
    ///   (`query_bookkeeping_idle`).
    ///
    /// What this can't tell exactly is left to the claim, which keeps its own
    /// answers and refusals. `snapshot_taken` runs once the snapshot has read
    /// its first row; only tests use it, to order a racing commit against it.
    pub(super) async fn no_query_to_claim(
        &self, body: &Value, config: &QueryTaskConfig, proof: &str,
        fence: Option<&crate::runtime::worker_poll_fence::WorkerPollFence>,
        request: Option<&QueryPollRequest<'_>>,
        snapshot_taken: impl std::future::Future<Output = ()>,
    ) -> Result<bool> {
        // One fixed snapshot whatever the server's configured isolation.
        let mut read = self.begin_repeatable_read().await?;
        let proven = self.no_query_to_claim_in(&mut read, body, config, proof, fence, request, snapshot_taken).await?;
        read.commit().await?;
        Ok(proven)
    }

    #[allow(clippy::too_many_arguments)]
    async fn no_query_to_claim_in(
        &self, tx: &mut Transaction<'_, DB>, body: &Value, config: &QueryTaskConfig, proof: &str,
        fence: Option<&crate::runtime::worker_poll_fence::WorkerPollFence>,
        request: Option<&QueryPollRequest<'_>>,
        snapshot_taken: impl std::future::Future<Output = ()>,
    ) -> Result<bool> {
        let owner = super::text(body, "worker_id")?;
        let worker = Self::query("SELECT task_queue FROM workflow_worker_registrations WHERE namespace=$1 AND worker_id=$2 AND status='active'")
            .bind(self.namespace.as_ref()).bind(owner).fetch_optional(&mut **tx).await?;
        snapshot_taken.await;
        let Some(worker) = worker else { return Ok(false); };
        if DB::string(&worker, "task_queue")? != super::text(body, "task_queue")?
            || Self::query_worker_proof(&mut **tx, self.namespace.as_ref(), owner, config).await?.as_deref() != Some(proof)
        {
            return Ok(false);
        }
        if let Some(fence) = fence && !self.worker_poll_fence_holds_in(tx, fence, owner).await? {
            return Ok(false);
        }
        if let Some(request) = request && Self::query_poll_answered(&mut **tx, request).await? {
            return Ok(false);
        }
        Self::query_bookkeeping_idle(tx, self.namespace.as_ref()).await
    }
}
