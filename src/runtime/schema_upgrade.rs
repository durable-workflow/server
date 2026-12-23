//! Brings the database of the schema before this one to this binary's: at the
//! start of the Server, or with the command `schema-upgrade`.
//!
//! There is one step, from the schema of Server 3.59.0 to 3.75.1. Everything
//! older, and the database of the PHP Server, goes through `schema-upgrade` of
//! 3.75.1 first (Server #2140). A database is recognised by its marker and the
//! checksum of its recorded migration, and the result is compared with the
//! complete schema, as after a first start.
//!
//! Only one process upgrades: it holds the lock under which the first start
//! creates the tables, and the others wait. An older and a newer schema are
//! refused, so no binary writes to a schema it doesn't know.
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{
    Connection, SqliteConnection, migrate::Migration, mysql::MySqlConnectOptions, postgres::PgConnectOptions,
    sqlite::{SqliteConnectOptions, SqliteSynchronous},
};
use std::{path::Path, time::Duration};

use super::{Result, RuntimeError, refuse};

/// This binary's schema, the same number on every database.
pub(super) const VERSION: i64 = 34;
/// The marker of a database in service.
pub(super) const DEVELOPMENT_ENGINE: &str = "rust-development";
/// The marker while a MySQL or MariaDB upgrade is under way. A change of a
/// table commits on its own there, so the marker keeps every Server out until
/// the upgrade is complete. `schema-upgrade` can be repeated.
pub(super) const UPGRADING_ENGINE: &str = "rust-upgrading";
/// How the marker of an interrupted takeover by 3.75.1 or older begins.
const TAKEOVER_ENGINE: &str = "rust-takeover:";

/// The one schema that `schema-upgrade` accepts besides this one.
pub(super) struct Previous {
    pub(super) version: i64,
    /// Of the migration that its releases recorded, in hexadecimal.
    pub(super) checksum: &'static str,
}

impl Previous {
    /// The database records exactly this schema.
    pub(super) fn recorded(&self, applied: &[(i64, bool, Vec<u8>)]) -> Result<()> {
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        match applied {
            [(version, true, checksum)] if *version == self.version && hex(checksum) == self.checksum => Ok(()),
            _ => Err(refuse(StatusCode::CONFLICT, "native_migration_history_mismatch")),
        }
    }
}

/// The database records exactly this binary's migration.
pub(super) fn recorded(applied: &[(i64, bool, Vec<u8>)], migration: &Migration) -> Result<()> {
    match applied {
        [(version, true, checksum)] if *version == migration.version && checksum[..] == migration.checksum[..] => Ok(()),
        _ => Err(refuse(StatusCode::CONFLICT, "native_migration_history_mismatch")),
    }
}

/// Whose schema the row in `dw_server_schema` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Marker {
    Current,
    Previous,
}

impl Marker {
    pub(super) fn of(markers: &[(String, i64)], previous: &Previous) -> Result<Self> {
        let [(engine, version)] = markers else {
            return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
        };
        let reason = match engine.as_str() {
            DEVELOPMENT_ENGINE if *version == VERSION => return Ok(Self::Current),
            DEVELOPMENT_ENGINE if *version == previous.version => return Ok(Self::Previous),
            DEVELOPMENT_ENGINE if *version > VERSION => "native_schema_newer_than_binary",
            UPGRADING_ENGINE if *version == previous.version => "native_schema_upgrade_incomplete",
            DEVELOPMENT_ENGINE | UPGRADING_ENGINE => "native_schema_too_old",
            engine if engine.starts_with(TAKEOVER_ENGINE) => "database_of_php_server",
            _ => "unsupported_rust_schema",
        };
        Err(refuse(StatusCode::CONFLICT, reason))
    }

    /// For a start: only this binary's schema will do.
    pub(super) fn current(self) -> Result<()> {
        match self {
            Self::Current => Ok(()),
            Self::Previous => Err(refuse(StatusCode::CONFLICT, "native_schema_upgrade_required")),
        }
    }
}

/// The refusal for a database that holds something but isn't this Server's.
/// Only the PHP Server's has the table `workflow_runs` without a marker.
pub(super) fn not_ours(workflow_runs: bool) -> RuntimeError {
    refuse(StatusCode::CONFLICT, if workflow_runs { "database_of_php_server" } else { "database_not_empty" })
}

/// Whether a start that was refused has to upgrade the database first. An
/// interrupted upgrade goes on.
pub(super) fn needed<T>(opened: &Result<T>) -> bool {
    matches!(opened, Err(RuntimeError::Refused { reason: "native_schema_upgrade_required" | "native_schema_upgrade_incomplete", .. }))
}

/// Tells the operator that a start has upgraded the database.
pub(super) fn upgraded_at_start(from: i64) {
    if from != VERSION {
        eprintln!("This version has upgraded the database. Older versions can't use it any more.");
    }
}

fn report(backend: &str, from: i64) -> Value {
    json!({
        "backend": backend,
        "from_schema_version": from,
        "schema_version": VERSION,
        "status": if from == VERSION { "current" } else { "upgraded" },
    })
}

/// Upgrade a native SQLite database in one `BEGIN IMMEDIATE` transaction.
/// The database must already exist and be native-owned. It is recognised
/// through a read-only connection first, so a refused or current database is
/// left exactly as it was, journal mode included. The upgrade itself keeps
/// the file's journal mode; native startup enables WAL as it always does.
pub async fn upgrade_sqlite(database: &str) -> Result<Value> {
    Ok(report("sqlite", sqlite(database).await?))
}

/// [`upgrade_sqlite`], returning the version found.
pub(super) async fn sqlite(database: &str) -> Result<i64> {
    if database.is_empty() || database.contains('?') || database.contains(':') {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_development_configuration",
        ));
    }
    if !Path::new(database).exists() {
        return Err(refuse(StatusCode::CONFLICT, "native_schema_not_initialized"));
    }
    async fn owned(connection: &mut SqliteConnection) -> Result<()> {
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='dw_server_schema')",
        )
        .fetch_one(&mut *connection)
        .await?;
        if !owned {
            return Err(super::schema::unowned(connection).await?);
        }
        Ok(())
    }
    let mut read = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .read_only(true)
            .foreign_keys(false),
    )
    .await?;
    let recognised = async {
        owned(&mut read).await?;
        super::schema::is_previous(&mut read).await
    }
    .await;
    read.close().await?;
    if !recognised? {
        return Ok(VERSION);
    }
    // No journal_mode option: the file keeps the mode it has.
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(database)
            .create_if_missing(false)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await?;
    let result = async {
        let mut tx = connection.begin_with("BEGIN IMMEDIATE").await?;
        owned(&mut tx).await?;
        let from = super::schema::upgrade(&mut tx).await?;
        tx.commit().await?;
        Ok::<_, RuntimeError>(from)
    }
    .await;
    connection.close().await?;
    result
}

/// Upgrade a native PostgreSQL database in one transaction, under the
/// bootstrap advisory lock.
pub async fn upgrade_postgres(options: PgConnectOptions) -> Result<Value> {
    let from = super::postgres::PostgresStorage::upgrade(options).await?;
    Ok(report("pgsql", from))
}

/// Upgrade a native MySQL or MariaDB database under the bootstrap named
/// lock. An interrupted upgrade resumes when the command is run again.
pub async fn upgrade_mysql(options: MySqlConnectOptions) -> Result<Value> {
    let (backend, from) = super::mysql::upgrade(options).await?;
    Ok(report(backend, from))
}

/// Rows of the previous schema for the upgrade tests of each database: runs
/// that no worker could replay (Server #2109).
#[cfg(test)]
pub(super) const BLOCKED_RUNS: &[&str] = &[
    "ALTER TABLE workflow_tasks DROP COLUMN blocked_since",
    "INSERT INTO workflow_runs(id,workflow_instance_id,run_number,workflow_type,workflow_class,status,closed_at) VALUES \
        ('open','a',1,'echo','echo','waiting',NULL),('update','b',1,'echo','echo','waiting',NULL),\
        ('goes-on','c',1,'echo','echo','waiting',NULL),('closed','d',1,'echo','echo','completed',CURRENT_TIMESTAMP)",
    "INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,payload,available_at,created_at,updated_at) VALUES \
        ('open-update','open','workflow','failed','{\"replay_blocked\":true,\"workflow_update_id\":\"u\"}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('open-late','open','workflow','failed','{\"replay_blocked\":true}','2026-12-01 00:00:02','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('open-first','open','workflow','failed','{\"replay_blocked\":true}','2026-12-01 00:00:01','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('open-fault','open','workflow','failed','{}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('update-only','update','workflow','failed','{\"replay_blocked\":true,\"workflow_update_id\":\"u\"}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('goes-on-blocked','goes-on','workflow','failed','{\"replay_blocked\":true}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('goes-on-next','goes-on','workflow','ready','{}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00'),\
        ('closed-blocked','closed','workflow','failed','{\"replay_blocked\":true}','2026-12-01 00:00:00','2026-12-01 00:00:00','2026-12-02 00:00:00')",
];
/// What the upgrade makes of [`BLOCKED_RUNS`]: the tasks that are tried again.
#[cfg(test)]
pub(super) const TRIED_AGAIN: (&str, [&str; 2]) = (
    "SELECT id FROM workflow_tasks WHERE status='ready' AND blocked_since='2026-12-02 00:00:00' AND available_at>updated_at ORDER BY id",
    ["open-first", "update-only"],
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_says_what_to_do_next() {
        let previous = Previous { version: 31, checksum: "" };
        let reason = |engine: &str, version| match Marker::of(&[(engine.to_owned(), version)], &previous).and_then(Marker::current) {
            Err(RuntimeError::Refused { reason, .. }) => reason,
            Ok(()) => "ok",
            Err(error) => panic!("unexpected error {error}"),
        };
        for (engine, version, expected) in [
            (DEVELOPMENT_ENGINE, VERSION, "ok"),
            (DEVELOPMENT_ENGINE, 31, "native_schema_upgrade_required"),
            (DEVELOPMENT_ENGINE, 30, "native_schema_too_old"),
            (DEVELOPMENT_ENGINE, 33, "native_schema_too_old"),
            (DEVELOPMENT_ENGINE, 7, "native_schema_too_old"),
            (DEVELOPMENT_ENGINE, 35, "native_schema_newer_than_binary"),
            (UPGRADING_ENGINE, 31, "native_schema_upgrade_incomplete"),
            // Interrupted under 3.75.1 or older, which has to finish it.
            (UPGRADING_ENGINE, 18, "native_schema_too_old"),
            ("rust-takeover:php-2.11.8", 8, "database_of_php_server"),
            ("rust-initializing", VERSION, "unsupported_rust_schema"),
        ] {
            assert_eq!(reason(engine, version), expected, "{engine} {version}");
        }
        assert!(Marker::of(&[], &previous).is_err());
    }
}
