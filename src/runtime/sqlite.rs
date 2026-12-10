//! SQLite ownership preflight and atomic native bootstrap.
use super::{Result, refuse, schema};
use axum::http::StatusCode;
use sqlx::{
    Connection, SqliteConnection, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use std::{path::Path, time::Duration};

pub(super) async fn open(database: &str) -> Result<SqlitePool> {
    // WAL setup and read-only inspection can race another node's startup.
    // SQLite can report BUSY immediately even with a busy handler. Retry
    // only startup BUSY, at most twice; every attempt repeats ownership
    // preflight and keeps the existing five-second lock/acquisition limits.
    for attempt in 0..3 {
        let result = open_once(database).await;
        let busy = matches!(&result,
            Err(super::RuntimeError::Database(sqlx::Error::Database(error)))
            if error.code().is_some_and(|code| code.parse::<u32>().is_ok_and(|code| code & 0xff == 5))
        );
        if !busy || attempt == 2 {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("the final startup attempt always returns")
}

/// Open an initialized native database for an offline console command
/// (Server #973). There is no bootstrap path: the file is never created or
/// switched to WAL, and the pool's own connection must find the native marker
/// and the exact schema, or the database is refused as it is. A command that
/// only reads opens the file read-only.
pub(super) async fn open_existing(database: &str, writable: bool) -> Result<SqlitePool> {
    if database.is_empty() || database.contains('?') || database.contains(':') {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_development_configuration",
        ));
    }
    let path = Path::new(database);
    if !path.exists() {
        return Err(refuse(StatusCode::CONFLICT, "native_schema_not_initialized"));
    }
    let pool = super::backend::test_idle_connections(SqlitePoolOptions::new())
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .read_only(!writable)
                .synchronous(SqliteSynchronous::Full)
                .foreign_keys(true)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
    let result = async {
        let mut connection = pool.acquire().await?;
        if !inspect(&mut connection).await? {
            return Err(refuse(StatusCode::CONFLICT, "native_schema_not_initialized"));
        }
        Ok::<_, super::RuntimeError>(())
    }
    .await;
    if let Err(error) = result {
        pool.close().await;
        return Err(error);
    }
    Ok(pool)
}

async fn open_once(database: &str) -> Result<SqlitePool> {
    if database.is_empty() || database.contains('?') || database.contains(':') {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_development_configuration",
        ));
    }
    let path = Path::new(database);
    if !path.exists()
        && let Err(error) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(error.into());
    }
    // Preflight read-only, before enabling WAL or executing any migration.
    // A PHP/unknown database cannot be mutated by this development slice.
    let mut preflight = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .foreign_keys(false),
    )
    .await?;
    let preflight_result = inspect(&mut preflight).await;
    // Await SQLite worker shutdown on refusal as well as success. An
    // error return must not abandon the preflight connection until exit.
    preflight.close().await?;
    let initialized = preflight_result?;
    let pool = super::backend::test_idle_connections(SqlitePoolOptions::new())
        .max_connections(crate::statement_cache::REQUEST_CONNECTIONS)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(false)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Full)
                .foreign_keys(true)
                .busy_timeout(Duration::from_secs(5))
                .pragma("journal_size_limit", WAL_JOURNAL_SIZE_LIMIT.to_string()),
        )
        .await?;
    let bootstrap = async {
        if initialized {
            return Ok::<_, super::RuntimeError>(());
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        // Recheck under the write lock so simultaneous fresh-node startup
        // cannot apply the same bootstrap twice.
        if !inspect(&mut tx).await? {
            schema::bootstrap(&mut tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    .await;
    if let Err(error) = bootstrap {
        // Finish transaction rollback and worker shutdown before retrying.
        // Refusal and non-BUSY errors close the pool too.
        pool.close().await;
        return Err(error);
    }
    Ok(pool)
}

/// WAL frames (4 KiB pages) after which the maintenance loop forces a WAL
/// reset (Server #1671): about 16 MiB.
pub(super) const WAL_RESTART_FRAMES: i64 = 4_096;
/// Sets the longest a forced reset waits for readers on older snapshots
/// (250 ms). It holds off new writers while it waits, so it stays short; a
/// reset that times out is retried on a later tick.
const WAL_RESTART_WAIT: &str = "PRAGMA busy_timeout=250";
/// The WAL file is truncated back to this size after a reset, so one burst
/// does not keep hundreds of MiB on disk.
pub(super) const WAL_JOURNAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// One `PRAGMA wal_checkpoint` answer: (busy, WAL frames, backfilled frames).
pub(super) type WalCheckpoint = (i64, i64, i64);

/// Keep each WAL generation short (Server #1671).
///
/// SQLite resets the WAL only once every frame is copied back and no reader
/// still uses it. Native's pollers keep a reader open almost all the time,
/// so on a slow disk the automatic PASSIVE checkpoint fell behind and one WAL
/// generation grew to hundreds of MiB. Every page a reader looks up that is
/// not in the WAL is checked against each 4,096-frame hash table of the
/// generation, so every read slowed as it grew: five-step races slowed 70 to
/// 160% over seven reps on a 2-vCPU VPS. Run a PASSIVE checkpoint and, when
/// the WAL still holds at least `restart_frames` frames, a RESTART
/// checkpoint that waits at most 250 ms ([`WAL_RESTART_WAIT`]) for readers, so the
/// next writer starts a new generation. Returns the last checkpoint's answer.
pub(super) async fn bound_wal(pool: &SqlitePool, restart_frames: i64) -> Result<WalCheckpoint> {
    let mut connection = pool.acquire().await?;
    let passive: WalCheckpoint = sqlx::query_as("PRAGMA wal_checkpoint(PASSIVE)")
        .fetch_one(&mut *connection)
        .await?;
    if passive.1 < restart_frames {
        return Ok(passive);
    }
    sqlx::query(WAL_RESTART_WAIT)
        .execute(&mut *connection)
        .await?;
    let restart = sqlx::query_as::<_, WalCheckpoint>("PRAGMA wal_checkpoint(RESTART)")
        .fetch_one(&mut *connection)
        .await;
    // Restore the pool's five-second busy timeout before the connection is
    // reused, whatever the checkpoint answered.
    let restored = sqlx::query("PRAGMA busy_timeout=5000")
        .execute(&mut *connection)
        .await;
    if restored.is_err() {
        connection.close_on_drop();
    }
    restored?;
    Ok(restart?)
}

async fn inspect(connection: &mut SqliteConnection) -> Result<bool> {
    let objects: Vec<(String, String)> =
        sqlx::query_as("SELECT type,name FROM sqlite_master WHERE name NOT GLOB 'sqlite_*'")
            .fetch_all(&mut *connection)
            .await?;
    let initialized = objects
        .iter()
        .any(|(kind, name)| kind == "table" && name == "dw_server_schema");
    if initialized {
        schema::verify(connection).await?;
    } else if !objects.is_empty() {
        return Err(refuse(
            StatusCode::CONFLICT,
            "existing_database_requires_qualified_takeover",
        ));
    }
    Ok(initialized)
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    #[tokio::test]
    async fn bound_wal_resets_a_wal_generation_a_reader_kept_open() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("wal.sqlite");
            let pool = open(database.to_str().unwrap()).await.unwrap();
            let limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit").fetch_one(&pool).await.unwrap();
            assert_eq!(limit, WAL_JOURNAL_SIZE_LIMIT);
            sqlx::query("CREATE TABLE wal_probe(id INTEGER PRIMARY KEY, body BLOB)").execute(&pool).await.unwrap();
            // A reader on an old snapshot keeps every later frame in the WAL.
            let mut reader = pool.acquire().await.unwrap();
            sqlx::query("BEGIN").execute(&mut *reader).await.unwrap();
            let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM wal_probe").fetch_one(&mut *reader).await.unwrap();
            for _ in 0..40 {
                sqlx::query("INSERT INTO wal_probe(body) VALUES (zeroblob(65536))").execute(&pool).await.unwrap();
            }
            // Below the threshold only PASSIVE runs, and it cannot pass the reader.
            let passive = bound_wal(&pool, i64::MAX).await.unwrap();
            assert!(passive.1 >= 600 && passive.2 < passive.1, "{passive:?}");
            // While the reader stays, RESTART gives up after its short wait.
            let started = std::time::Instant::now();
            let busy = bound_wal(&pool, 100).await.unwrap();
            assert_eq!(busy.0, 1, "{busy:?}");
            assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
            sqlx::query("COMMIT").execute(&mut *reader).await.unwrap();
            drop(reader);
            let reset = bound_wal(&pool, 100).await.unwrap();
            assert_eq!((reset.0, reset.1), (0, reset.2), "{reset:?}");
            // The next writer starts a new, short generation.
            sqlx::query("INSERT INTO wal_probe(body) VALUES (zeroblob(16))").execute(&pool).await.unwrap();
            let next = bound_wal(&pool, i64::MAX).await.unwrap();
            assert!(next.1 < 100, "{next:?}");
            // Every connection keeps the pool's five-second busy timeout.
            let mut held = Vec::new();
            for _ in 0..crate::statement_cache::REQUEST_CONNECTIONS {
                let mut connection = pool.acquire().await.unwrap();
                let timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout").fetch_one(&mut *connection).await.unwrap();
                assert_eq!(timeout, 5000);
                held.push(connection);
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn idle_pool_preserves_durability_cancellation_rollback_and_capacity() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("pool.sqlite");
            let pool = open(database.to_str().unwrap()).await.unwrap();
            // The request pool; the maintenance loop has a connection of its
            // own (Server #1355).
            let slots = crate::statement_cache::REQUEST_CONNECTIONS;
            let mut held = Vec::new();
            for _ in 0..slots {
                held.push(pool.acquire().await.unwrap());
            }
            let cancelled = tokio::time::timeout(Duration::from_millis(20), pool.acquire()).await;
            assert!(cancelled.is_err(), "one more borrow must stay within the request pool's limit");
            assert_eq!(pool.size(), slots);
            for mut connection in held {
                connection.return_to_pool().await;
            }
            let mut connection = pool.acquire().await.unwrap();
            let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!((journal.as_str(), synchronous, foreign_keys), ("wal", 2, 1));
            sqlx::query("CREATE TABLE pool_write_probe(id INTEGER PRIMARY KEY)")
                .execute(&mut *connection)
                .await
                .unwrap();
            let mut transaction = connection.begin().await.unwrap();
            sqlx::query("INSERT INTO pool_write_probe VALUES (1)")
                .execute(&mut *transaction)
                .await
                .unwrap();
            drop(transaction);
            // The mandatory return ping must flush the queued rollback.
            connection.return_to_pool().await;
            let mut connection = pool.acquire().await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pool_write_probe")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!(count, 0);
            sqlx::query("INSERT INTO pool_write_probe VALUES (2)")
                .execute(&mut *connection)
                .await
                .unwrap();
            connection.return_to_pool().await;
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pool_write_probe")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 1);
            assert!(pool.size() <= 4);
            pool.close().await;
            assert!(matches!(pool.acquire().await, Err(sqlx::Error::PoolClosed)));
        })
        .await
        .expect("bounded SQLite pool qualification");
    }
}
