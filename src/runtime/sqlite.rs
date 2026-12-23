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
    let mut preflight_result = inspect(&mut preflight).await;
    // Await SQLite worker shutdown on refusal as well as success. An
    // error return must not abandon the preflight connection until exit.
    preflight.close().await?;
    if super::schema_upgrade::needed(&preflight_result) {
        super::schema_upgrade::upgraded_at_start(super::schema_upgrade::sqlite(database).await?);
        preflight_result = Ok(true);
    }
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
                // A claim runs under a savepoint. Once it has changed more than
                // 64 KiB of pages, SQLite moves the savepoint's journal to a
                // file in /var/tmp, and a busy disk then stops every writer,
                // also when the database is in memory (Server #2102). Schema
                // upgrades sort more and open connections of their own.
                .pragma("temp_store", "MEMORY")
                .busy_timeout(Duration::from_secs(5)),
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
        return Err(super::schema_upgrade::not_ours(objects.iter().any(|(_, name)| name == "workflow_runs")));
    }
    Ok(initialized)
}

#[cfg(test)]
mod pool_tests {
    use super::*;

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
            let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
                .fetch_one(&mut *connection)
                .await
                .unwrap();
            assert_eq!((journal.as_str(), synchronous, foreign_keys, temp_store), ("wal", 2, 1, 2));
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
