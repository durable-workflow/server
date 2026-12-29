//! PostgreSQL initialization and ownership checks for the native runtime.
use std::{sync::OnceLock, time::Duration};

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{
    Connection, PgConnection, PgPool, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
    types::Json,
};

use super::{Result, refuse, schema_upgrade::{Catalog, Marker, Part, Previous, VERSION}};

/// The schema of Server 3.76.0.
const PREVIOUS: Previous = Previous {
    version: 34,
    checksum: "2cbff65bdc9d898b46d128679b5378f3cc477c66bc88871c3c6d27d7f2c7e0994428b66ac45a00afb1c187e14593b694",
};
const STEP: &str = include_str!("../../migrations/postgres/0035_from_3.76.sql");
pub const CATALOG_QUERY: &str = include_str!("postgres-catalog.sql");
type Rows = Vec<(String, String, Json<Value>)>;

macro_rules! status_candidates {
    ($status:literal, $limit:literal) => {
        concat!("(SELECT t.*,r.workflow_type FROM workflow_tasks t ",
            "JOIN LATERAL (SELECT r.workflow_type FROM workflow_runs r ",
            "WHERE r.id=t.workflow_run_id AND (r.status IN ('pending','running','waiting') OR (r.status='cancelled' AND t.task_type='activity')) ",
            "AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$6) LIMIT 1) r ON true ",
            "WHERE t.namespace COLLATE \"C\"=$1 AND t.queue COLLATE \"C\"=$2 AND t.task_type COLLATE \"C\"=$3 AND t.status COLLATE \"C\"='", $status, "' ",
            "AND (t.status='ready' OR (t.task_type='workflow' AND t.lease_expires_at<=$4)) ",
            "AND (t.available_at IS NULL OR t.available_at<=$5) ",
            "AND (t.task_type<>'workflow' OR NOT EXISTS (",
            "SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status='leased' ",
            "AND o.id<>t.id AND o.lease_expires_at>$7)) ",
            "ORDER BY t.priority,t.available_at,t.id LIMIT ", $limit, ")")
    };
}

macro_rules! postgres_task_candidates_sql {
    ($limit:literal) => {
        concat!("SELECT * FROM (", status_candidates!("ready", $limit),
            " UNION ALL ", status_candidates!("leased", $limit),
            ") AS candidates ORDER BY priority,available_at,id LIMIT ", $limit)
    };
}

macro_rules! postgres_activity_task_candidates_sql {
    ($limit:literal) => {
        concat!(
            "SELECT t.*,r.workflow_type FROM workflow_tasks t ",
            "JOIN LATERAL (SELECT r.workflow_type FROM workflow_runs r ",
            "WHERE r.id=t.workflow_run_id AND r.status IN ('pending','running','waiting','cancelled') ",
            "AND (COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,'')) IS NULL OR COALESCE(NULLIF(t.compatibility,''),NULLIF(r.compatibility,''))=$4) LIMIT 1) r ON true ",
            "WHERE t.namespace COLLATE \"C\"=$1 AND t.queue COLLATE \"C\"=$2 AND t.task_type COLLATE \"C\"='activity' AND t.status COLLATE \"C\"='ready' ",
            "AND (t.available_at IS NULL OR t.available_at<=$3) ",
            "ORDER BY t.priority,t.available_at,t.id LIMIT ",
            $limit
        )
    };
}

// The disjoint ranges keep their first 100 fully filtered candidates. LATERAL
// keeps each fully filtered run lookup correlated, including before the tables
// have statistics. Keep compatibility under its LIMIT rather than estimating a
// second filter on the joined relation.
// Opaque scope keys use byte equality, matching the retained deterministic
// default collation, through the dedicated C-collated index. Their collation
// does not change the priority/availability/id ordering.
pub(super) const TASK_CANDIDATES_SQL: &str = postgres_task_candidates_sql!("100");
pub(super) const FIRST_TASK_CANDIDATES_SQL: &str = postgres_task_candidates_sql!("10");
// Activity polls never reclaim leased tasks and never take the same-run
// workflow lease fence, so they execute one ready-only index scan (Server #2248).
pub(super) const ACTIVITY_TASK_CANDIDATES_SQL: &str = postgres_activity_task_candidates_sql!("100");
pub(super) const FIRST_ACTIVITY_TASK_CANDIDATES_SQL: &str = postgres_activity_task_candidates_sql!("10");

fn migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| {
        let mut migrations = Migrator::with_migrations(vec![Migration::new(
            VERSION, "complete schema".into(), MigrationType::Simple,
            include_str!("../../migrations/postgres/schema.sql").into_sql_str(), false,
        )]);
        migrations.set_locking(false);
        migrations
    })
}

fn migration() -> &'static Migration {
    migrator().iter().next().expect("one PostgreSQL migration")
}

fn runtime_pool_options() -> PgPoolOptions {
    runtime_pool_options_within(super::backend::ReplyBounds::RUNTIME)
}

/// The runtime pool's options with explicit reply bounds (tests shorten
/// them). A new connection starts with the statement reply bound and a
/// released one waits for SQLx's release ping only up to the release bound,
/// then is discarded (Server #1368).
pub(super) fn runtime_pool_options_within(bounds: super::backend::ReplyBounds) -> PgPoolOptions {
    super::backend::test_idle_connections_within(PgPoolOptions::new(), bounds)
        .max_connections(crate::statement_cache::REQUEST_CONNECTIONS)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.statement));
                Ok(())
            })
        })
        .after_release(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.release));
                Ok(true)
            })
        })
}

fn options(options: PgConnectOptions) -> PgConnectOptions {
    options
        .application_name("durable-workflow-rust-development")
        .options([
            ("search_path", "public"),
            ("timezone", "UTC"),
            ("lock_timeout", "5000ms"),
            ("statement_timeout", "30000ms"),
            // Reuse cached generic plans across polls and completions instead
            // of re-planning hot prepared statements under skewed queue
            // backlogs or fresh ULIDs (Server #2248).
            ("plan_cache_mode", "force_generic_plan"),
        ])
}

/// What this Server creates, as PostgreSQL itself describes it. It has types,
/// precision, defaults, indexes, foreign keys and the owners of sequences, but
/// no rows and no positions of sequences.
fn expected() -> Result<Rows> {
    Ok(serde_json::from_str(include_str!("../../migrations/postgres/catalog.json"))?)
}

/// The names of the Server's tables and sequences.
fn relations(expected: &Rows) -> Vec<String> {
    expected.iter().filter(|(kind, ..)| kind == "relation").map(|(_, name, _)| name.clone()).collect()
}

fn parts(rows: Rows) -> Catalog {
    rows.into_iter().map(|(kind, name, definition)| Part {
        closed: kind != "index",
        name: format!("{kind} {name}"),
        definition: definition.0.to_string(),
    }).collect()
}

/// The Server's tables as they are, with everything in them.
async fn catalog(connection: &mut PgConnection) -> Result<Catalog> {
    Ok(parts(sqlx::query_as(CATALOG_QUERY).bind(relations(&expected()?)).fetch_all(connection).await?))
}

/// The names in the database that this Server needs for itself.
async fn taken(connection: &mut PgConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname=ANY($1) ORDER BY c.relname")
        .bind(relations(&expected()?)).fetch_all(connection).await?)
}

async fn empty(connection: &mut PgConnection) -> Result<bool> {
    Ok(taken(connection).await?.is_empty())
}

async fn marked(connection: &mut PgConnection) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND lower(c.relname)='dw_server_schema')")
        .fetch_one(connection).await?)
}

async fn verify_scope(connection: &mut PgConnection) -> Result<()> {
    let public: bool = sqlx::query_scalar("SELECT COALESCE(current_schema()='public',false)")
        .fetch_one(&mut *connection)
        .await?;
    if !public {
        return Err(refuse(
            StatusCode::CONFLICT,
            "postgres_public_schema_required",
        ));
    }
    Ok(())
}

/// The refusal for a database without a marker.
async fn unowned(connection: &mut PgConnection) -> Result<super::RuntimeError> {
    Ok(super::schema_upgrade::unowned(&taken(connection).await?))
}

async fn marker(connection: &mut PgConnection) -> Result<Marker> {
    let markers: Vec<(String, i64)> = sqlx::query_as("SELECT engine,version FROM public.dw_server_schema")
        .fetch_all(connection).await?;
    Marker::of(&markers, &PREVIOUS)
}

async fn applied(connection: &mut PgConnection) -> Result<Vec<(i64, bool, Vec<u8>)>> {
    Ok(sqlx::query_as("SELECT version,success,checksum FROM public._sqlx_migrations ORDER BY version")
        .fetch_all(connection).await?)
}

pub(super) async fn verify_history(connection: &mut PgConnection) -> Result<()> {
    marker(connection).await?.current()?;
    super::schema_upgrade::recorded(&applied(connection).await?, migration())
}

pub(super) async fn verify(connection: &mut PgConnection) -> Result<()> {
    verify_scope(connection).await?;
    verify_history(connection).await?;
    super::schema_upgrade::compare(&parts(expected()?), &catalog(connection).await?)
}

async fn preflight(connection: &mut PgConnection) -> Result<()> {
    verify_scope(connection).await?;
    if marked(connection).await? {
        verify(connection).await
    } else if empty(connection).await? {
        Ok(())
    } else {
        Err(unowned(connection).await?)
    }
}

/// Moves the database to this schema. The caller holds the bootstrap lock in
/// one transaction, so everything commits together or not at all, and the
/// result is compared with the complete schema. Returns the version found.
async fn upgrade_marked(connection: &mut PgConnection) -> Result<i64> {
    if marker(connection).await? == Marker::Current {
        verify(connection).await?;
        return Ok(VERSION);
    }
    PREVIOUS.recorded(&applied(connection).await?)?;
    sqlx::raw_sql(STEP).execute(&mut *connection).await?;
    let migration = migration();
    sqlx::query("UPDATE public._sqlx_migrations SET version=$1,description=$2,checksum=$3")
        .bind(migration.version).bind(migration.description.as_ref()).bind(migration.checksum.as_ref())
        .execute(&mut *connection).await?;
    verify(connection).await?;
    Ok(PREVIOUS.version)
}

/// Prepared native PostgreSQL storage, with a bounded connection pool.
/// This does not expose PostgreSQL HTTP execution yet.
pub struct PostgresStorage {
    pool: PgPool,
}

impl PostgresStorage {
    pub(super) fn into_pool(self) -> PgPool {
        self.pool
    }
    /// Inspect before opening a writable pool. The database must already exist;
    /// the only admitted schema is public, with no concurrent PHP writers.
    pub async fn open(connect_options: PgConnectOptions) -> Result<Self> {
        let connect_options = options(connect_options);
        let mut connection = PgConnection::connect_with(&connect_options).await?;
        let result = async {
            let mut read = connection
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await?;
            preflight(&mut read).await?;
            read.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        connection.close().await?;
        if super::schema_upgrade::needed(&result) {
            super::schema_upgrade::upgraded_at_start(Self::upgrade(connect_options.clone()).await?);
        } else {
            result?;
        }

        let pool = runtime_pool_options()
            .connect_with(connect_options)
            .await?;
        let result = async {
            let mut tx = pool.begin().await?;
            // Fixed product-specific key, scoped to this database. It is
            // released by PostgreSQL on commit, rollback or process death.
            sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                .execute(&mut *tx)
                .await?;
            verify_scope(&mut tx).await?;
            if marked(&mut tx).await? {
                verify(&mut tx).await?;
            } else if empty(&mut tx).await? {
                migrator().run(&mut *tx).await?;
                verify(&mut tx).await?;
            } else {
                return Err(unowned(&mut tx).await?);
            }
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        if let Err(error) = result {
            pool.close().await;
            return Err(error);
        }
        Ok(Self { pool })
    }

    /// Open an initialized native database for an offline console command
    /// (Server #973). There is no bootstrap path: under the bootstrap
    /// advisory lock, the pool's own connection must find the native marker
    /// and the exact schema, or the database is refused as it is. A command
    /// that only reads checks in a read-only transaction, without the lock.
    pub(super) async fn open_existing(connect_options: PgConnectOptions, writable: bool) -> Result<PgPool> {
        let pool = runtime_pool_options()
            .max_connections(1)
            .connect_with(options(connect_options))
            .await?;
        let result = async {
            let mut tx = if writable {
                let mut tx = pool.begin().await?;
                sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                    .execute(&mut *tx)
                    .await?;
                tx
            } else {
                pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?
            };
            verify_scope(&mut tx).await?;
            if !marked(&mut tx).await? {
                return Err(unowned(&mut tx).await?);
            }
            verify(&mut tx).await?;
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        if let Err(error) = result {
            pool.close().await;
            return Err(error);
        }
        Ok(pool)
    }

    /// Upgrade the schema before this one, in one
    /// transaction under the bootstrap advisory lock. Returns the version
    /// found; a current database is only verified.
    pub(super) async fn upgrade(connect_options: PgConnectOptions) -> Result<i64> {
        let mut connection = PgConnection::connect_with(&options(connect_options)).await?;
        let result = async {
            let mut tx = connection.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
                .execute(&mut *tx)
                .await?;
            verify_scope(&mut tx).await?;
            if !marked(&mut tx).await? {
                return Err(unowned(&mut tx).await?);
            }
            let from = upgrade_marked(&mut tx).await?;
            tx.commit().await?;
            Ok::<_, super::RuntimeError>(from)
        }
        .await;
        connection.close().await?;
        result
    }

    /// Read-only inspection of an already initialized native database.
    /// It creates no ledger or schema and refuses empty/PHP databases.
    pub async fn check(connect_options: PgConnectOptions) -> Result<()> {
        let mut connection = PgConnection::connect_with(&options(connect_options)).await?;
        let result = async {
            let mut tx = connection
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await?;
            if !marked(&mut tx).await? {
                return Err(unowned(&mut tx).await?);
            }
            verify(&mut tx).await?;
            tx.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        connection.close().await?;
        result
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use sqlx::{
        ConnectOptions, SqlSafeStr,
        migrate::{Migrate, MigrateDatabase},
        postgres::Postgres,
    };
    use std::{process::Command, str::FromStr};

    struct Database {
        options: PgConnectOptions,
        url: String,
    }

    impl Database {
        async fn new() -> Self {
            let base = std::env::var("DW_TEST_POSTGRES_URL")
                .expect("explicit PostgreSQL qualification requires DW_TEST_POSTGRES_URL and a disposable create-database role");
            let base = PgConnectOptions::from_str(&base).unwrap();
            let name = format!(
                "dw_qualification_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            );
            let options = options(base.database(&name));
            let url = options.to_url_lossy().to_string();
            Postgres::create_database(&url).await.unwrap();
            Self { options, url }
        }

        async fn connection(&self) -> PgConnection {
            PgConnection::connect_with(&self.options).await.unwrap()
        }

        async fn remove(self) {
            Postgres::drop_database(&self.url).await.unwrap();
        }
    }

    /// Server #1355, silent peer: a connection handed out after its
    /// pre-checkout ping went unanswered must see a reply within the bound, or
    /// its statement fails and the connection is replaced; it never holds the
    /// request until the operating system gives up on the peer. The proxy
    /// holds every reply once the pool's only connection has idled a second.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_connection_whose_ping_went_unanswered_fails_within_its_reply_bound() {
        use super::super::test_reply_gate::{ReplyGate, forward};
        use std::sync::{Arc, atomic::Ordering};
        let bound = Duration::from_secs(3);
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let gate = Arc::new(ReplyGate::default());
            let proxy = tokio::spawn(forward(listener, format!("{}:{}", db.options.get_host(), db.options.get_port()), gate.clone()));
            let pool = super::super::backend::test_idle_connections_within(
                PgPoolOptions::new().max_connections(1).acquire_timeout(Duration::from_secs(5)),
                super::super::backend::ReplyBounds { unanswered_ping: bound, ..super::super::backend::ReplyBounds::RUNTIME },
            )
            .connect_with(db.options.clone().host("127.0.0.1").port(port))
            .await
            .unwrap();
            let mut connection = pool.acquire().await.unwrap();
            let silent: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *connection).await.unwrap();
            connection.return_to_pool().await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            let outcome = async {
                let mut connection = pool.acquire().await?;
                sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *connection).await
            }
            .await;
            let waited = started.elapsed();
            gate.release();
            assert!(matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
                "a silent peer fails the statement: {outcome:?}");
            let ceiling = super::super::backend::CHECKOUT_PING_BUDGET + bound + Duration::from_secs(2);
            assert!(waited < ceiling, "the statement failed within the bound: {waited:?}");
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            let next: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *replacement).await.unwrap();
            assert_ne!(next, silent, "the silent connection was discarded");
            drop(replacement);
            pool.close().await;
            proxy.abort();
            db.remove().await;
        })
        .await
        .expect("bounded silent-peer qualification");
    }

    /// Reply bounds short enough for a qualification (Server #1368).
    const SHORT_REPLIES: super::super::backend::ReplyBounds = super::super::backend::ReplyBounds {
        statement: Duration::from_secs(3),
        release: Duration::from_secs(3),
        ..super::super::backend::ReplyBounds::RUNTIME
    };

    type SilentPeer = (PgPool, std::sync::Arc<super::super::test_reply_gate::ReplyGate>, tokio::task::JoinHandle<()>);

    /// A one-connection runtime pool with `bounds`, behind a reply gate.
    async fn silent_peer_pool(db: &Database, bounds: super::super::backend::ReplyBounds) -> SilentPeer {
        use super::super::test_reply_gate::{ReplyGate, forward};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gate = std::sync::Arc::new(ReplyGate::default());
        let proxy = tokio::spawn(forward(listener, format!("{}:{}", db.options.get_host(), db.options.get_port()), gate.clone()));
        let pool = super::runtime_pool_options_within(bounds).max_connections(1)
            .connect_with(db.options.clone().host("127.0.0.1").port(port)).await.unwrap();
        (pool, gate, proxy)
    }

    /// Lets every held reply through, closes the pool and the proxy and
    /// drops the database: run after the qualification's timed part, so a
    /// timeout still cleans up.
    async fn close_silent_peer_pool((pool, gate, proxy): SilentPeer, db: Database) {
        gate.release();
        let _ = tokio::time::timeout(Duration::from_secs(10), pool.close()).await;
        proxy.abort();
        db.remove().await;
    }

    async fn backend_pid(connection: &mut PgConnection) -> i32 {
        sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(connection).await.unwrap()
    }

    /// Server #1368, silent peer with a statement in flight: the statement
    /// fails within the statement reply bound and the connection is
    /// discarded, instead of holding the request until the operating system
    /// gives up on the peer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_statement_in_flight_on_a_silent_peer_fails_within_its_reply_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            let outcome = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&mut *connection).await;
            let waited = started.elapsed();
            assert!(matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut),
                "a silent peer fails the statement: {outcome:?}");
            assert!(waited >= SHORT_REPLIES.statement - Duration::from_millis(100)
                && waited < SHORT_REPLIES.statement + Duration::from_secs(2), "within the statement bound: {waited:?}");
            let returned = tokio::time::Instant::now();
            connection.return_to_pool().await;
            assert!(returned.elapsed() < Duration::from_secs(1), "a connection out of step is discarded at once");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the silent connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded in-flight silent-peer qualification");
    }

    /// Server #1368, silent peer during release: SQLx's release ping goes
    /// unanswered. The return (what `ProbeConnection::finish` awaits before
    /// it frees a budget slot) ends within the release reply bound and the
    /// connection is discarded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_release_on_a_silent_peer_ends_within_its_reply_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            gate.hold.store(true, Ordering::SeqCst);
            let started = tokio::time::Instant::now();
            connection.return_to_pool().await;
            let waited = started.elapsed();
            assert!(waited >= SHORT_REPLIES.release - Duration::from_millis(100)
                && waited < SHORT_REPLIES.release + Duration::from_secs(2), "within the release bound: {waited:?}");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the silent connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the silent connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded release silent-peer qualification");
    }

    /// Server #1385, non-reading peer during a large write: the proxy stops
    /// reading from the client, and a payload larger than the loopback socket
    /// buffers stalls in `flush`. The send fails within the statement bound
    /// with `TimedOut` and the connection is discarded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_a_large_write_to_a_non_reading_peer_fails_within_its_bound() {
        use std::sync::atomic::Ordering;
        let db = Database::new().await;
        let peer = silent_peer_pool(&db, SHORT_REPLIES).await;
        let (pool, gate) = (&peer.0, &peer.1);
        let qualified = tokio::time::timeout(Duration::from_secs(30), async {
            let mut connection = pool.acquire().await.unwrap();
            let silent = backend_pid(&mut connection).await;
            let warm: i32 = sqlx::query_scalar("SELECT octet_length($1)")
                .bind(vec![b'x'; 1])
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(warm, 1);
            gate.hold_upstream.store(true, Ordering::SeqCst);
            let payload = vec![b'x'; 24 * 1024 * 1024];
            let started = tokio::time::Instant::now();
            let outcome = sqlx::query_scalar::<_, i32>("SELECT octet_length($1)")
                .bind(payload)
                .fetch_one(&mut *connection)
                .await;
            let waited = started.elapsed();
            assert!(
                matches!(&outcome, Err(sqlx::Error::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut && error.to_string().contains("did not accept a write")),
                "a non-reading peer fails the write flush: {outcome:?}"
            );
            assert!(
                waited >= SHORT_REPLIES.statement - Duration::from_millis(100)
                    && waited < SHORT_REPLIES.statement + Duration::from_secs(2),
                "within the statement bound: {waited:?}"
            );
            let returned = tokio::time::Instant::now();
            connection.return_to_pool().await;
            assert!(returned.elapsed() < Duration::from_secs(1), "a connection out of step is discarded at once");
            gate.release();
            let mut replacement = tokio::time::timeout(Duration::from_secs(10), pool.acquire()).await
                .expect("the stalled connection's slot returns").unwrap();
            assert_ne!(backend_pid(&mut replacement).await, silent, "the stalled connection was discarded");
        })
        .await;
        close_silent_peer_pool(peer, db).await;
        qualified.expect("bounded large-write qualification");
    }

    fn refused<T>(result: Result<T>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            Err(error) => panic!("unexpected qualification error: {error}"),
            Ok(_) => panic!("unsafe database was accepted"),
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_dead_recent_pool_connection_exposes_error_and_idle_death_reconnects() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let db = Database::new().await;
            let mut observer = db.connection().await;
            sqlx::query("CREATE TABLE pool_write_probe(id BIGINT PRIMARY KEY)")
                .execute(&mut observer)
                .await
                .unwrap();
            for idle in [Duration::ZERO, Duration::from_millis(1100)] {
                let pool = super::super::backend::test_idle_connections(PgPoolOptions::new())
                    .max_connections(1)
                    .acquire_timeout(Duration::from_secs(5))
                    .connect_with(db.options.clone())
                    .await
                    .unwrap();
                let mut connection = pool.acquire().await.unwrap();
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *connection)
                    .await
                    .unwrap();
                connection.return_to_pool().await;
                let returned = std::time::Instant::now();
                tokio::time::sleep(idle).await;
                let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
                    .bind(pid)
                    .fetch_one(&mut observer)
                    .await
                    .unwrap();
                assert!(terminated);
                tokio::time::timeout(Duration::from_millis(500), async {
                    loop {
                        let alive: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1)",
                        )
                        .bind(pid)
                        .fetch_one(&mut observer)
                        .await
                        .unwrap();
                        if !alive {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the terminated backend must actually exit");
                if idle.is_zero() {
                    assert!(returned.elapsed() < Duration::from_secs(1));
                    let mut dead = pool.acquire().await.unwrap();
                    let failed_write = sqlx::query("INSERT INTO pool_write_probe VALUES (1)")
                        .execute(&mut *dead)
                        .await;
                    assert!(failed_write.is_err(), "recent disconnects must remain visible");
                    dead.return_to_pool().await;
                    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pool_write_probe")
                        .fetch_one(&mut observer)
                        .await
                        .unwrap();
                    assert_eq!(count, 0, "a failed write must not be retried");
                }
                let mut replacement = pool.acquire().await.unwrap();
                let next: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *replacement)
                    .await
                    .unwrap();
                assert_ne!(next, pid);
                assert_eq!(pool.size(), 1);
                drop(replacement);
                pool.close().await;
            }
            observer.close().await.unwrap();
            db.remove().await;
        })
        .await
        .expect("bounded PostgreSQL pool disconnect/recovery qualification");
    }

    /// Server #1174: a runtime pool connection keeps a working set larger
    /// than SQLx's 100-entry default; no statement is parsed again.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_runtime_statement_cache_holds_the_hot_path() {
        // Simple protocol: the probe itself is neither prepared nor cached.
        const PREPARED: &str = "SELECT COUNT(*)::text || ':' || COALESCE(MAX(prepare_time)::text,'') FROM pg_prepared_statements WHERE statement LIKE 'SELECT $1::int8+%'";
        let db = Database::new().await;
        let capacity = crate::statement_cache::capacity(None, None).unwrap();
        let working_set: i64 = 180;
        assert!(working_set > 100 && working_set as usize <= capacity);
        let storage = PostgresStorage::open(db.options.clone().statement_cache_capacity(capacity)).await.unwrap();
        let pool = storage.into_pool();
        let mut connection = pool.acquire().await.unwrap();
        let mut first = None;
        for pass in 0..2 {
            for statement in 0..working_set {
                let sql = sqlx::AssertSqlSafe(format!("SELECT $1::int8+{statement}"));
                let value: i64 = sqlx::query_scalar(sql).bind(1_i64).fetch_one(&mut *connection).await.unwrap();
                assert_eq!(value, statement + 1);
            }
            let row = sqlx::Executor::fetch_one(&mut *connection, PREPARED).await.unwrap();
            let prepared: String = sqlx::Row::get(&row, 0);
            assert!(prepared.starts_with(&format!("{working_set}:")), "pass {pass}: {prepared}");
            // A statement evicted and parsed again would carry a later prepare_time.
            assert_eq!(first.get_or_insert_with(|| prepared.clone()), &prepared, "pass {pass}");
        }
        drop(connection);
        pool.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_activity_completion_snapshot_skips_readback() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_activity_completion_without_readback().await;
        store.qualify_sticky_completion_statements().await;
        store.qualify_replay_clock_statements().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_cache_single_statement_writes() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_completion_waiting_status().await;
        store.qualify_authored_run_sequences().await;
        store.qualify_transaction_run_tags().await;
        store.qualify_query_poll_cache_writes().await;
        store.qualify_workflow_poll_cache_writes().await;
        store.qualify_summary_projection_bytes().await;
        store.qualify_summary_history_pages().await;
        store.qualify_summary_fold_cache().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_carried_activity_polls() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        // Keep the large debug qualification futures off the test thread's stack.
        Box::pin(store.qualify_carried_activity_polls()).await;
        Box::pin(store.qualify_carried_workflow_polls()).await;
        Box::pin(store.qualify_workflow_completion_carriers()).await;
        Box::pin(store.qualify_malformed_workflow_poll_receipts()).await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_activity_deliveries() {
        let db = Database::new().await;
        let writer = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        let reader = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        Box::pin(writer.qualify_activity_deliveries(&reader)).await;
        reader.close().await;
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_transaction_counts() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_workflow_poll_transactions().await;
        store.qualify_first_candidate_batch().await;
        store.qualify_same_run_fence().await;
        store.qualify_claim_history_sequence().await;
        store.qualify_fenced_registration_reuse().await;
        store.qualify_poll_registration_reads().await;
        store.qualify_expired_binding_replaced_in_place().await;
        store.qualify_query_poll_transactions().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable PostgreSQL; run qualification_ explicitly"]
    async fn qualification_describe_is_coherent_and_returns_one_connection() {
        use super::super::{describe_snapshot_tests::reader_pool, store::Store};
        use std::sync::{Arc, atomic::AtomicUsize};
        let db = Database::new().await;
        let writer = Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        let checkouts = Arc::new(AtomicUsize::new(0));
        let pool = reader_pool(PgPoolOptions::new(),checkouts.clone())
            .connect_with(db.options.clone()).await.unwrap();
        let reader = Store::new(pool);
        reader.qualify_describe_snapshot(&writer,&checkouts,false).await;
        reader.close().await;
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_empty_query_poll_is_lock_free_only_when_proven() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_empty_query_poll().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_transition_queue_preserves_reads_fifo_and_timeout_admission() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_transition_queue().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL transition queue qualification");
    }

    // Server #1683: run summaries projected after the transition commits on
    // this backend: byte-identical to the inline projection, repaired after
    // a crash between commit and projection, and applied only in version
    // order, with a deliberately broken guard caught.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_async_run_summary() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_async_run_summary().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL run summary qualification");
    }

    // Server #1683: group commit on this backend: every joinable kind in
    // one group, per-member fencing, a lost group retried alone, a member
    // needing its own transition retried behind its group, and wakes and
    // replies only after COMMIT.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_group_commit() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_group_commit().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL group commit qualification");
    }

    // Server #1181 (#1079 controls) on this backend: remembered history
    // follows every write and both savepoints rewind it, and a registration
    // replaced after a v2 continuation's admission declines it.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_continuation_v2_transition_state() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_remembered_history().await;
            // Server #1683: the run snapshot's invalidation rules.
            store.qualify_run_snapshot().await;
            store.qualify_v2_staged_group().await;
            store.qualify_v2_grouped_admission().await;
            store.close().await;
            let runtime = super::super::Runtime::open_postgres(db.options.clone(), "test-token".into()).await.unwrap();
            super::super::execution::continuation_atomic_tests::qualify_registration_replaced_after_admission(&runtime).await;
            runtime.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL v2 transition-state qualification");
    }

    // Server #1683: a v2 step's statements, savepoints included, do not
    // depend on the history length on this backend either.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_v2_step_statements() {
        tokio::time::timeout(Duration::from_secs(120), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            Box::pin(store.qualify_v2_statement_counts()).await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL v2 step statement qualification");
    }

    // Server #1683: held history polls share one timed read on this backend.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_shared_history_reads() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_shared_history_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL shared history read qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_commit_handoff_and_history_allocation() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_commit_handoff().await;
            store.qualify_history_sequence_allocation().await;
            store.qualify_local_write_batches().await;
            store.qualify_authored_sequence_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL commit/sequence qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_sweep_expiry_and_batch_bounds() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_sweeps().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_candidates_keep_index_order_without_run_scans() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_postgres_candidate_ranges().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded PostgreSQL ordered candidate qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_list_status_filters_seek_the_status_index() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_list_status_filters().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_maintenance_scans_seek_open_work_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_maintenance_scan_plans().await;
        store.close().await;
        db.remove().await;
    }

    // Server #1898: the periodic service-call recovery seeks the open status,
    // not the retained query and update calls.
    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_service_call_recovery_seeks_open_calls_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_service_call_recovery_plan().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_poll_query_plan_bounds() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_query_plans().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_ready_age_origins_and_committed_poll_answers() {
        let db=Database::new().await;
        let mut store=super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_ready_age().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable postgres source suite"]
    async fn qualification_schedule_list_complete_summary_and_join_plans() {
        let db=Database::new().await;
        let store=super::super::store::Store::new(PostgresStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_schedule_list_summary().await;
        store.qualify_schedule_dispatch_summary().await;
        store.close().await;
        db.remove().await;
    }

    /// A request dropped while its transaction's `BEGIN` is in flight must not
    /// leave the pooled connection inside a transaction. With published SQLx
    /// 0.9.0 it did (vendor/sqlx-postgres/DURABLE-PATCH.md): the next borrower's
    /// probe ran inside it, native's read snapshot `BEGIN` then failed with
    /// 25001, and every later statement on that connection with 25P02.
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_a_begin_cancelled_in_flight_leaves_no_transaction_behind() {
        let db = Database::new().await;
        let pool = super::super::backend::test_idle_connections(PgPoolOptions::new())
            .max_connections(1)
            .min_connections(0)
            .connect_with(db.options.clone())
            .await
            .unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool).await.unwrap();
        // The sleep holds the BEGIN's round trip open so the cancellation lands inside it.
        let cancelled = tokio::time::timeout(Duration::from_millis(300), pool.begin_with("BEGIN; SELECT pg_sleep(2)")).await;
        assert!(cancelled.is_err(), "the begin must still be in flight when it is cancelled");
        // The queued ROLLBACK leaves once the abandoned statement has answered.
        tokio::time::sleep(Duration::from_millis(3500)).await;

        let mut observer = db.connection().await;
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM pg_stat_activity WHERE pid=$1")
            .bind(pid)
            .fetch_optional(&mut observer)
            .await
            .unwrap();
        assert_eq!(state.as_deref(), Some("idle"), "the pooled connection is still inside a transaction");

        // The scheduler's order on the same connection: a pooled probe, then a
        // read snapshot, then a pooled statement.
        let same: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&pool).await.unwrap();
        assert_eq!(same, pid);
        let mut read = pool.begin_with(<Postgres as super::super::backend::Backend>::READ_SNAPSHOT_BEGIN).await.unwrap();
        let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&mut *read).await.unwrap();
        assert_eq!(one, 1);
        read.rollback().await.unwrap();
        let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&pool).await.unwrap();
        assert_eq!(one, 1);

        observer.close().await.unwrap();
        pool.close().await;
        db.remove().await;
    }

    #[test]
    fn compiled_catalog_preserves_long_object_identities_and_int64_limits() {
        let rows = expected().unwrap();
        let identities: std::collections::BTreeSet<_> =
            rows.iter().map(|(kind, name, _)| (kind, name)).collect();
        assert_eq!(
            identities.len(),
            rows.len(),
            "catalog keys were truncated or collided"
        );
        let sequence = rows
            .iter()
            .find(|(kind, name, _)| kind == "sequence" && name == "search_attribute_definitions_id_seq")
            .unwrap();
        assert_eq!(sequence.2.0["max"].as_i64(), Some(i64::MAX));
        for name in [
            "workflow_worker_compatibility_heartbeats.workflow_worker_compatibility_heartbeats_pkey",
            "workflow_worker_compatibility_heartbeats.workflow_worker_compatibility_heartbeats_scope_unique",
        ] {
            assert!(identities.contains(&(&"constraint".to_owned(), &name.to_owned())));
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_read_snapshot_hides_later_commits_and_refuses_writes() {
        let database = Database::new().await;
        let mut writer = database.connection().await;
        sqlx::query("CREATE TABLE snapshot_probe (id BIGINT PRIMARY KEY)")
            .execute(&mut writer)
            .await
            .unwrap();
        let mut reader = database.connection().await;
        let mut read = reader
            .begin_with(<Postgres as super::super::backend::Backend>::READ_SNAPSHOT_BEGIN)
            .await
            .unwrap();
        let count = "SELECT COUNT(*) FROM snapshot_probe";
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        sqlx::query("INSERT INTO snapshot_probe VALUES (1)")
            .execute(&mut writer)
            .await
            .unwrap();
        let during: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        assert_eq!((before, during), (0, 0));
        assert!(
            sqlx::query("INSERT INTO snapshot_probe VALUES (2)")
                .execute(&mut *read)
                .await
                .is_err()
        );
        read.rollback().await.unwrap();
        let after: i64 = sqlx::query_scalar(count).fetch_one(&mut reader).await.unwrap();
        assert_eq!(after, 1);
        drop((reader, writer));
        database.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_concurrent_bootstrap_and_reopen() {
        let db = Database::new().await;
        let (a, b, c) = tokio::join!(
            PostgresStorage::open(db.options.clone()),
            PostgresStorage::open(db.options.clone()),
            PostgresStorage::open(db.options.clone())
        );
        let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
        let mut connection = db.connection().await;
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        verify(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        a.close().await;
        b.close().await;
        c.close().await;
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let reopened = PostgresStorage::open(db.options.clone()).await.unwrap();
        reopened.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_empty_check_and_existing_data_refusal() {
        let db = Database::new().await;
        assert!(PostgresStorage::check(db.options.clone()).await.is_err());
        let mut connection = db.connection().await;
        assert!(empty(&mut connection).await.unwrap());
        sqlx::raw_sql("CREATE TABLE workflow_schedules (id bigint PRIMARY KEY,payload text NOT NULL); INSERT INTO workflow_schedules VALUES (9007199254740993,'preserve acknowledged input')")
            .execute(&mut connection).await.unwrap();
        let before = catalog(&mut connection).await.unwrap();
        refused(
            PostgresStorage::open(db.options.clone()).await,
            "database_table_exists",
        );
        assert_eq!(catalog(&mut connection).await.unwrap(), before);
        let row: (i64, String) = sqlx::query_as("SELECT id,payload FROM workflow_schedules")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(
            row,
            (9007199254740993, "preserve acknowledged input".into())
        );
        connection.close().await.unwrap();
        db.remove().await;
    }

    /// Somebody's own things: monitoring, tables, views, functions, another
    /// schema, and an index, a trigger and settings on the Server's tables.
    const ADDED: &str = "CREATE EXTENSION pg_stat_statements;
        CREATE TABLE my_notes (id bigserial PRIMARY KEY,note text); INSERT INTO my_notes(note) VALUES ('mine');
        CREATE VIEW my_view AS SELECT note FROM my_notes;
        CREATE FUNCTION my_function() RETURNS integer LANGUAGE sql AS 'SELECT 1';
        CREATE SCHEMA reports; CREATE TABLE reports.workflow_runs (id bigint)";
    const ADDED_TO_TABLES: &str = "CREATE INDEX my_index ON workflow_runs (created_at);
        CREATE TRIGGER my_trigger BEFORE UPDATE ON workflow_tasks FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
        ALTER TABLE workflow_tasks SET (autovacuum_vacuum_scale_factor=0.01)";

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_what_somebody_added_does_not_stop_a_start() {
        for previous in [false, true] {
            let db = Database::new().await;
            let mut connection = if previous { previous_database(&db).await } else { db.connection().await };
            sqlx::raw_sql(ADDED).execute(&mut connection).await.unwrap();
            if previous {
                sqlx::raw_sql(ADDED_TO_TABLES).execute(&mut connection).await.unwrap();
            }
            // The first start, or the upgrade.
            PostgresStorage::open(db.options.clone()).await.unwrap().close().await;
            if !previous {
                sqlx::raw_sql(ADDED_TO_TABLES).execute(&mut connection).await.unwrap();
            }
            PostgresStorage::open(db.options.clone()).await.unwrap().close().await;
            PostgresStorage::check(db.options.clone()).await.unwrap();
            sqlx::raw_sql("DROP EXTENSION pg_stat_statements; CREATE EXTENSION pg_stat_statements SCHEMA reports")
                .execute(&mut connection).await.unwrap();
            PostgresStorage::open(db.options.clone()).await.unwrap().close().await;
            let kept: (String, bool) = sqlx::query_as("SELECT note,to_regclass('public.my_index') IS NOT NULL FROM my_view")
                .fetch_one(&mut connection).await.unwrap();
            assert_eq!(kept, ("mine".to_owned(), true));
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_typed_values_and_read_only_role() {
        let db = Database::new().await;
        let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
        let timestamp = chrono::NaiveDateTime::parse_from_str(
            "2026-10-09 12:34:56.123456",
            "%Y-%m-%d %H:%M:%S%.f",
        )
        .unwrap();
        let payload = serde_json::json!({"int64":9007199254740993_i64,"unicode":"雪 🦀","null":null,"nested":[true,{"text":"value"}]});
        sqlx::query("INSERT INTO workflow_instances(id,workflow_type,workflow_class,started_at,memo) VALUES ('typed-sentinel','echo','echo',$1,$2)")
            .bind(timestamp).bind(Json(&payload)).execute(&storage.pool).await.unwrap();
        storage.close().await;
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let mut connection = db.connection().await;
        let row: (chrono::NaiveDateTime, Json<Value>) = sqlx::query_as(
            "SELECT started_at,memo FROM workflow_instances WHERE id='typed-sentinel'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(row, (timestamp, Json(payload)));

        let role = format!(
            "dw_readonly_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        // A fresh password for every run, from the operating system's secure
        // source (Server #779). It is hex, so it cannot leave the quoted
        // literal below, and the connection that sends it logs no statements.
        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let password: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(password.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let mut admin = PgConnection::connect_with(&db.options.clone().disable_statement_logging())
            .await
            .unwrap();
        // Names are generated solely from the fixed prefix and ULID alphabet.
        let grant = sqlx::AssertSqlSafe(format!(
            "CREATE ROLE {role} LOGIN PASSWORD '{password}'; GRANT USAGE ON SCHEMA public TO {role}; GRANT SELECT ON ALL TABLES IN SCHEMA public TO {role}"
        ));
        sqlx::raw_sql(grant.into_sql_str())
            .execute(&mut admin)
            .await
            .unwrap();
        let reader = db.options.clone().username(&role).password(&password);
        // The role's removal is attempted whether or not the checks pass.
        let checked = std::panic::AssertUnwindSafe(async {
            PostgresStorage::check(reader.clone()).await.unwrap();
            let mut read_connection = PgConnection::connect_with(&reader).await.unwrap();
            assert!(
                sqlx::query("DELETE FROM workflow_instances")
                    .execute(&mut read_connection)
                    .await
                    .is_err()
            );
            read_connection.close().await.unwrap();
        })
        .catch_unwind()
        .await;
        let cleanup = sqlx::AssertSqlSafe(format!(
            "REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}; REVOKE ALL ON SCHEMA public FROM {role}; DROP ROLE {role}"
        ));
        let dropped = sqlx::raw_sql(cleanup.into_sql_str())
            .execute(&mut admin)
            .await
            .is_ok();
        let admin_closed = admin.close().await.is_ok();
        let closed = connection.close().await.is_ok() && admin_closed;
        let removed = std::panic::AssertUnwindSafe(db.remove())
            .catch_unwind()
            .await
            .is_ok();
        // Every cleanup step has run. A failed one is reported before a failed
        // check, without its error text, so the check cannot hide it.
        assert!(
            dropped && closed && removed,
            "cleanup failed (role dropped {dropped}, connections closed {closed}, database removed {removed}); checks passed {}",
            checked.is_ok()
        );
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_corrupt_history_and_catalog_are_refused_without_writes() {
        for (mutation, reason) in [
            (
                "UPDATE dw_server_schema SET version=99",
                "native_schema_newer_than_binary",
            ),
            (
                "UPDATE dw_server_schema SET version=2",
                "native_schema_too_old",
            ),
            ("DELETE FROM dw_server_schema", "unsupported_rust_schema"),
            (
                "ALTER TABLE dw_query_cache DROP COLUMN expiration",
                "native_schema_catalog_mismatch",
            ),
            (
                "INSERT INTO dw_server_schema VALUES ('rust-development',2)",
                "unsupported_rust_schema",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum=decode('00','hex')",
                "native_migration_history_mismatch",
            ),
            (
                "UPDATE _sqlx_migrations SET success=false",
                "native_migration_history_mismatch",
            ),
            (
                "INSERT INTO _sqlx_migrations SELECT 99,description,installed_on,success,checksum,execution_time FROM _sqlx_migrations",
                "native_migration_history_mismatch",
            ),
            (
                "ALTER TABLE workflow_instances DROP COLUMN memo",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_runs ALTER COLUMN started_at TYPE timestamp(3)",
                "native_schema_catalog_mismatch",
            ),
            (
                "DROP INDEX dw_workflow_tasks_poll",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_memos ALTER CONSTRAINT workflow_memos_workflow_run_id_foreign DEFERRABLE",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER SEQUENCE search_attribute_definitions_id_seq INCREMENT BY 2",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_runs ADD COLUMN unexpected text NOT NULL",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_runs ADD CONSTRAINT unexpected CHECK (id <> '')",
                "native_schema_catalog_mismatch",
            ),
            (
                "DROP TABLE runtime_external_payload_backup_hold CASCADE",
                "native_schema_catalog_mismatch",
            ),
        ] {
            let db = Database::new().await;
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            let mut connection = db.connection().await;
            sqlx::raw_sql(mutation)
                .execute(&mut connection)
                .await
                .unwrap();
            let before = catalog(&mut connection).await.unwrap();
            let history: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut connection)
            .await
            .unwrap();
            refused(PostgresStorage::open(db.options.clone()).await, reason);
            assert_eq!(
                catalog(&mut connection).await.unwrap(),
                before,
                "{mutation}"
            );
            let after: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut connection)
            .await
            .unwrap();
            assert_eq!(
                after, history,
                "refusal rewrote migration history: {mutation}"
            );
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "only invoked as a real subprocess by the interruption qualification"]
    async fn bootstrap_child() {
        let url = std::env::var("DW_SCHEMA_TEST_DATABASE").unwrap();
        let phase = std::env::var("DW_SCHEMA_TEST_PHASE").unwrap();
        let mut connection =
            PgConnection::connect_with(&options(PgConnectOptions::from_str(&url).unwrap()))
                .await
                .unwrap();
        let mut tx = connection.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(4924501473315676162)")
            .execute(&mut *tx)
            .await
            .unwrap();
        if phase == "ledger" {
            tx.ensure_migrations_table("_sqlx_migrations")
                .await
                .unwrap();
        } else {
            migrator().run(&mut *tx).await.unwrap();
            verify(&mut tx).await.unwrap();
        }
        // An actual server acknowledgement at a still-uncommitted boundary.
        // The parent waits for the receipt to exist, so it must appear with
        // its contents: write beside it and rename into place.
        let receipt = std::env::var("DW_SCHEMA_TEST_RECEIPT").unwrap();
        std::fs::write(format!("{receipt}.partial"), &phase).unwrap();
        std::fs::rename(format!("{receipt}.partial"), &receipt).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_real_kill_rolls_back_bootstrap_and_releases_lock() {
        use std::os::unix::process::ExitStatusExt;
        for phase in ["ledger", "before-commit"] {
            let db = Database::new().await;
            let directory = tempfile::tempdir().unwrap();
            let receipt = directory.path().join("boundary");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::postgres::tests::bootstrap_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DW_SCHEMA_TEST_DATABASE", &db.url)
                .env("DW_SCHEMA_TEST_PHASE", phase)
                .env("DW_SCHEMA_TEST_RECEIPT", &receipt)
                .spawn()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while !receipt.exists() && tokio::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("child exited before {phase}: {status}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if !receipt.exists() {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("child did not reach {phase}");
            }
            assert_eq!(std::fs::read_to_string(receipt).unwrap(), phase);
            child.kill().unwrap();
            assert_eq!(child.wait().unwrap().signal(), Some(9));
            let mut connection = db.connection().await;
            assert!(
                empty(&mut connection).await.unwrap(),
                "partial DDL survived {phase}"
            );
            connection.close().await.unwrap();
            let storage = PostgresStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            PostgresStorage::check(db.options.clone()).await.unwrap();
            db.remove().await;
        }
    }

    /// A database that says it's of the previous schema, with one of its
    /// indexes. `scripts/ci/schema_upgrade.py` upgrades one of a released image.
    async fn previous_database(db: &Database) -> PgConnection {
        PostgresStorage::open(db.options.clone()).await.unwrap().close().await;
        let mut connection = db.connection().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("
            CREATE TABLE public.jobs (id bigserial PRIMARY KEY);
            CREATE INDEX workflow_history_events_workflow_run_id_index ON public.workflow_history_events (workflow_run_id);
            INSERT INTO workflow_namespaces(name,description) VALUES ('kept','from before');
            INSERT INTO dw_query_cache(key,value,expiration) VALUES ('kept','',9999999999),('dw-native-offer-key:a','',9999999999),('dw-native-offer-receipt:a','',9999999999);
            UPDATE dw_server_schema SET version={version};
            UPDATE _sqlx_migrations SET version={version},checksum=decode('{}','hex')",
            PREVIOUS.checksum, version=PREVIOUS.version)))
            .execute(&mut connection).await.unwrap();
        connection
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_schema_upgrade_moves_the_previous_schema_in_one_transaction() {
        let db = Database::new().await;
        let mut connection = previous_database(&db).await;
        refused(PostgresStorage::open_existing(db.options.clone(), false).await, "native_schema_upgrade_required");
        // Three Servers start at once: one upgrades, the others wait.
        let open = || PostgresStorage::open(db.options.clone());
        let (one, two, three) = tokio::join!(open(), open(), open());
        for storage in [one, two, three] {
            storage.unwrap().close().await;
        }
        PostgresStorage::check(db.options.clone()).await.unwrap();
        let kept: Vec<String> = sqlx::query_scalar("SELECT description FROM workflow_namespaces WHERE name='kept'").fetch_all(&mut connection).await.unwrap();
        assert_eq!(kept, ["from before"]);
        let cached: Vec<String> = sqlx::query_scalar("SELECT key FROM dw_query_cache").fetch_all(&mut connection).await.unwrap();
        assert_eq!(cached, ["kept"]);
        assert_eq!(PostgresStorage::upgrade(db.options.clone()).await.unwrap(), VERSION, "a second run only checks");
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_schema_upgrade_refuses_without_writing_what_it_cannot_recognise() {
        for (mutation, reason) in [
            ("ALTER TABLE workflow_namespaces ADD COLUMN unexpected text", "native_schema_catalog_mismatch"),
            ("UPDATE _sqlx_migrations SET checksum=decode('00','hex')", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET version=31", "native_schema_too_old"),
            ("UPDATE dw_server_schema SET version=99", "native_schema_newer_than_binary"),
            ("UPDATE dw_server_schema SET engine='rust-takeover:php-2.11.8',version=8", "native_schema_too_old"),
            ("DROP TABLE dw_server_schema", "native_schema_too_old"),
        ] {
            let db = Database::new().await;
            let mut connection = previous_database(&db).await;
            sqlx::raw_sql(mutation).execute(&mut connection).await.unwrap();
            let before = catalog(&mut connection).await.unwrap();
            let markers = "SELECT version FROM _sqlx_migrations";
            let version: i64 = sqlx::query_scalar(markers).fetch_one(&mut connection).await.unwrap();
            match PostgresStorage::upgrade(db.options.clone()).await {
                Err(super::super::RuntimeError::Refused { reason: found, .. }) => assert_eq!(found, reason, "{mutation}"),
                result => panic!("{mutation}: {result:?}"),
            }
            assert_eq!(catalog(&mut connection).await.unwrap(), before, "{mutation}");
            assert_eq!(sqlx::query_scalar::<_, i64>(markers).fetch_one(&mut connection).await.unwrap(), version);
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL; run the qualification_ tests explicitly"]
    async fn qualification_schedule_pass_lock_serializes_and_releases_on_disconnect() {
        let db = Database::new().await;
        let pool_a = PostgresStorage::open(db.options.clone()).await.unwrap().into_pool();
        let pool_b = PostgresStorage::open(db.options.clone()).await.unwrap().into_pool();
        super::super::backend::assert_schedule_pass_lock_serializes(pool_a.clone(), pool_b.clone()).await;
        let store = super::super::store::Store::new(pool_b).with_maintenance_pool();
        assert!(!store.for_maintenance().fire_due_schedules_batch().await.unwrap());
        store.close().await;
        pool_a.close().await;
        db.remove().await;
    }
}
