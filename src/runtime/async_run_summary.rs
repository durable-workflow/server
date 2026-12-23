//! Run summaries projected after the transition commits (Server #1683,
//! `DW_ASYNC_RUN_SUMMARY`, `docs/design/async-run-summary.md`).
//!
//! With the switch on, a transition that changes a run's summary inputs
//! inserts one `dw_run_summary_outbox` row in its own transaction instead of
//! projecting the summary under the writer lock. The row's id is the run's
//! summary version. After `COMMIT` the run is queued for this node's
//! projector, which recomputes the summary with the inline projection in a
//! READ COMMITTED transaction outside the lock, and applies it only while
//! its version is still the run's newest outbox row (the guard). Rows a
//! crash left behind are swept by the maintenance loop.
//!
//! With the switch off, only `schema-upgrade` queues runs: every open one, so
//! that each has the summary this version writes (Server #2069).
use super::backend::Backend;
use super::transaction::Transaction;
use super::{Result, refuse, store::Store};
use axum::http::StatusCode;
use sqlx::Pool;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Notify, watch};

/// The most runs one projector transaction carries.
const BATCH: usize = 64;
/// How long a reader on this node waits for a queued projection.
pub(super) const SETTLE_WAIT: Duration = Duration::from_secs(1);
/// How long the projector lets queued runs gather before one transaction
/// projects them. A busy node commits far more often than the projector
/// needs to: gathering lets one projector commit, and its fsyncs, serve
/// several transitions instead of competing with each writer's commit. A
/// reader that settles ends the wait at once.
const COALESCE: Duration = Duration::from_millis(100);
/// An idle projector task ends after this; the next commit starts another.
const IDLE: Duration = Duration::from_secs(5);
/// The repair sweep's period while the switch is on.
pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(15);
/// The most outbox rows one sweep reads.
const SWEEP_ROWS: i64 = 256;
/// With the switch off: the runs one transition projects, and the transitions
/// of one maintenance tick, because others wait for them.
const QUEUED_ROWS: i64 = 16;
const QUEUED_TRANSITIONS: usize = 4;

pub(super) const OUTBOX_INSERT: &str = "INSERT INTO dw_run_summary_outbox(run_id) VALUES ($1)";
pub(super) const NEWEST_VERSION: &str = "SELECT MAX(id) FROM dw_run_summary_outbox WHERE run_id=$1";
const APPLIED: &str = "DELETE FROM dw_run_summary_outbox WHERE run_id=$1 AND id<=$2";
const SWEEP_ALL: &str = "SELECT run_id,id FROM dw_run_summary_outbox WHERE id<=$1 ORDER BY id LIMIT $2";
const SWEEP_AFTER: &str = "SELECT run_id,id FROM dw_run_summary_outbox WHERE id>$1 ORDER BY id LIMIT $2";
const OUTBOX_HIGH: &str = "SELECT MAX(id) FROM dw_run_summary_outbox";
const RUN_PENDING: &str = "SELECT id FROM dw_run_summary_outbox WHERE run_id=$1 AND id<=$2 LIMIT 1";
const ANY_PENDING: &str = "SELECT id FROM dw_run_summary_outbox WHERE id<=$1 LIMIT 1";
/// The upgrade fence (G1), read without its lock: the marker row is the
/// writer lock, so the projector only checks that no upgrade flipped it.
const MYSQL_MARKER: &str = "SELECT COUNT(*) FROM dw_server_schema WHERE engine='rust-development' AND version=$1";

/// `DW_ASYNC_RUN_SUMMARY`: on only when `1` or `true`. Read once.
pub(super) fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("DW_ASYNC_RUN_SUMMARY").map(|value| value.trim().to_ascii_lowercase()).as_deref(),
            Ok("1" | "true")
        )
    })
}

/// What one run's projection did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Projected {
    /// The summary of the run's newest version was written.
    Applied,
    /// A newer version committed while this one was being projected; its
    /// own projection supersedes this one, which was rolled back.
    Superseded,
    /// No outbox row: the stored summary is already current.
    Current,
}

/// The node's run summaries: the switch, the projector's queue and the
/// sweep's watermark. Every namespace store of a node shares one.
pub(super) struct RunSummaries<DB: Backend> {
    enabled: bool,
    state: Mutex<State>,
    wake: Notify,
    /// A settling reader's request to project now, ending [`COALESCE`].
    kick: Notify,
    /// The newest queue epoch whose projection has finished.
    settled: watch::Sender<u64>,
    /// The projector's pool (the maintenance pool when there is one) and
    /// history budget, set when the first writer begins.
    worker: OnceLock<(Pool<DB>, super::history_budget::Config)>,
    /// Test builds can hold the projector back, as a crash would.
    #[cfg(test)]
    pub(super) paused: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct State {
    epoch: u64,
    queued: BTreeMap<u64, String>,
    latest: HashMap<String, u64>,
    running: bool,
    /// The highest outbox id the previous sweep saw: `None` until the
    /// first sweep, which takes every row. With the switch off, the last id
    /// that was taken from the queue.
    swept: Option<i64>,
    last_sweep: Option<std::time::Instant>,
    /// The previous sweep left rows that the next tick takes.
    more: bool,
}

impl<DB: Backend> RunSummaries<DB> {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: Mutex::default(),
            wake: Notify::new(),
            kick: Notify::new(),
            settled: watch::channel(0).0,
            worker: OnceLock::new(),
            #[cfg(test)]
            paused: Default::default(),
        }
    }

    /// Whether transitions on this node defer the run summary.
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn configure(&self, pool: impl FnOnce() -> (Pool<DB>, super::history_budget::Config)) {
        if self.enabled && self.worker.get().is_none() {
            let _ = self.worker.set(pool());
        }
    }

    /// Wait, at most [`SETTLE_WAIT`], until the projection this node
    /// queued for `run_id` (every queued run with `None`) has finished.
    pub(super) async fn settle(&self, run_id: Option<&str>) {
        if !self.enabled {
            return;
        }
        let target = {
            let state = self.state.lock().expect("run summaries");
            match run_id {
                Some(run_id) => state.latest.get(run_id).copied(),
                None => Some(state.epoch),
            }
        };
        let Some(target) = target else { return };
        self.kick.notify_one();
        let mut settled = self.settled.subscribe();
        let _ = tokio::time::timeout(SETTLE_WAIT, settled.wait_for(|done| *done >= target)).await;
    }

    /// Whether the maintenance loop's repair sweep is due: its first tick
    /// after start, whatever the switch, and each one until no old row is
    /// left, then every [`SWEEP_INTERVAL`] while the switch is on.
    pub(super) fn sweep_due(&self) -> bool {
        let state = self.state.lock().expect("run summaries");
        match state.last_sweep {
            None => true,
            Some(_) if state.more => true,
            Some(at) => self.enabled && at.elapsed() >= SWEEP_INTERVAL,
        }
    }
}

impl<DB: Backend> RunSummaries<DB>
where
    for<'c> &'c mut DB::Connection: sqlx::Executor<'c, Database = DB>,
    DB::Arguments: sqlx::IntoArguments<DB>,
    for<'q> &'q str: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    for<'q> Option<&'q str>: sqlx::Encode<'q, DB>,
    for<'q> Option<DB::EncodedDocument>: sqlx::Encode<'q, DB>,
    for<'q> String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    for<'q> i64: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
    for<'r> i64: sqlx::Decode<'r, DB>,
    usize: sqlx::ColumnIndex<DB::Row>,
{
    /// Queue committed runs for projection and start the projector if none
    /// is running. Called only after the transition's `COMMIT`.
    pub(super) fn enqueue(self: &Arc<Self>, runs: impl IntoIterator<Item = String>) {
        let start = {
            let mut state = self.state.lock().expect("run summaries");
            for run in runs {
                state.epoch += 1;
                let epoch = state.epoch;
                if let Some(previous) = state.latest.insert(run.clone(), epoch) {
                    state.queued.remove(&previous);
                }
                state.queued.insert(epoch, run);
            }
            let start = !state.running && !state.queued.is_empty() && self.worker.get().is_some();
            state.running |= start;
            start
        };
        self.wake.notify_one();
        if start {
            tokio::spawn(self.clone().work());
        }
    }

    /// The projector: one batch of queued runs per transaction, in queue
    /// order. A failed batch is retried run by run; a run that still fails
    /// keeps its outbox row for the sweep.
    async fn work(self: Arc<Self>) {
        let (pool, budget) = self.worker.get().cloned().expect("a configured projector");
        loop {
            #[cfg(test)]
            while self.paused.load(std::sync::atomic::Ordering::SeqCst) && !pool.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let gathering = {
                let state = self.state.lock().expect("run summaries");
                (1..BATCH).contains(&state.queued.len())
            };
            if gathering {
                let _ = tokio::time::timeout(COALESCE, self.kick.notified()).await;
            }
            let batch: Vec<(u64, String)> = {
                let mut state = self.state.lock().expect("run summaries");
                if pool.is_closed() {
                    state.queued.clear();
                    state.latest.clear();
                    state.running = false;
                    return;
                }
                let mut batch = Vec::new();
                while batch.len() < BATCH {
                    let Some(entry) = state.queued.pop_first() else { break };
                    batch.push(entry);
                }
                batch
            };
            if batch.is_empty() {
                if tokio::time::timeout(IDLE, self.wake.notified()).await.is_err() {
                    let mut state = self.state.lock().expect("run summaries");
                    if state.queued.is_empty() {
                        state.running = false;
                        return;
                    }
                }
                continue;
            }
            let runs: Vec<String> = batch.iter().map(|(_, run)| run.clone()).collect();
            if let Err(error) = Store::<DB>::project_outbox_runs(&pool, budget, &runs).await {
                error.log_background_failure("run_summary_projection_failed");
            }
            let done = batch.last().map_or(0, |(epoch, _)| *epoch);
            {
                let mut state = self.state.lock().expect("run summaries");
                state.latest.retain(|_, epoch| *epoch > done);
            }
            self.settled.send_modify(|settled| *settled = (*settled).max(done));
        }
    }
}

store_methods! {
    /// The transition's deferred summary: one outbox row for `run_id`, in
    /// the transition's own transaction.
    pub(super) async fn defer_run_summary(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        Self::query(OUTBOX_INSERT).bind(run_id).execute(&mut **tx).await?;
        Ok(())
    }

    /// Project `runs` in one READ COMMITTED transaction outside the writer
    /// lock. If the batch fails, each run is tried again in its own
    /// transaction, so one failing run never holds back the others.
    pub(super) async fn project_outbox_runs(
        pool: &Pool<DB>, budget: super::history_budget::Config, runs: &[String],
    ) -> Result<Vec<Projected>> {
        match Self::project_outbox_batch(pool, budget, runs).await {
            Ok(outcomes) => Ok(outcomes),
            Err(error) if runs.len() == 1 => Err(error),
            Err(_) => {
                let mut outcomes = Vec::with_capacity(runs.len());
                let mut failed = None;
                for run in runs {
                    match Self::project_outbox_batch(pool, budget, std::slice::from_ref(run)).await {
                        Ok(mut outcome) => outcomes.append(&mut outcome),
                        Err(error) => failed = Some(error),
                    }
                }
                match failed {
                    Some(error) => Err(error),
                    None => Ok(outcomes),
                }
            }
        }
    }

    async fn project_outbox_batch(
        pool: &Pool<DB>, budget: super::history_budget::Config, runs: &[String],
    ) -> Result<Vec<Projected>> {
        let begin = DB::ASYNC_SUMMARY_BEGIN.unwrap_or(DB::READ_SNAPSHOT_BEGIN);
        let inner = pool.begin_with(begin).await?;
        let mut tx = Transaction::new(inner, budget, Default::default(), None, None);
        let mut outcomes = Vec::with_capacity(runs.len());
        for run in runs {
            outcomes.push(Self::project_outbox_run(&mut tx, run).await?);
        }
        if DB::NAME == "MySQL" {
            let marked = Self::scalar(MYSQL_MARKER)
                .bind(super::schema_upgrade::VERSION).fetch_one(&mut *tx).await?;
            if marked != 1 {
                tx.rollback().await?;
                return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "run_summary_projection_fenced"));
            }
        }
        tx.commit().await?;
        Ok(outcomes)
    }

    /// One run under the guard: its newest version is read first, the
    /// summary is recomputed from committed state, and the write stands
    /// only if that version is still the newest. Every summary-changing
    /// transition inserts its row with its state, so a write that stands
    /// read exactly the state of its version.
    pub(super) async fn project_outbox_run(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Projected> {
        let Some(version) = Self::newest_summary_version(tx, run_id).await? else {
            return Ok(Projected::Current);
        };
        tx.summary_savepoint().await?;
        Self::project_run_summary(tx, run_id).await?;
        #[cfg(test)]
        let guarded = !tx.summary_guard_off;
        #[cfg(not(test))]
        let guarded = true;
        if guarded && Self::newest_summary_version(tx, run_id).await? != Some(version) {
            tx.rollback_summary_savepoint().await?;
            return Ok(Projected::Superseded);
        }
        Self::query(APPLIED).bind(run_id).bind(version).execute(&mut **tx).await?;
        tx.release_summary_savepoint().await?;
        Ok(Projected::Applied)
    }

    pub(super) async fn newest_summary_version(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<i64>> {
        use sqlx::Row;
        let row = Self::query(NEWEST_VERSION).bind(run_id).fetch_one(&mut **tx).await?;
        Ok(row.try_get::<Option<i64>, _>(0)?)
    }

    /// The repair sweep (maintenance loop): project the runs whose outbox
    /// rows survived a whole sweep interval, so a crash between a
    /// transition's commit and its projection is repaired without racing
    /// the live projector for fresh rows. The first sweep after start takes
    /// every row. Returns how many runs it projected.
    pub(super) async fn sweep_run_summary_outbox(&self) -> Result<usize> {
        if !self.run_summaries.enabled() {
            return self.project_queued_summaries().await;
        }
        {
            let mut state = self.run_summaries.state.lock().expect("run summaries");
            state.last_sweep = Some(std::time::Instant::now());
            state.more = false;
        }
        let high = Self::query(OUTBOX_HIGH).fetch_one(&self.pool).await?;
        let high = {
            use sqlx::Row;
            high.try_get::<Option<i64>, _>(0)?
        };
        let previous = self.run_summaries.state.lock().expect("run summaries").swept;
        let through = match previous {
            Some(previous) => previous.min(high.unwrap_or(previous)),
            None => high.unwrap_or(0),
        };
        let mut runs = BTreeSet::new();
        let mut full = false;
        if high.is_some() {
            let rows = Self::query(SWEEP_ALL).bind(through).bind(SWEEP_ROWS).fetch_all(&self.pool).await?;
            full = rows.len() as i64 == SWEEP_ROWS;
            for row in rows {
                runs.insert(DB::string(&row, "run_id")?);
            }
        }
        let runs: Vec<String> = runs.into_iter().collect();
        let mut failed = None;
        for chunk in runs.chunks(BATCH) {
            if let Err(error) = Self::project_outbox_runs(&self.pool, self.history_budget, chunk).await {
                failed = Some(error);
            }
        }
        let mut state = self.run_summaries.state.lock().expect("run summaries");
        state.swept = Some(high.unwrap_or(0));
        state.more = full && failed.is_none();
        match failed {
            Some(error) => Err(error),
            None => Ok(runs.len()),
        }
    }

    /// The sweep with the switch off. Transitions write their summaries
    /// themselves then, so a queued run is projected in a transition of its
    /// own, never beside one. A run that fails keeps its row until the next
    /// start and doesn't hold up the others.
    async fn project_queued_summaries(&self) -> Result<usize> {
        let mut projected = 0;
        let mut failed = None;
        for _ in 0..QUEUED_TRANSITIONS {
            let after = self.run_summaries.state.lock().expect("run summaries").swept.unwrap_or(0);
            let mut runs = BTreeSet::new();
            let mut last = after;
            let rows = Self::query(SWEEP_AFTER).bind(after).bind(QUEUED_ROWS).fetch_all(&self.pool).await?;
            let more = rows.len() as i64 == QUEUED_ROWS;
            for row in rows {
                last = DB::number(&row, "id")?;
                runs.insert(DB::string(&row, "run_id")?);
            }
            let runs: Vec<String> = runs.into_iter().collect();
            if !runs.is_empty() && self.project_queued(&runs).await.is_err() {
                for run in &runs {
                    if let Err(error) = self.project_queued(std::slice::from_ref(run)).await {
                        failed = Some(error);
                    }
                }
            }
            projected += runs.len();
            let mut state = self.run_summaries.state.lock().expect("run summaries");
            state.last_sweep = Some(std::time::Instant::now());
            state.swept = Some(last);
            state.more = more;
            if !more {
                break;
            }
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(projected),
        }
    }

    async fn project_queued(&self, runs: &[String]) -> Result<()> {
        let mut tx = self.begin().await?;
        for run in runs {
            Self::project_run_summary(&mut tx, run).await?;
            Self::query("DELETE FROM dw_run_summary_outbox WHERE run_id=$1").bind(run.as_str()).execute(&mut *tx).await?;
        }
        tx.commit().await
    }

    /// A reader waits for the run's projections committed before it
    /// started: this node's queue first, then any other node's, through the
    /// outbox rows still in the database. Both waits share [`SETTLE_WAIT`].
    pub(super) async fn run_summary_settled(&self, run_id: &str) {
        self.run_summaries.settle(Some(run_id)).await;
        self.outbox_settled(Some(run_id)).await;
    }

    /// A list or operator reader waits for every projection committed
    /// before it started, on any node.
    pub(super) async fn run_summaries_settled(&self) {
        self.run_summaries.settle(None).await;
        self.outbox_settled(None).await;
    }

    /// Poll, at most [`SETTLE_WAIT`], until no outbox row (of `run_id`, or of
    /// any run) that existed when the wait began remains. Rows committed
    /// later never extend it, so a busy node does not hold its readers.
    /// The wait is best effort: an error ends it, and the read goes on.
    async fn outbox_settled(&self, run_id: Option<&str>) {
        if !self.run_summaries.enabled() {
            return;
        }
        let high = match run_id {
            Some(run_id) => Self::query(NEWEST_VERSION).bind(run_id).fetch_one(&self.pool).await,
            None => Self::query(OUTBOX_HIGH).fetch_one(&self.pool).await,
        };
        let Some(high) = high.ok().and_then(|row| sqlx::Row::try_get::<Option<i64>, _>(&row, 0).ok().flatten()) else {
            return;
        };
        let deadline = std::time::Instant::now() + SETTLE_WAIT;
        while std::time::Instant::now() < deadline {
            let pending = match run_id {
                Some(run_id) => Self::query(RUN_PENDING).bind(run_id).bind(high).fetch_optional(&self.pool).await,
                None => Self::query(ANY_PENDING).bind(high).fetch_optional(&self.pool).await,
            };
            if !matches!(pending, Ok(Some(_))) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
