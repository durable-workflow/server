//! The SQLite schema: one complete file for a new database and one step from
//! the schema before it.
use axum::http::StatusCode;
use sqlx::{
    Connection, SqlSafeStr, SqliteConnection,
    migrate::{Migration, MigrationType, Migrator},
    sqlite::SqliteConnectOptions,
};
use std::sync::OnceLock;
use tokio::sync::OnceCell;

use super::{Result, refuse, schema_upgrade::{Catalog, Marker, Part, Previous, VERSION}};

/// The schema of Server 3.76.0.
pub(super) const PREVIOUS: Previous = Previous {
    version: 34,
    checksum: "6073232dbe2ff831c53ddccc287c05d916baf792c5ec68988ef3cb11c7d13d7d68e7e83414bc35aadd54329aeb8eaa90",
};
const STEP: &str = include_str!("../../migrations/sqlite/0035_from_3.76.sql");

fn migrator() -> &'static Migrator {
    static MIGRATOR: OnceLock<Migrator> = OnceLock::new();
    MIGRATOR.get_or_init(|| Migrator::with_migrations(vec![Migration::new(
        VERSION, "complete schema".into(), MigrationType::Simple,
        include_str!("../../migrations/sqlite/schema.sql").into_sql_str(), false,
    )]))
}

fn migration() -> &'static Migration {
    migrator().iter().next().expect("one SQLite migration")
}

async fn marker(connection: &mut SqliteConnection) -> Result<Marker> {
    let markers: Vec<(String, i64)> = sqlx::query_as("SELECT engine,version FROM dw_server_schema")
        .fetch_all(&mut *connection).await?;
    Marker::of(&markers, &PREVIOUS)
}

async fn applied(connection: &mut SqliteConnection) -> Result<Vec<(i64, bool, Vec<u8>)>> {
    Ok(sqlx::query_as("SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version")
        .fetch_all(connection).await?)
}

/// Whether the database has the schema before this one. It's only read.
/// Anything but that schema or this one is refused.
pub(super) async fn is_previous(connection: &mut SqliteConnection) -> Result<bool> {
    match marker(connection).await? {
        Marker::Current => verify(connection).await.map(|()| false),
        Marker::Previous => PREVIOUS.recorded(&applied(connection).await?).map(|()| true),
    }
}

/// Moves the database to this schema. The caller holds `BEGIN IMMEDIATE`, so
/// everything commits together or not at all. Returns the version found.
pub(super) async fn upgrade(connection: &mut SqliteConnection) -> Result<i64> {
    if !is_previous(connection).await? {
        return Ok(VERSION);
    }
    sqlx::raw_sql(STEP).execute(&mut *connection).await?;
    let migration = migration();
    sqlx::query("UPDATE _sqlx_migrations SET version=$1,description=$2,checksum=$3")
        .bind(migration.version).bind(migration.description.as_ref()).bind(migration.checksum.as_ref())
        .execute(&mut *connection).await?;
    verify(connection).await?;
    Ok(PREVIOUS.version)
}

/// Type, name and SQL text.
type Object = (String, String, String);
static EXPECTED: OnceCell<Vec<Object>> = OnceCell::const_new();

async fn objects(connection: &mut SqliteConnection) -> Result<Vec<Object>> {
    Ok(sqlx::query_as("SELECT type,name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*'")
        .fetch_all(connection).await?)
}

/// What this Server creates.
async fn expected() -> Result<&'static [Object]> {
    Ok(EXPECTED
        .get_or_try_init(|| async {
            // SQLite itself interprets the frozen DDL; do not invent a SQL parser.
            // This isolated in-memory catalog is built once per process on SQLx's
            // connection worker, away from the Tokio request executor.
            let mut reference =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().in_memory(true))
                    .await?;
            migrator().run(&mut reference).await?;
            let rows = objects(&mut reference).await?;
            reference.close().await?;
            Ok::<_, super::RuntimeError>(rows)
        })
        .await?)
}

/// The names in the database that this Server needs for itself.
pub(super) async fn taken(connection: &mut SqliteConnection) -> Result<Vec<String>> {
    let expected = expected().await?;
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_schema").fetch_all(connection).await?;
    Ok(names.into_iter().filter(|name| expected.iter().any(|(_, own, _)| own == name)).collect())
}

/// The text of a table has its columns and constraints, so everything else
/// that is there in addition is somebody's own.
fn catalog(objects: &[Object]) -> Catalog {
    objects.iter().map(|(kind, name, sql)| Part {
        name: format!("{kind} {name}"),
        definition: sql.clone(),
        closed: false,
    }).collect()
}

async fn verify_catalog(connection: &mut SqliteConnection) -> Result<()> {
    super::schema_upgrade::compare(&catalog(expected().await?), &catalog(&objects(connection).await?))
}

pub(super) async fn verify_history(connection: &mut SqliteConnection) -> Result<()> {
    marker(connection).await?.current()?;
    super::schema_upgrade::recorded(&applied(connection).await?, migration())
}

pub(super) async fn verify(connection: &mut SqliteConnection) -> Result<()> {
    verify_history(connection).await?;
    verify_catalog(connection).await
}

pub(super) async fn bootstrap(connection: &mut SqliteConnection) -> Result<()> {
    // The caller holds BEGIN IMMEDIATE. SQLx's schema and migration ledger
    // are committed with the ownership marker in that one outer transaction.
    // A killed initial bootstrap leaves an empty database, not PHP-shaped
    // tables without ownership or a partially acknowledged migration.
    migrator().run(connection).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// server#1486: SQLite already stores the start API's full range, so a
    /// current database keeps an above-2038 deadline through schema-upgrade.
    #[tokio::test]
    async fn current_sqlite_keeps_wide_workflow_deadlines_through_schema_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("deadline-current.sqlite");
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_type,workflow_class,status,run_timeout_seconds,run_deadline_at) VALUES ('old-deadline','old-instance',1,'echo','echo','pending',3153600000,'2126-01-01 00:00:00')")
            .execute(&pool).await.unwrap();
        pool.close().await;
        let report = super::super::schema_upgrade::upgrade_sqlite(path.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "current");
        let pool = super::super::sqlite::open(path.to_str().unwrap()).await.unwrap();
        let value: (i64, String) = sqlx::query_as("SELECT run_timeout_seconds,run_deadline_at FROM workflow_runs WHERE id='old-deadline'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(value, (3_153_600_000, "2126-01-01 00:00:00".into()));
        pool.close().await;
    }

    use super::*;
    use sqlx::{migrate::Migrate, sqlite::SqliteJournalMode};
    use std::{path::Path, process::Command, time::Duration};

    #[tokio::test]
    #[ignore = "subprocess used by interrupted_bootstrap_leaves_no_partial_schema"]
    async fn bootstrap_child() {
        let path = std::env::var("DW_SCHEMA_TEST_DATABASE").unwrap();
        let phase = std::env::var("DW_SCHEMA_TEST_PHASE").unwrap();
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .pragma("cache_size", "-64"),
        )
        .await
        .unwrap();
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
        if phase == "ledger" {
            tx.ensure_migrations_table("_sqlx_migrations")
                .await
                .unwrap();
        } else {
            bootstrap(&mut tx).await.unwrap();
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM _sqlx_migrations WHERE version=$1 AND success=1",
            )
            .bind(VERSION)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            assert_eq!(rows, 1);
            verify(&mut tx).await.unwrap();
        }
        // This receipt acknowledges an actual SQLite boundary inside the
        // still-open outer transaction. The parent sends a real SIGKILL.
        // The parent waits for the receipt to exist, so it must appear with
        // its contents: write beside it and rename into place.
        std::fs::write(format!("{path}.boundary.partial"), &phase).unwrap();
        std::fs::rename(format!("{path}.boundary.partial"), format!("{path}.boundary")).unwrap();
        loop {
            std::thread::park();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_bootstrap_leaves_no_partial_schema() {
        for phase in ["ledger", "before-commit"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let receipt = path.with_extension("sqlite.boundary");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::schema::tests::bootstrap_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DW_SCHEMA_TEST_DATABASE", &path)
                .env("DW_SCHEMA_TEST_PHASE", phase)
                .spawn()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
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
            assert_eq!(std::fs::read_to_string(&receipt).unwrap(), phase);
            if phase == "before-commit" {
                assert!(
                    std::fs::metadata(path.with_extension("sqlite-wal"))
                        .unwrap()
                        .len()
                        > 32,
                    "dirty DDL pages must actually spill to WAL before the kill"
                );
            }
            child.kill().unwrap();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(child.wait().unwrap().signal(), Some(9));
            let mut read_only = SqliteConnection::connect_with(
                &SqliteConnectOptions::new().filename(&path).read_only(true),
            )
            .await
            .unwrap();
            let visible: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'")
                .fetch_one(&mut read_only).await.unwrap();
            assert_eq!(visible, 0, "partial schema survived {phase}");
            read_only.close().await.unwrap();
            let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .unwrap();
            let mut connection = runtime.sqlite_pool().acquire().await.unwrap();
            verify(&mut connection).await.unwrap();
            let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(integrity, "ok");
            drop(connection);
            runtime.close().await;
        }
    }

    #[tokio::test]
    async fn concurrent_fresh_nodes_share_one_complete_migration() {
        // Exercise fresh-file journal setup repeatedly; a single successful
        // group does not expose the observed startup BUSY race reliably.
        for _ in 0..16 {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let path = path.to_str().unwrap();
            let (a, b, c) = tokio::join!(
                super::super::Runtime::open(path, "test-token".into()),
                super::super::Runtime::open(path, "test-token".into()),
                super::super::Runtime::open(path, "test-token".into()),
            );
            for result in [a, b, c] {
                let runtime = result.unwrap();
                assert!(runtime.schema_ready().await);
                let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
                    .fetch_one(runtime.sqlite_pool())
                    .await
                    .unwrap();
                assert_eq!(rows, 1);
                runtime.close().await;
            }
        }
    }

    async fn assert_read_only_refusal(path: &Path) {
        let before = std::fs::read(path).unwrap();
        assert!(
            super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(!path.with_extension("sqlite-wal").exists());
        assert!(!path.with_extension("sqlite-shm").exists());
    }

    /// Somebody's own index, table, view and trigger.
    const ADDED: &str = "CREATE TABLE my_notes (id INTEGER PRIMARY KEY,note TEXT); INSERT INTO my_notes(note) VALUES ('mine');
        CREATE VIEW my_view AS SELECT note FROM my_notes";
    const ADDED_TO_TABLES: &str = "CREATE INDEX my_index ON workflow_runs (created_at);
        CREATE TRIGGER my_trigger AFTER INSERT ON workflow_runs BEGIN INSERT INTO my_notes(note) VALUES (NEW.id); END";

    #[tokio::test]
    async fn what_somebody_added_does_not_stop_a_start() {
        for previous in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let start = || async { super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap().close().await };
            if previous {
                previous_database(&path, SqliteJournalMode::Wal).await;
            } else {
                std::fs::File::create(&path).unwrap();
            }
            raw(&path, ADDED).await;
            if previous {
                raw(&path, ADDED_TO_TABLES).await;
            }
            // The first start, or the upgrade.
            start().await;
            if !previous {
                raw(&path, ADDED_TO_TABLES).await;
            }
            start().await;
            let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path)).await.unwrap();
            let kept: Vec<String> = sqlx::query_scalar("SELECT note FROM my_view UNION ALL SELECT name FROM sqlite_schema WHERE name LIKE 'my_%r' OR name='my_index'")
                .fetch_all(&mut connection).await.unwrap();
            assert_eq!(kept, ["mine", "my_index", "my_trigger"]);
            connection.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_name_that_the_server_needs_is_refused_before_any_change() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("runtime.sqlite");
        std::fs::File::create(&path).unwrap();
        raw(&path, "CREATE TABLE workflow_schedules(id TEXT); INSERT INTO workflow_schedules VALUES ('preserve-this')").await;
        assert_read_only_refusal(&path).await;
    }

    #[tokio::test]
    async fn old_development_schema_is_refused_without_conversion() {
        for version in [1, 2, 3] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
            sqlx::raw_sql("CREATE TABLE dw_server_schema(engine TEXT,version INTEGER); CREATE TABLE acknowledged(id TEXT PRIMARY KEY); INSERT INTO acknowledged VALUES ('keep-this');")
            .execute(&mut connection).await.unwrap();
            sqlx::query("INSERT INTO dw_server_schema VALUES ('rust-development',$1)")
                .bind(version)
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            assert_read_only_refusal(&path).await;
        }
    }


    #[tokio::test]
    async fn php_wal_refusal_preserves_database_and_committed_frames() {
        for keep_writer in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("php.sqlite");
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap();
            sqlx::raw_sql("CREATE TABLE workflow_schedules(id TEXT PRIMARY KEY,status TEXT); INSERT INTO workflow_schedules VALUES ('original-id','pending');")
                .execute(&mut connection).await.unwrap();
            let mut writer = Some(connection);
            if !keep_writer {
                writer.take().unwrap().close().await.unwrap();
            }
            let database_before = std::fs::read(&path).unwrap();
            let wal_path = path.with_extension("sqlite-wal");
            let wal_before = std::fs::read(&wal_path).unwrap_or_default();
            assert_eq!(!wal_before.is_empty(), keep_writer);
            let refused =
                super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await;
            assert!(matches!(
                refused,
                Err(super::super::RuntimeError::Refused {
                    reason: "database_table_exists",
                    ..
                })
            ));
            assert_eq!(std::fs::read(&path).unwrap(), database_before);
            assert_eq!(
                std::fs::read(&wal_path).unwrap_or_default(),
                wal_before,
                "only an absent/zero-byte temporary WAL is equivalent"
            );
            if let Some(writer) = writer {
                writer.close().await.unwrap();
            }
            let mut ordinary =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                    .await
                    .unwrap();
            let row: (String, String) = sqlx::query_as("SELECT id,status FROM workflow_schedules")
                .fetch_one(&mut ordinary)
                .await
                .unwrap();
            assert_eq!(row, ("original-id".to_owned(), "pending".to_owned()));
            ordinary.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn altered_catalog_or_migration_history_cannot_enable_writes() {
        for mutation in [
            "UPDATE _sqlx_migrations SET checksum=X'00'",
            "UPDATE _sqlx_migrations SET success=0",
            "UPDATE _sqlx_migrations SET version=99",
            "DELETE FROM _sqlx_migrations",
            "DROP TABLE runtime_external_payload_backup_hold",
            "DROP INDEX workflow_runs_workflow_instance_id_run_number_unique",
            "ALTER TABLE workflow_runs ADD COLUMN unexpected TEXT",
            "UPDATE dw_server_schema SET version=99",
            "ALTER TABLE _sqlx_migrations ADD COLUMN unexpected TEXT",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("runtime.sqlite");
            let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into())
                .await
                .unwrap();
            runtime.close().await;
            let mut connection = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&path)
                    .journal_mode(SqliteJournalMode::Delete),
            )
            .await
            .unwrap();
            sqlx::raw_sql(mutation)
                .execute(&mut connection)
                .await
                .unwrap();
            connection.close().await.unwrap();
            assert_read_only_refusal(&path).await;
        }
    }

    /// A database that is marked and recorded as the schema before this one.
    /// It lacks what the step removes. `scripts/ci/schema_upgrade.py` upgrades
    /// the database of a released image.
    async fn previous_database(path: &Path, mode: SqliteJournalMode) {
        let mut connection = SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(path).create_if_missing(true).journal_mode(mode),
        ).await.unwrap();
        bootstrap(&mut connection).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("INSERT INTO workflow_namespaces(name,description) VALUES ('kept','from before');
            INSERT INTO dw_query_cache(\"key\",value,expiration) VALUES ('kept','',9999999999),('dw-native-offer-key:a','',9999999999),('dw-native-offer-receipt:a','',9999999999);
            CREATE TABLE jobs (id INTEGER PRIMARY KEY);
            UPDATE dw_server_schema SET version={version};
            UPDATE _sqlx_migrations SET version={version},checksum=X'{}';",
            PREVIOUS.checksum, version=PREVIOUS.version)))
            .execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    }

    /// What the step keeps: a namespace and, in the cache, all but the records of offered tasks.
    const KEPT: &str = "SELECT description FROM workflow_namespaces WHERE name='kept' UNION ALL SELECT \"key\" FROM dw_query_cache";

    async fn reason<T>(result: Result<T>) -> &'static str {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => reason,
            Err(error) => panic!("unexpected error {error}"),
            Ok(_) => panic!("refusal expected"),
        }
    }

    /// Rows that the PHP Server wrote and 3.75.1 took over stay readable.
    #[tokio::test]
    async fn rows_of_the_php_server_are_served() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("rows.sqlite");
        let runtime = super::super::Runtime::open(path.to_str().unwrap(), "test-token".into()).await.unwrap();
        for sql in super::super::runtime_credentials::PHP_CREDENTIAL_ROWS.into_iter().chain(super::super::service_endpoints::PHP_CATALOG_ROWS) {
            sqlx::query(sql).execute(runtime.sqlite_pool()).await.unwrap();
        }
        super::super::runtime_credentials::assert_php_credentials_served(&runtime).await;
        super::super::service_endpoints::assert_php_catalog_served(&runtime).await;
        runtime.close().await;
    }

    /// Each index costs time with every write, and the planner can choose the
    /// shorter one, which reads far more rows (Server #2167).
    #[tokio::test]
    async fn no_index_has_only_the_first_columns_of_another() {
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().in_memory(true)).await.unwrap();
        bootstrap(&mut connection).await.unwrap();
        let indexes: Vec<(String, String, bool, bool, String)> = sqlx::query_as(
            "SELECT t.name,l.name,l.\"unique\",l.partial,(SELECT group_concat(COALESCE(name,'?'),',') FROM (SELECT name FROM pragma_index_info(l.name) ORDER BY seqno)) \
             FROM sqlite_schema t JOIN pragma_index_list(t.name) l WHERE t.type='table'",
        ).fetch_all(&mut connection).await.unwrap();
        assert!(indexes.len() > 200, "{}", indexes.len());
        for (table, index, unique, partial, columns) in &indexes {
            if *unique || *partial {
                continue;
            }
            for (other_table, other, _, partial, longer) in &indexes {
                assert!(
                    table != other_table || index == other || *partial || !format!("{longer},").starts_with(&format!("{columns},")),
                    "{table}: {other} ({longer}) does everything that {index} ({columns}) does"
                );
            }
        }
        connection.close().await.unwrap();
    }

    /// Three Servers start at once on the schema before this one: one upgrades
    /// it, the others wait.
    #[tokio::test]
    async fn a_start_upgrades_the_previous_schema() {
        for mode in [SqliteJournalMode::Wal, SqliteJournalMode::Delete] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("previous.sqlite");
            previous_database(&path, mode).await;
            let open = || super::super::Runtime::open(path.to_str().unwrap(), "test-token".into());
            let (one, two, three) = tokio::join!(open(), open(), open());
            for runtime in [one, two, three] {
                let runtime = runtime.unwrap();
                assert_eq!(sqlx::query_scalar::<_, String>(KEPT).fetch_all(runtime.sqlite_pool()).await.unwrap(), ["from before", "kept"]);
                runtime.close().await;
            }
        }
    }

    async fn raw(path: &Path, sql: &'static str) {
        let mut connection =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path))
                .await
                .unwrap();
        sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    }

    #[tokio::test]
    async fn schema_upgrade_refuses_without_writing_what_it_cannot_recognise() {
        let directory = tempfile::tempdir().unwrap();
        for (mutation, expected) in [
            // The result wouldn't be this schema.
            ("ALTER TABLE workflow_namespaces ADD COLUMN unexpected TEXT", "native_schema_catalog_mismatch"),
            ("UPDATE _sqlx_migrations SET checksum=X'00'", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET version=99", "native_schema_newer_than_binary"),
            ("UPDATE dw_server_schema SET version=29", "native_schema_too_old"),
            ("UPDATE dw_server_schema SET engine='php'", "unsupported_rust_schema"),
        ] {
            let path = directory.path().join(format!("refused-{}.sqlite", ulid::Ulid::new()));
            previous_database(&path, SqliteJournalMode::Wal).await;
            raw(&path, mutation).await;
            let database = path.to_str().unwrap();
            assert_eq!(
                reason(super::super::schema_upgrade::upgrade_sqlite(database).await).await,
                expected,
                "{mutation}"
            );
            let mut connection =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path).read_only(true))
                    .await
                    .unwrap();
            let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
                .fetch_all(&mut connection)
                .await
                .unwrap();
            assert_eq!(versions, [PREVIOUS.version], "nothing changed after {mutation}");
            connection.close().await.unwrap();
        }
        let missing = directory.path().join("missing.sqlite");
        assert_eq!(
            reason(super::super::schema_upgrade::upgrade_sqlite(missing.to_str().unwrap()).await).await,
            "native_schema_not_initialized"
        );
        assert!(!missing.exists());
    }

    /// The journal mode and the exact bytes of a closed database file.
    async fn journal_and_bytes(path: &Path) -> (String, Vec<u8>) {
        let mut connection =
            SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(path).read_only(true))
                .await
                .unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut connection).await.unwrap();
        connection.close().await.unwrap();
        (mode, std::fs::read(path).unwrap())
    }

    #[tokio::test]
    async fn schema_upgrade_leaves_a_refused_or_current_database_as_it_was() {
        let directory = tempfile::tempdir().unwrap();
        // A refused database, in rollback-journal mode, keeps its mode and bytes.
        let refused = directory.path().join("refused.sqlite");
        previous_database(&refused, SqliteJournalMode::Delete).await;
        raw(&refused, "UPDATE dw_server_schema SET engine='php'").await;
        let before = journal_and_bytes(&refused).await;
        assert_eq!(before.0, "delete");
        assert_eq!(
            reason(super::super::schema_upgrade::upgrade_sqlite(refused.to_str().unwrap()).await).await,
            "unsupported_rust_schema"
        );
        assert_eq!(journal_and_bytes(&refused).await, before, "a refusal changes nothing");
        assert!(!directory.path().join("refused.sqlite-wal").exists());

        // A current database restored in rollback-journal mode is only verified.
        let current = directory.path().join("current.sqlite");
        super::super::sqlite::open(current.to_str().unwrap()).await.unwrap().close().await;
        raw(&current, "PRAGMA journal_mode=DELETE").await;
        let before = journal_and_bytes(&current).await;
        assert_eq!(before.0, "delete");
        let report = super::super::schema_upgrade::upgrade_sqlite(current.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "current");
        assert_eq!(journal_and_bytes(&current).await, before, "a current database is only read");

        // An upgrade keeps the file's journal mode.
        let upgraded = directory.path().join("upgraded.sqlite");
        previous_database(&upgraded, SqliteJournalMode::Delete).await;
        let report = super::super::schema_upgrade::upgrade_sqlite(upgraded.to_str().unwrap()).await.unwrap();
        assert_eq!(report["status"], "upgraded");
        assert_eq!(journal_and_bytes(&upgraded).await.0, "delete");
        let mut connection = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&upgraded)).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, String>(KEPT).fetch_all(&mut connection).await.unwrap(), ["from before", "kept"]);
        connection.close().await.unwrap();
    }
}
