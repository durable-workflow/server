//! Server #1683: the per-transaction run snapshot
//! (`docs/design/writer-lock-narrowing.md`, option B).
//!
//! One write transition reads the same run row, worker registration and SDK
//! behavior flag activation probe several times: an activity continuation
//! completes the activity, completes the resumed workflow task, claims the
//! carried tasks and projects the run summary, and each step reads them
//! again. Inside one transaction that holds the transition lock, a repeated
//! read returns what the first read returned unless the transaction wrote the
//! row in between. The snapshot keeps the first answer and serves the repeats.
//!
//! - **Per transaction.** It lives in [`Transaction`] and nothing outlives
//!   the transaction, so no other transaction or node is ever served from it.
//! - **Under the transition lock only.** A transaction without the lock, such
//!   as a read snapshot, never caches.
//! - **Invalidated by every write.** [`Store::query`](super::store::Store)
//!   observes every statement template. One that writes a cached table drops
//!   every entry of every transaction, so a write site cannot be forgotten.
//!   `run_snapshot_tests` checks that no write to these tables bypasses it.
//! - **Known writes patch instead.** The history sequence allocator: a run's
//!   `last_history_sequence` comes from `Transaction::history_sequences`, and
//!   a cached row whose counter differs is never served whole. And
//!   [`RUN_WAITING_SQL`], whose status is patched into the entry, so a cached
//!   row whose status differs is never served whole either.
//! - **Savepoints.** A continuation savepoint restores the snapshot with the
//!   transaction's other caches; a rolled-back poll claim clears it.
//! - **Checked.** In debug and test builds every hit also performs the real
//!   read and asserts that both answers are equal.
//!
//! `DW_TRANSITION_RUN_SNAPSHOT=0` (or `false`) turns it off: every read then
//! runs as its original statement.
use super::backend::Backend;
use super::transaction::Transaction;
use super::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};

/// The full run row every snapshot entry holds.
pub(super) const RUN_ROW_SQL: &str = "SELECT * FROM workflow_runs WHERE id=$1";
/// The one status write whose result is patched into the snapshot. It is
/// executed only by [`Store::mark_run_waiting`].
pub(super) const RUN_WAITING_SQL: &str = "UPDATE workflow_runs SET status='waiting' WHERE id=$1";
/// `lease_credentials`' current incarnation token, which the registration
/// snapshot's `incarnation_token` column answers for an existing registration.
pub(super) const CURRENT_TOKEN_SQL: &str = "SELECT token FROM dw_worker_registration_incarnations WHERE namespace=$1 AND worker_id=$2 AND status='active' ORDER BY created_at DESC LIMIT 1";
pub(super) const ACTIVATION_PROBE_SQL: &str = "SELECT 1 FROM dw_sdk_behavior_flag_activations
            WHERE workflow_run_id=$1 AND history_sequence<=$2 LIMIT 1";

/// Tables whose rows the snapshot holds or answers for.
pub(super) const CACHED_TABLES: [&str; 4] = [
    "workflow_runs",
    "workflow_worker_registrations",
    "dw_worker_registration_incarnations",
    "dw_sdk_behavior_flag_activations",
];

/// How many statements that write a cached table have been prepared by this
/// process. A transaction's entries are valid only at the count they were
/// read at. Another transaction's writes only cost extra reads: they cannot
/// reach this transaction's rows while it holds the transition lock.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// `DW_TRANSITION_RUN_SNAPSHOT`: on unless set to `0` or `false`.
pub(super) fn configured() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("DW_TRANSITION_RUN_SNAPSHOT").map(|value| value.trim().to_ascii_lowercase()).as_deref(),
            Ok("0" | "false")
        )
    })
}

/// Every statement template [`Store::query`](super::store::Store) prepares.
pub(super) fn observe<DB: Backend>(sql: &str) {
    if writes_cached_table::<DB>(sql) {
        #[cfg(test)]
        if test_epoch::bump() {
            return;
        }
        WRITES.fetch_add(1, Ordering::SeqCst);
    }
}

/// Unit tests run in parallel in one process, so the process-wide count
/// would make their statement counts depend on each other. A test on a
/// current-thread runtime, as `#[tokio::test]` builds, runs every task on its
/// own thread and keeps its own count. Seeing fewer writes only makes the
/// debug equality check stricter.
#[cfg(test)]
mod test_epoch {
    use std::cell::Cell;
    thread_local!(static WRITES: Cell<u64> = const { Cell::new(0) });

    fn scoped() -> bool {
        tokio::runtime::Handle::try_current()
            .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread)
    }

    pub(super) fn bump() -> bool {
        scoped() && { WRITES.with(|writes| writes.set(writes.get() + 1)); true }
    }

    pub(super) fn get() -> Option<u64> {
        scoped().then(|| WRITES.with(Cell::get))
    }
}

/// Whether `sql` may change a cached row other than through a known write.
/// It errs toward yes, since an extra miss is always safe:
/// - a read (`SELECT`) never writes;
/// - a known write is patched instead;
/// - an `UPDATE`, `INSERT`/`REPLACE INTO` or `DELETE FROM` naming a cached
///   table as its target writes, anywhere in the statement (a `WITH` clause);
/// - a multi-table `UPDATE` or `DELETE` that names a cached table anywhere
///   before its `SET` or `WHERE` writes;
/// - anything else (schema changes, `TRUNCATE`) that names one writes.
///
/// A write to another table that only reads a cached one in a subquery, such
/// as `INSERT INTO … SELECT … FROM workflow_runs`, does not.
pub(super) fn writes_cached_table<DB: Backend>(sql: &str) -> bool {
    if sql == DB::HISTORY_ADVANCE_SQL || sql == DB::HISTORY_BATCH_ADVANCE_SQL || sql == RUN_WAITING_SQL {
        return false;
    }
    let words: Vec<String> = sql
        .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let cached = |word: &str| CACHED_TABLES.contains(&word);
    if !words.iter().any(|word| cached(word)) {
        return false;
    }
    match words.first().map(String::as_str) {
        Some("select") => return false,
        Some("update") => {
            let head = words.iter().take_while(|word| *word != "set");
            if head.into_iter().any(|word| cached(word)) {
                return true;
            }
        }
        Some("delete") => {
            let head = words.iter().take_while(|word| *word != "where");
            if head.into_iter().any(|word| cached(word)) {
                return true;
            }
        }
        Some("insert" | "replace" | "with") => {}
        _ => return true,
    }
    words.windows(2).any(|pair| matches!(pair[0].as_str(), "update" | "into") && cached(&pair[1]))
        || words.windows(3).any(|triple| triple[0] == "delete" && triple[1] == "from" && cached(&triple[2]))
}

fn writes() -> u64 {
    #[cfg(test)]
    if let Some(writes) = test_epoch::get() {
        return writes;
    }
    WRITES.load(Ordering::SeqCst)
}

struct RunEntry<R> {
    row: Arc<R>,
    /// The status this transaction wrote after reading `row`.
    status: Option<&'static str>,
}

impl<R> Clone for RunEntry<R> {
    fn clone(&self) -> Self {
        Self { row: self.row.clone(), status: self.status }
    }
}

/// One transaction's snapshot.
pub(super) struct Snapshot<DB: Backend> {
    enabled: bool,
    /// The write count every entry was read at.
    seen: u64,
    runs: BTreeMap<String, RunEntry<DB::Row>>,
    /// `FENCE_REGISTRATION`'s answer by namespace and worker.
    registrations: BTreeMap<(String, String), Option<Arc<DB::Row>>>,
    /// Runs with no SDK behavior flag activation at all: a probe through the
    /// run's last history sequence found none, and only this transaction
    /// could have added one since.
    activation_free: BTreeSet<String>,
}

impl<DB: Backend> Clone for Snapshot<DB> {
    fn clone(&self) -> Self {
        Self {
            enabled: self.enabled,
            seen: self.seen,
            runs: self.runs.clone(),
            registrations: self.registrations.clone(),
            activation_free: self.activation_free.clone(),
        }
    }
}

impl<DB: Backend> Snapshot<DB> {
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled, seen: writes(), runs: BTreeMap::new(), registrations: BTreeMap::new(), activation_free: BTreeSet::new() }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn clear(&mut self) {
        self.runs.clear();
        self.registrations.clear();
        self.activation_free.clear();
    }

    /// Drop every entry once any cached table was written since they were
    /// read. Whether the snapshot may answer at all.
    fn current(&mut self) -> bool {
        if !self.enabled {
            return false;
        }
        let now = writes();
        if now != self.seen {
            self.clear();
            self.seen = now;
        }
        true
    }

    /// Whether an answer read when the write count was `before` may be kept.
    fn admit(&mut self, before: u64) -> bool {
        if !self.enabled || writes() != before {
            return false;
        }
        if self.seen != before {
            self.clear();
            self.seen = before;
        }
        true
    }

    fn run(&mut self, run_id: &str) -> Option<RunEntry<DB::Row>> {
        if !self.current() {
            return None;
        }
        self.runs.get(run_id).cloned()
    }

    fn seed_run(&mut self, run_id: &str, row: Arc<DB::Row>, before: u64) {
        if self.admit(before) {
            self.runs.insert(run_id.to_owned(), RunEntry { row, status: None });
        }
    }

    /// [`RUN_WAITING_SQL`] ran for `run_id`.
    fn run_waiting(&mut self, run_id: &str) -> Result<()> {
        if !self.current() {
            return Ok(());
        }
        if let Some(entry) = self.runs.get_mut(run_id) {
            entry.status = (DB::string(&entry.row, "status")? != "waiting").then_some("waiting");
        }
        Ok(())
    }

    fn registration(&mut self, key: &(String, String)) -> Option<Option<Arc<DB::Row>>> {
        if !self.current() {
            return None;
        }
        self.registrations.get(key).cloned()
    }

    fn seed_registration(&mut self, key: (String, String), row: Option<Arc<DB::Row>>, before: u64) {
        if self.admit(before) {
            self.registrations.insert(key, row);
        }
    }

    fn knows_activation_free(&mut self, run_id: &str) -> bool {
        self.current() && self.activation_free.contains(run_id)
    }
}

/// Every column of a row as text, decoded the way the store reads columns,
/// for the debug equality check.
fn row_values<DB: Backend>(row: &DB::Row) -> Vec<(String, String)> {
    use sqlx::{Column, Row, TypeInfo};
    row.columns()
        .iter()
        .map(|column| {
            let name = column.name();
            let value = DB::optional_string(row, name)
                .map(|value| format!("text {value:?}"))
                .or_else(|_| DB::optional_number(row, name).map(|value| format!("integer {value:?}")))
                .or_else(|_| DB::optional_float(row, name).map(|value| format!("float {value:?}")))
                .or_else(|_| DB::optional_instant(row, name).map(|value| format!("time {value:?}")))
                .or_else(|_| DB::optional_document_row(row, name).map(|value| format!("document {value:?}")))
                .unwrap_or_else(|_| format!("undecoded {}", column.type_info().name()));
            (name.to_owned(), value)
        })
        .collect()
}

/// The columns of `narrow` as `full` holds them.
fn same_columns<DB: Backend>(narrow: &DB::Row, full: &DB::Row) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let narrow = row_values::<DB>(narrow);
    let full = row_values::<DB>(full);
    let held = narrow.iter()
        .map(|(name, _)| full.iter().find(|(column, _)| column == name).cloned()
            .unwrap_or_else(|| (name.clone(), "missing".to_owned())))
        .collect();
    (narrow, held)
}

fn assert_same<T: std::fmt::Debug + PartialEq>(what: &str, cached: T, real: T) {
    if cached != real {
        panic!("Server #1683 run snapshot served a stale {what}: cached {cached:?}, real read {real:?}");
    }
}

store_methods! {
    /// The debug check's real read, which is neither counted nor observed.
    fn shadow_query(sql: &'static str) -> sqlx::query::Query<'static, DB, DB::Arguments> {
        sqlx::query(sqlx::AssertSqlSafe(DB::statement(sql)))
    }

    /// `SELECT * FROM workflow_runs WHERE id=$1`, from the snapshot when it
    /// holds the row as it is now.
    pub(super) async fn run_row(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Arc<DB::Row>> {
        if let Some(row) = Self::cached_run_row(tx, run_id).await? {
            return Ok(row);
        }
        let before = writes();
        let row = Arc::new(Self::query(RUN_ROW_SQL).bind(run_id).fetch_one(&mut **tx).await?);
        tx.snapshot.seed_run(run_id, row.clone(), before);
        Ok(row)
    }

    /// [`run_row`](Self::run_row) for a run that may be missing.
    pub(super) async fn optional_run_row(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<Arc<DB::Row>>> {
        if let Some(row) = Self::cached_run_row(tx, run_id).await? {
            return Ok(Some(row));
        }
        let before = writes();
        let Some(row) = Self::query(RUN_ROW_SQL).bind(run_id).fetch_optional(&mut **tx).await? else {
            return Ok(None);
        };
        let row = Arc::new(row);
        tx.snapshot.seed_run(run_id, row.clone(), before);
        Ok(Some(row))
    }

    async fn cached_run_row(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<Option<Arc<DB::Row>>> {
        let Some(entry) = tx.snapshot.run(run_id) else {
            return Ok(None);
        };
        // A row is served whole only while every column is current.
        if entry.status.is_some() {
            return Ok(None);
        }
        if let Some(remembered) = tx.history_sequences.get(run_id)
            && DB::number(&entry.row, "last_history_sequence").ok() != Some(*remembered)
        {
            return Ok(None);
        }
        if cfg!(debug_assertions) {
            let real = Self::shadow_query(RUN_ROW_SQL).bind(run_id).fetch_optional(&mut **tx).await?;
            assert_same("run row", Some(row_values::<DB>(&entry.row)), real.as_ref().map(row_values::<DB>));
        }
        Ok(Some(entry.row))
    }

    /// A run's status. A cached row answers it, with this transaction's own
    /// status write applied. Otherwise `seed` reads the whole row into the
    /// snapshot, and without it the original narrow read runs.
    pub(super) async fn transition_run_status(tx: &mut Transaction<'_, DB>, run_id: &str, seed: bool) -> Result<String> {
        const STATUS: &str = "SELECT status FROM workflow_runs WHERE id=$1";
        if let Some(entry) = tx.snapshot.run(run_id) {
            let status = match entry.status {
                Some(status) => status.to_owned(),
                None => DB::string(&entry.row, "status")?,
            };
            if cfg!(debug_assertions) {
                let real = Self::shadow_query(STATUS).bind(run_id).fetch_optional(&mut **tx).await?;
                assert_same("run status", Some(&status), real.map(|row| DB::string(&row, "status")).transpose()?.as_ref());
            }
            return Ok(status);
        }
        if seed && tx.snapshot.enabled() {
            let row = Self::run_row(tx, run_id).await?;
            return DB::string(&row, "status");
        }
        let row = Self::query(STATUS).bind(run_id).fetch_one(&mut **tx).await?;
        DB::string(&row, "status")
    }

    /// A narrow read of run columns that no known write changes (neither
    /// `status` nor `last_history_sequence`), answered by a cached row.
    pub(super) async fn run_columns(tx: &mut Transaction<'_, DB>, run_id: &str, narrow: &'static str) -> Result<Arc<DB::Row>> {
        let patchable = narrow.contains("status") || narrow.contains("last_history_sequence") || narrow.contains('*');
        debug_assert!(!patchable, "{narrow} reads a column a known write changes");
        if !patchable && let Some(entry) = tx.snapshot.run(run_id) {
            if cfg!(debug_assertions) {
                let real = Self::shadow_query(narrow).bind(run_id).fetch_optional(&mut **tx).await?;
                let real = real.ok_or_else(|| super::refuse(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "run_snapshot_row_missing"))?;
                let (real, cached) = same_columns::<DB>(&real, &entry.row);
                assert_same(narrow, cached, real);
            }
            return Ok(entry.row);
        }
        Ok(Arc::new(Self::query(narrow).bind(run_id).fetch_one(&mut **tx).await?))
    }

    /// A run's last history sequence: the allocator's, once this transaction
    /// wrote history and still holds the run's row.
    pub(super) async fn run_last_history_sequence(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<i64> {
        const LAST: &str = "SELECT last_history_sequence FROM workflow_runs WHERE id=$1";
        if tx.snapshot.run(run_id).is_some()
            && let Some(remembered) = tx.history_sequences.get(run_id).copied()
        {
            if cfg!(debug_assertions) {
                let real = Self::shadow_query(LAST).bind(run_id).fetch_optional(&mut **tx).await?;
                assert_same("last history sequence", Some(remembered),
                    real.map(|row| DB::number(&row, "last_history_sequence")).transpose()?);
            }
            return Ok(remembered);
        }
        let row = Self::query(LAST).bind(run_id).fetch_one(&mut **tx).await?;
        DB::number(&row, "last_history_sequence")
    }

    /// [`RUN_WAITING_SQL`], patched into the snapshot.
    pub(super) async fn mark_run_waiting(tx: &mut Transaction<'_, DB>, run_id: &str) -> Result<()> {
        Self::query(RUN_WAITING_SQL).bind(run_id).execute(&mut **tx).await?;
        tx.snapshot.run_waiting(run_id)
    }

    /// `FENCE_REGISTRATION`, every registration column and the active
    /// incarnation token, from the snapshot after the first read.
    pub(super) async fn registration_row(
        tx: &mut Transaction<'_, DB>, namespace: &str, worker_id: &str,
    ) -> Result<Option<Arc<DB::Row>>> {
        use super::worker_poll_fence::FENCE_REGISTRATION;
        let key = (namespace.to_owned(), worker_id.to_owned());
        if let Some(row) = tx.snapshot.registration(&key) {
            if cfg!(debug_assertions) {
                let real = Self::shadow_query(FENCE_REGISTRATION).bind(namespace).bind(worker_id).fetch_optional(&mut **tx).await?;
                assert_same("worker registration", row.as_deref().map(row_values::<DB>), real.as_ref().map(row_values::<DB>));
            }
            return Ok(row);
        }
        let before = writes();
        let row = Self::query(FENCE_REGISTRATION).bind(namespace).bind(worker_id)
            .fetch_optional(&mut **tx).await?.map(Arc::new);
        tx.snapshot.seed_registration(key, row.clone(), before);
        Ok(row)
    }

    /// A narrow registration read: the registration snapshot, a superset of
    /// every registration column, or `narrow` itself when the snapshot is off.
    pub(super) async fn registration_columns(
        tx: &mut Transaction<'_, DB>, namespace: &str, worker_id: &str, narrow: &'static str,
    ) -> Result<Option<Arc<DB::Row>>> {
        if tx.snapshot.enabled() {
            return Self::registration_row(tx, namespace, worker_id).await;
        }
        Ok(Self::query(narrow).bind(namespace).bind(worker_id).fetch_optional(&mut **tx).await?.map(Arc::new))
    }

    /// The worker's active incarnation token ([`CURRENT_TOKEN_SQL`]). For an
    /// existing registration it is the registration snapshot's
    /// `incarnation_token`, the same subquery.
    pub(super) async fn current_incarnation_token(
        tx: &mut Transaction<'_, DB>, namespace: &str, worker_id: &str,
    ) -> Result<Option<String>> {
        if tx.snapshot.enabled()
            && let Some(row) = Self::registration_row(tx, namespace, worker_id).await?
        {
            let token = DB::optional_string(&row, "incarnation_token")?;
            if cfg!(debug_assertions) {
                let real = Self::shadow_query(CURRENT_TOKEN_SQL).bind(namespace).bind(worker_id).fetch_optional(&mut **tx).await?;
                assert_same("incarnation token", token.as_ref(), real.map(|row| DB::string(&row, "token")).transpose()?.as_ref());
            }
            return Ok(token);
        }
        Self::query(CURRENT_TOKEN_SQL).bind(namespace).bind(worker_id).fetch_optional(&mut **tx).await?
            .map(|row| DB::string(&row, "token")).transpose()
    }

    /// `has_sdk_behavior_activation_through` in a transition. A probe through
    /// the run's current last sequence that finds nothing proves the run has
    /// no activation at all: each one belongs to a stored history event. Later
    /// probes answer from that until this transaction records one.
    pub(super) async fn transition_activation_through(
        tx: &mut Transaction<'_, DB>, run_id: &str, cutoff: i64,
    ) -> Result<bool> {
        if tx.snapshot.knows_activation_free(run_id) {
            Self::assert_no_activation(&mut **tx, run_id, cutoff).await?;
            return Ok(false);
        }
        // The allocator is the only writer of the counter, so a sequence it
        // remembered is current; otherwise a current cached row's is.
        let last = match tx.history_sequences.get(run_id).copied() {
            Some(remembered) => Some(remembered),
            None => tx.snapshot.run(run_id).and_then(|entry| DB::number(&entry.row, "last_history_sequence").ok()),
        };
        let before = writes();
        let found = Self::has_sdk_behavior_activation_through(&mut **tx, run_id, cutoff).await?;
        if !found && last.is_some_and(|last| cutoff >= last) && tx.snapshot.admit(before) {
            tx.snapshot.activation_free.insert(run_id.to_owned());
        }
        Ok(found)
    }

    /// Whether this transaction already proved `run_id` has no activation.
    pub(super) fn activation_known_free(tx: &mut Transaction<'_, DB>, run_id: &str) -> bool {
        tx.snapshot.knows_activation_free(run_id)
    }

    /// The debug check for a probe the snapshot answered.
    pub(super) async fn assert_no_activation(connection: &mut DB::Connection, run_id: &str, cutoff: i64) -> Result<()> {
        if cfg!(debug_assertions) {
            let real = Self::shadow_query(ACTIVATION_PROBE_SQL).bind(run_id).bind(cutoff).fetch_optional(connection).await?;
            assert_same("SDK behavior flag activation probe", false, real.is_some());
        }
        Ok(())
    }
}
