//! What the Server prints when it can't start: what is wrong and what to do,
//! in words, with the stable reason at the end (Server #2105).
use super::RuntimeError;
use std::error::Error;

const BACKUP: &str = "Restore a backup from before the change, or start with an empty database.";

/// Each reason for which opening the storage can refuse a start.
const TEXTS: [(&str, &str); 17] = [
    ("database_not_empty",
     "The database already holds tables or other objects that this Server didn't create. Use an empty database."),
    ("database_of_php_server",
     "This is the database of the PHP Server. This version can't take it over, but 3.75.1 can: stop every Server, make a backup, \
      and run upgrade-fingerprint and upgrade-takeover with the image durableworkflow/server:3.75.1, as the upgrade guide for the \
      PHP Server shows. Then run the command schema-upgrade with this version."),
    ("invalid_development_configuration",
     "DB_DATABASE has to be the path of the SQLite file, without '?' or ':'."),
    ("native_initialization_busy",
     "Another Server is still creating or upgrading the tables in this database. Wait until it has finished, then start again."),
    ("native_initialization_contains_data",
     "The first start on this database was interrupted, and a table that should be empty now holds rows. Use an empty database."),
    ("native_migration_history_mismatch",
     "The table _sqlx_migrations doesn't match this Server's version. Somebody changed it, or a backup was restored in part."),
    ("native_schema_catalog_mismatch",
     "The tables in this database differ from the ones that this Server created. Somebody changed a table, an index or a trigger, \
      or a backup was restored in part."),
    ("native_schema_in_use",
     "Another connection still uses this database. Stop every Server on it, then run the command again."),
    ("native_schema_newer_than_binary",
     "A newer Server has upgraded this database. Start that version or a later one. An older Server can't use it any more."),
    ("native_schema_not_initialized",
     "This database has no tables of the Server yet. Start the Server once, or run the command schema-bootstrap. \
      Also check that DB_DATABASE names the right database."),
    ("native_schema_too_old",
     "This database belongs to Server 3.58 or older, and this version upgrades only from 3.59 on. Stop every Server, make a backup, and run \
      the command schema-upgrade twice: first with the image durableworkflow/server:3.75.1, then with this version."),
    ("native_schema_upgrade_incomplete",
     "An upgrade of this database was interrupted. Keep every Server stopped and run the command schema-upgrade again. It goes on where it stopped."),
    ("native_schema_upgrade_required",
     "This database belongs to an earlier Server version. Stop every Server, make a backup, and run the command schema-upgrade once with this version."),
    ("native_schema_upgrade_rights_required",
     "The database user may not remove the triggers, the view or the function that 3.75.1 and older created. Keep every Server stopped and run \
      the command schema-upgrade again with a user that has all rights on this database."),
    ("postgres_public_schema_required",
     "The PostgreSQL user works in another schema than 'public'. Set its search_path to public, or use a user that has the default one."),
    ("unsupported_rust_schema",
     "This Server doesn't know the version of this database. It comes from a test version, or somebody changed the table dw_server_schema."),
    ("storage_unavailable",
     "The database didn't answer in time. Check that it runs and has a free connection, then start again."),
];

/// What is wrong and what to do, for a reason that a schema command prints.
#[must_use]
pub fn advice(reason: &str) -> Option<&'static str> {
    TEXTS.iter().find(|(known, _)| *known == reason).map(|(_, text)| *text)
}

/// The line for an error that ends the process.
#[must_use]
pub fn explain(error: &(dyn Error + 'static)) -> String {
    match error.downcast_ref::<RuntimeError>() {
        Some(RuntimeError::Refused { reason, .. }) => {
            let backup = match *reason {
                "native_migration_history_mismatch" | "native_schema_catalog_mismatch" | "unsupported_rust_schema" => format!(" {BACKUP}"),
                _ => String::new(),
            };
            match advice(reason) {
                Some(text) => format!("The Server can't start. {text}{backup} ({reason})"),
                None => format!("The Server can't start: {reason}"),
            }
        }
        Some(RuntimeError::Database(error)) => format!(
            "The Server can't start, because the database refused a request: {error}. \
             Check DB_HOST, DB_PORT, DB_DATABASE, DB_USERNAME and DB_PASSWORD, and the rights of that user."),
        Some(RuntimeError::Io(error)) => format!(
            "The Server can't start, because it can't use a file: {error}. \
             With SQLite, check that DB_DATABASE names a file in a directory that the Server may write to."),
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    /// Every reason in the code that opens a database has a text.
    #[test]
    fn every_reason_to_refuse_a_start_is_explained() {
        for (file, source) in [
            ("mysql.rs", include_str!("mysql.rs")),
            ("postgres.rs", include_str!("postgres.rs")),
            ("schema.rs", include_str!("schema.rs")),
            ("schema_upgrade.rs", include_str!("schema_upgrade.rs")),
            ("sqlite.rs", include_str!("sqlite.rs")),
        ] {
            let production = source.split("#[cfg(test)]\nmod ").next().unwrap();
            let mut reasons = 0;
            for quoted in production.split('"').skip(1).step_by(2) {
                let reason = quoted.starts_with("native_") || quoted.starts_with("unsupported_") || quoted.starts_with("database_")
                    || quoted.starts_with("invalid_") || quoted.ends_with("_required");
                if reason && quoted.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_') {
                    assert!(advice(quoted).is_some(), "{file}: {quoted} has no text");
                    reasons += 1;
                }
            }
            assert!(reasons > 0, "{file}: found no reason");
        }
    }

    #[test]
    fn a_refusal_says_what_to_do_and_keeps_its_reason() {
        let refused = RuntimeError::Refused { status: StatusCode::CONFLICT, reason: "native_schema_upgrade_required" };
        let line = explain(&refused);
        assert!(line.contains("run the command schema-upgrade") && line.ends_with("(native_schema_upgrade_required)"), "{line}");
        assert!(!line.contains("status") && !line.contains('{'), "{line}");
        let missing: Box<dyn Error> = "DW_AUTH_TOKEN is required".into();
        assert_eq!(explain(&*missing), "DW_AUTH_TOKEN is required");
    }
}
