//! The native checkpoint DDL and its MySQL-family catalog verification.
use super::{Result, refuse};
use axum::http::StatusCode;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::MySqlConnection;
use std::sync::OnceLock;

/// The catalog function's body. Schema MySQL 23 / MariaDB 22 (Server #1339)
/// reads this database's triggers by `EVENT_OBJECT_SCHEMA`, the column MariaDB
/// looks up; filtering on `TRIGGER_SCHEMA` read every database's tables.
const ROUTINE_BODY: &str = include_str!("../../migrations/mysql/0023_child_summary_catalog_lookup.sql");
/// The body schemas MySQL 21-22 / MariaDB 20-21 installed. An upgrade replaces it.
const PREDECESSOR_ROUTINE_BODY: &str = include_str!("../../migrations/mysql/0021_child_summary_checkpoint_catalog.sql");
const DROP_ROUTINE: &str = "DROP FUNCTION dw_child_summary_catalog;\n";
const VIEW_SQL: &str = "CREATE SQL SECURITY DEFINER VIEW dw_child_summary_catalog AS SELECT dw_child_summary_catalog() AS catalog;\n";
const VIEW_DEFINITION: &str = "select `dw_child_summary_catalog`() AS `catalog`";

pub(super) const VIEW: &str = "dw_child_summary_catalog";

type Trigger = (String, String, String, String, String, i64, String, i64);
type Routine = (String, String, String, String, String, String, i64);
type View = (String, String, String, String, i64);

#[derive(Clone, Copy, Default)]
pub(super) struct CheckpointCode {
    /// One bit for each of [`definitions`] that is installed.
    triggers: u32,
    /// The catalog function with the current body.
    pub(super) routine: bool,
    /// The catalog function with the schema MySQL 21-22 / MariaDB 20-21 body.
    pub(super) predecessor_routine: bool,
    pub(super) view: bool,
}

impl CheckpointCode {
    pub(super) fn complete(self) -> bool {
        self.routine && self.view && self.triggers == all_triggers()
    }

    /// Whether a Server can run on this database: with the whole code, or
    /// without a part that its database user may not create (Server #2105).
    /// Without all triggers no cached child summary is reused ([`epoch`]). A
    /// view without its function is broken, and breaks a dump as well.
    pub(super) fn usable(self) -> bool {
        !self.predecessor_routine && (!self.view || self.routine)
    }

    pub(super) fn empty(self) -> bool {
        !self.routine && !self.predecessor_routine && !self.view && self.triggers == 0
    }

    /// Every checkpoint object is installed and only the catalog function may
    /// still need its current body: a schema MySQL 21-22 / MariaDB 20-21 database,
    /// or one whose replacement stopped after dropping the predecessor.
    pub(super) fn awaiting_routine(self) -> bool {
        self.view && self.triggers == all_triggers()
    }

    pub(super) fn missing_ddl(self) -> Vec<String> {
        missing_ddl(self, ROUTINE_BODY)
    }
}

fn routine_sql(body: &str) -> String {
    format!(
        "CREATE FUNCTION dw_child_summary_catalog() RETURNS LONGTEXT CHARACTER SET utf8mb4\nREADS SQL DATA SQL SECURITY DEFINER\n{};\n",
        body.trim_end()
    )
}

fn missing_ddl(code: CheckpointCode, body: &str) -> Vec<String> {
    let mut statements = Vec::new();
    if code.predecessor_routine {
        statements.push(DROP_ROUTINE.to_owned());
    }
    if !code.routine {
        statements.push(routine_sql(body));
    }
    if !code.view {
        statements.push(VIEW_SQL.to_owned());
    }
    statements.extend(definitions().iter().enumerate()
        .filter(|(index, _)| code.triggers & (1 << index) == 0).map(|(_, trigger)| trigger.statement()));
    statements
}

#[derive(Deserialize)]
struct ReadOnlyCatalog {
    triggers: Vec<Trigger>,
    routine: Routine,
    view: View,
    routines: i64,
    events: i64,
}

struct Definition {
    name: String,
    table: &'static str,
    event: &'static str,
    action: String,
    hash: String,
}

impl Definition {
    /// The statement as released bootstraps record it, terminator included,
    /// so their migration checksums stay unchanged. Send it with
    /// [`executable`], never inside a multi-statement batch.
    fn statement(&self) -> String {
        format!(
            "CREATE TRIGGER {} AFTER {} ON {} FOR EACH ROW {};\n",
            self.name, self.event, self.table, self.action
        )
    }
}

/// A checkpoint DDL statement as it is sent to the server: alone and without
/// its terminator. MySQL stores a single-statement trigger or function body
/// up to the token that ends it. When another statement followed in the same
/// multi-statement batch, as in the released bootstraps, that token was the
/// `;`, so the stored body kept it. mysqldump then writes the body inside a
/// version comment, and on restore the `;` ends the statement before the
/// comment closes (`ERROR 1064` near `*/`, Server #1514).
pub(super) fn executable(statement: &str) -> &str {
    let statement = statement.trim_end();
    statement.strip_suffix(';').unwrap_or(statement).trim_end()
}

/// The suffix of the shadow trigger that keeps a watched table's checkpoint
/// invalidation in place while its trigger is replaced.
const SHADOW_SUFFIX: &str = "_repair";

fn shadow_name(name: &str) -> String {
    format!("{name}{SHADOW_SUFFIX}")
}

/// The four statements that replace one checkpoint trigger's stored body
/// without a moment in which no trigger invalidates its checkpoint: a shadow
/// with the same body is created first, the original is dropped and created
/// again ahead of the shadow (`PRECEDES`), then the shadow is dropped. MySQL
/// has no `CREATE OR REPLACE TRIGGER`. A write between the steps fires the
/// original, the shadow, or both; a second `generation + 1` only makes the
/// cached summary verify again. None of this depends on the repairing session
/// staying connected. `None` for a name that is not a checkpoint trigger.
pub(super) fn terminator_repair_ddl(name: &str) -> Option<[String; 4]> {
    let definition = definitions().iter().find(|definition| definition.name == name)?;
    let shadow = shadow_name(&definition.name);
    let Definition { name, table, event, action, .. } = definition;
    Some([
        format!("CREATE TRIGGER {shadow} AFTER {event} ON {table} FOR EACH ROW {action}"),
        format!("DROP TRIGGER {name}"),
        format!("CREATE TRIGGER {name} AFTER {event} ON {table} FOR EACH ROW PRECEDES {shadow} {action}"),
        format!("DROP TRIGGER {shadow}"),
    ])
}

/// The statements that finish replacements an interrupted repair left
/// behind, given every installed trigger name: wherever a shadow is still
/// installed, the original is created ahead of it if it is missing, and then
/// the shadow is dropped. Empty when no shadow exists.
pub(super) fn interrupted_repair_ddl(installed: &[String]) -> Vec<String> {
    let mut statements = Vec::new();
    for definition in definitions() {
        let shadow = shadow_name(&definition.name);
        if !installed.contains(&shadow) {
            continue;
        }
        if !installed.contains(&definition.name) {
            let Definition { name, table, event, action, .. } = definition;
            statements.push(format!("CREATE TRIGGER {name} AFTER {event} ON {table} FOR EACH ROW PRECEDES {shadow} {action}"));
        }
        statements.push(format!("DROP TRIGGER {shadow}"));
    }
    statements
}

/// Every trigger of this database whose definition the user may see, by name.
pub(super) async fn installed_triggers(connection: &mut MySqlConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND ACTION_STATEMENT IS NOT NULL
         ORDER BY TRIGGER_NAME LIMIT 64")
        .fetch_all(connection).await?)
}

/// Whether the stored checkpoint code is exactly what a terminator repair
/// may work on (Server #1514), read only. The catalog function and view
/// must match exactly, as verification requires, and no event may exist.
/// For each trigger definition the original must have its exact table,
/// event, timing, orientation and owner, and a body that is either the
/// compiled one or the compiled one plus the `;` a released bootstrap kept.
/// With `shadows`, a fenced repair may also have left the definition's
/// shadow, with exactly the compiled body, in place of the original or
/// after it; without, none may exist. No other trigger may exist.
pub(super) async fn repair_state_valid(connection: &mut MySqlConnection, shadows: bool) -> Result<bool> {
    type Row = (String, String, String, String, String, i64, String, i64);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT TRIGGER_NAME,EVENT_OBJECT_TABLE,EVENT_MANIPULATION,ACTION_TIMING,ACTION_ORIENTATION,
         CAST(ACTION_ORDER AS SIGNED),COALESCE(ACTION_STATEMENT,''),COALESCE(CAST(BINARY DEFINER=BINARY CURRENT_USER() AS SIGNED),0)
         FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() ORDER BY TRIGGER_NAME LIMIT 64")
        .fetch_all(&mut *connection).await?;
    let mut matched = 0;
    for definition in definitions() {
        let shaped = |row: &&Row| {
            let (_, table, event, timing, orientation, _, _, owner) = row;
            table == definition.table && event == definition.event && timing == "AFTER"
                && orientation == "ROW" && *owner == 1
        };
        let terminated = format!("{};", definition.action);
        let original = rows.iter().find(|row| row.0 == definition.name);
        let shadow = rows.iter().find(|row| row.0 == shadow_name(&definition.name));
        if original.is_some_and(|row| !shaped(&row) || (row.6 != definition.action && row.6 != terminated))
            || shadow.is_some_and(|row| !shadows || !shaped(&row) || row.6 != definition.action)
        {
            return Ok(false);
        }
        let ordered = match (original, shadow) {
            (Some(original), None) => original.5 == 1,
            (None, Some(shadow)) => shadow.5 == 1,
            (Some(original), Some(shadow)) => original.5 == 1 && shadow.5 == 2,
            (None, None) => false,
        };
        if !ordered {
            return Ok(false);
        }
        matched += usize::from(original.is_some()) + usize::from(shadow.is_some());
    }
    if matched != rows.len() {
        return Ok(false);
    }
    let routines: Vec<Routine> = sqlx::query_as(
        "SELECT ROUTINE_TYPE,SECURITY_TYPE,SQL_DATA_ACCESS,COALESCE(DTD_IDENTIFIER,''),IS_DETERMINISTIC,
         COALESCE(SHA2(TRIM(TRAILING ';' FROM TRIM(ROUTINE_DEFINITION)),256),''),
         CAST(BINARY DEFINER=BINARY CURRENT_USER() AS SIGNED)
         FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE() AND ROUTINE_NAME='dw_child_summary_catalog'")
        .fetch_all(&mut *connection).await?;
    let others: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE()),
                (SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA=DATABASE())")
        .fetch_one(&mut *connection).await?;
    let view: Option<View> = sqlx::query_as(
        "SELECT SECURITY_TYPE,CHECK_OPTION,IS_UPDATABLE,SHA2(VIEW_DEFINITION,256),
         CAST(BINARY DEFINER=BINARY CURRENT_USER() AS SIGNED)
         FROM information_schema.VIEWS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='dw_child_summary_catalog'")
        .fetch_optional(connection).await?;
    Ok(matches!(routines.as_slice(), [routine] if matches_routine(routine)) && others == (1, 0)
        && view.as_ref().is_some_and(matches_view))
}

/// Installed checkpoint triggers whose stored body still ends with the
/// statement terminator a released bootstrap left in it (Server #1514).
pub(super) async fn terminated_triggers(connection: &mut MySqlConnection) -> Result<Vec<String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS
         WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND ACTION_STATEMENT REGEXP ';[[:space:]]*$'
         ORDER BY TRIGGER_NAME LIMIT 28")
        .fetch_all(connection).await?;
    Ok(names.into_iter()
        .filter(|name| definitions().iter().any(|definition| &definition.name == name))
        .collect())
}

fn definitions() -> &'static [Definition] {
    static DEFINITIONS: OnceLock<Vec<Definition>> = OnceLock::new();
    DEFINITIONS.get_or_init(|| {
        let tables = [
            ("history", "workflow_history_events", "workflow_run_id"),
            ("wait", "workflow_run_waits", "workflow_run_id"),
            ("call", "workflow_child_calls", "parent_workflow_run_id"),
            ("link", "workflow_links", "parent_workflow_run_id"),
            ("task", "workflow_tasks", "workflow_run_id"),
            ("failure", "workflow_failures", "workflow_run_id"),
            ("signal", "workflow_signal_records", "workflow_run_id"),
            ("current", "workflow_instances", "current_run_id"),
            ("summary", "workflow_run_summaries", "id"),
        ];
        let mut triggers = Vec::new();
        for (name, table, key) in tables {
            let events = [("INSERT", format!("= NEW.{key}")),
                ("UPDATE", format!("IN (OLD.{key}, NEW.{key})")),
                ("DELETE", format!("= OLD.{key}"))];
            for (event, condition) in events {
                let action = format!("UPDATE dw_child_summary_checkpoints SET generation = generation + 1 WHERE run_id {condition}");
                triggers.push(Definition {
                    name: format!("dw_child_summary_{name}_{}", event.to_ascii_lowercase()),
                    table,
                    event,
                    hash: digest(&action),
                    action,
                });
            }
        }
        triggers
    })
}

fn digest(sql: &str) -> String {
    Sha256::digest(sql).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn bootstrap_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| CheckpointCode::default().missing_ddl().concat())
}

/// The checkpoint code exactly as the schema MySQL 21-22 / MariaDB 20-21 bootstraps
/// installed it, so those retained bootstraps keep their recorded checksums.
pub(super) fn predecessor_bootstrap_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| missing_ddl(CheckpointCode::default(), PREDECESSOR_ROUTINE_BODY).concat())
}

/// Whether a routine row is the catalog function with `body`.
fn routine_with((kind, security, access, output, deterministic, hash, owner): &Routine, body: &str) -> bool {
    kind == "FUNCTION" && security == "DEFINER" && access == "READS SQL DATA"
        && output == "longtext" && deterministic == "NO"
        && *hash == digest(body.trim_end()) && *owner == 1
}

fn matches_routine(routine: &Routine) -> bool {
    routine_with(routine, ROUTINE_BODY)
}

fn matches_view((security, option, updatable, hash, owner): &View) -> bool {
    security == "DEFINER" && option == "NONE" && matches!(updatable.as_str(), "NO" | "")
        && *hash == digest(VIEW_DEFINITION) && *owner == 1
}

fn all_triggers() -> u32 {
    (1 << definitions().len()) - 1
}

/// The bits of the installed triggers, if each is exactly one of the
/// [`definitions`]. A trigger name exists once in a database.
fn matches_triggers(rows: &[Trigger]) -> Option<u32> {
    rows.iter().try_fold(0, |found, (name, table, event, timing, orientation, order, hash, owner)| {
        let index = definitions().iter().position(|expected| {
            name == &expected.name && table == expected.table && event == expected.event
                && timing == "AFTER" && orientation == "ROW" && *order == 1
                && hash == &expected.hash && *owner == 1
        })?;
        Some(found | 1 << index)
    })
}

/// What [`epoch`] needs of each trigger in this database. `created` doesn't
/// depend on the session's time zone, and `age` comes from the database's own
/// clock. A user without the `TRIGGER` right gets no rows. MariaDB would list
/// the triggers, without their bodies.
pub(in crate::runtime) const EPOCH_SQL: &str = "SELECT TRIGGER_NAME AS name,EVENT_OBJECT_TABLE AS watched,EVENT_MANIPULATION AS event,ACTION_TIMING AS timing,
    ACTION_ORIENTATION AS orientation,CAST(ACTION_ORDER AS SIGNED) AS position,SHA2(TRIM(TRAILING ';' FROM TRIM(ACTION_STATEMENT)),256) AS body,
    CAST(UNIX_TIMESTAMP(CREATED) AS CHAR) AS created,CAST(COALESCE(TIMESTAMPDIFF(SECOND,CREATED,NOW()),0) AS SIGNED) AS age
    FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND ACTION_STATEMENT IS NOT NULL ORDER BY TRIGGER_NAME LIMIT 28";

/// One row of [`EPOCH_SQL`].
pub(in crate::runtime) struct Installed {
    pub(in crate::runtime) name: String,
    pub(in crate::runtime) watched: String,
    pub(in crate::runtime) event: String,
    pub(in crate::runtime) timing: String,
    pub(in crate::runtime) orientation: String,
    pub(in crate::runtime) position: i64,
    pub(in crate::runtime) body: String,
    pub(in crate::runtime) created: Option<String>,
    pub(in crate::runtime) age: i64,
}

/// Names the triggers that watch a cached child summary: which they are and
/// when each was created. A summary may be reused only while this stays the
/// same. Triggers that were away for a while have another time, so a change
/// they missed is never taken for none (Server #2105).
///
/// `None` if one is missing, another trigger exists, one differs from the
/// compiled definition, or one was created in the last two seconds, when its
/// time may not tell it from the one before.
pub(in crate::runtime) fn epoch(installed: Vec<Installed>) -> Option<String> {
    let mut times = Sha256::new();
    let mut rows = Vec::new();
    for trigger in installed {
        let created = trigger.created.filter(|_| trigger.age >= 2)?;
        times.update(format!("{}\n{created}\n", trigger.name));
        rows.push((trigger.name, trigger.watched, trigger.event, trigger.timing, trigger.orientation, trigger.position, trigger.body, 1));
    }
    (matches_triggers(&rows)? == all_triggers())
        .then(|| times.finalize().iter().take(8).map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn mismatch() -> super::super::RuntimeError {
    refuse(StatusCode::CONFLICT, "native_schema_catalog_mismatch")
}

pub(super) async fn direct(
    connection: &mut MySqlConnection,
    marked: bool,
    view_present: bool,
    observer_definer: Option<&str>,
) -> Result<CheckpointCode> {
    let routines: Vec<(String, String, String, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT ROUTINE_NAME,ROUTINE_TYPE,SECURITY_TYPE,SQL_DATA_ACCESS,COALESCE(DTD_IDENTIFIER,''),IS_DETERMINISTIC,
         COALESCE(SHA2(TRIM(TRAILING ';' FROM TRIM(ROUTINE_DEFINITION)),256),''),
         CAST(BINARY DEFINER=BINARY COALESCE(?,CURRENT_USER()) AS SIGNED)
         FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE() LIMIT 2")
        .bind(observer_definer)
        .fetch_all(&mut *connection).await?;
    // A trigger always lives in its table's schema, so this selects exactly
    // the rows TRIGGER_SCHEMA=DATABASE() did. MariaDB looks up only
    // EVENT_OBJECT_SCHEMA; filtering on TRIGGER_SCHEMA read every database's
    // tables and waited behind other databases' DDL (Server #1204).
    // Without the TRIGGER right, MySQL lists no trigger, and MariaDB lists it
    // with neither body nor definer: a mismatch here, which the view settles.
    let triggers: Vec<Trigger> = sqlx::query_as(
        "SELECT TRIGGER_NAME,EVENT_OBJECT_TABLE,EVENT_MANIPULATION,ACTION_TIMING,ACTION_ORIENTATION,
         CAST(ACTION_ORDER AS SIGNED), COALESCE(SHA2(TRIM(TRAILING ';' FROM TRIM(ACTION_STATEMENT)),256),''),
         COALESCE(CAST(BINARY DEFINER=BINARY COALESCE(?,CURRENT_USER()) AS SIGNED),0)
         FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() ORDER BY TRIGGER_NAME LIMIT 28")
        .bind(observer_definer)
        .fetch_all(&mut *connection).await?;
    let events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.EVENTS WHERE EVENT_SCHEMA=DATABASE()")
        .fetch_one(&mut *connection).await?;
    if events != 0 || !marked && (view_present || !routines.is_empty() || !triggers.is_empty()) {
        return Err(refuse(StatusCode::CONFLICT, "existing_database_requires_qualified_takeover"));
    }
    let (routine, predecessor_routine) = match routines.as_slice() {
        [] => (false, false),
        [(name, kind, security, access, output, deterministic, hash, owner)] if name == VIEW => {
            let row = (kind.clone(), security.clone(), access.clone(), output.clone(),
                deterministic.clone(), hash.clone(), *owner);
            if matches_routine(&row) {
                (true, false)
            } else if routine_with(&row, PREDECESSOR_ROUTINE_BODY) {
                (false, true)
            } else {
                return Err(mismatch());
            }
        }
        _ => return Err(mismatch()),
    };
    if view_present {
        let view: Option<View> = sqlx::query_as(
            "SELECT SECURITY_TYPE,CHECK_OPTION,IS_UPDATABLE,SHA2(VIEW_DEFINITION,256),
             CAST(BINARY DEFINER=BINARY COALESCE(?,CURRENT_USER()) AS SIGNED)
             FROM information_schema.VIEWS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='dw_child_summary_catalog'")
            .bind(observer_definer)
            .fetch_optional(connection).await?;
        // The view may outlive its function only while an upgrade replaces
        // the predecessor body; completeness still requires the function.
        if !view.as_ref().is_some_and(matches_view) {
            return Err(mismatch());
        }
    }
    let Some(triggers) = matches_triggers(&triggers) else { return Err(mismatch()) };
    if triggers != 0 && !view_present {
        return Err(mismatch());
    }
    Ok(CheckpointCode { triggers, routine, predecessor_routine, view: view_present })
}

/// MySQL hides trigger definitions from SELECT-only accounts. This fixed
/// definer query returns only catalog metadata and definition digests.
pub(super) async fn read_only(connection: &mut MySqlConnection) -> Result<CheckpointCode> {
    let json: String = sqlx::query_scalar("SELECT catalog FROM dw_child_summary_catalog")
        .fetch_one(connection).await?;
    let catalog: ReadOnlyCatalog = serde_json::from_str(&json)?;
    let triggers = matches_triggers(&catalog.triggers);
    if catalog.routines != 1 || catalog.events != 0 || !matches_routine(&catalog.routine) || !matches_view(&catalog.view) {
        return Err(mismatch());
    }
    Ok(CheckpointCode { triggers: triggers.ok_or_else(mismatch)?, routine: true, predecessor_routine: false, view: true })
}

#[cfg(test)]
pub(super) fn first_trigger() -> String {
    definitions()[0].statement()
}

#[cfg(test)]
pub(super) fn trigger_count() -> usize {
    definitions().len()
}

/// Each trigger's name, table and exact compiled body.
#[cfg(test)]
pub(super) fn trigger_bodies() -> Vec<(String, &'static str, String)> {
    definitions().iter()
        .map(|definition| (definition.name.clone(), definition.table, definition.action.clone()))
        .collect()
}

#[cfg(test)]
mod terminator_tests {
    use super::*;

    #[test]
    fn executable_checkpoint_statements_carry_no_terminator() {
        for statement in CheckpointCode::default().missing_ddl() {
            let sent = executable(&statement);
            assert!(!sent.ends_with(';') && !sent.ends_with(char::is_whitespace), "{sent}");
            assert_eq!(format!("{sent};\n"), statement);
        }
    }

    #[test]
    fn terminator_repair_always_leaves_a_trigger_installed() {
        assert!(terminator_repair_ddl("dw_child_summary_unknown").is_none());
        for definition in definitions() {
            let name = definition.name.clone();
            let shadow = shadow_name(&name);
            let steps = terminator_repair_ddl(&name).unwrap();
            // Before the steps only the original is installed. After each
            // step the original or the shadow still is.
            let mut installed = vec![name.clone()];
            for (index, step) in steps.iter().enumerate() {
                assert!(!step.ends_with(';'), "{step}");
                if let Some(dropped) = step.strip_prefix("DROP TRIGGER ") {
                    installed.retain(|trigger| trigger != dropped);
                } else {
                    let created = step.strip_prefix("CREATE TRIGGER ").unwrap().split(' ').next().unwrap();
                    assert!(step.ends_with(&format!(" {}", definition.action)), "{step}");
                    installed.push(created.to_owned());
                }
                assert!(!installed.is_empty(), "{step}");
                // An interruption after this step is finished exactly.
                let mut resumed = installed.clone();
                for statement in interrupted_repair_ddl(&installed) {
                    if let Some(dropped) = statement.strip_prefix("DROP TRIGGER ") {
                        resumed.retain(|trigger| trigger != dropped);
                    } else {
                        assert!(statement.contains(&format!("PRECEDES {shadow} ")), "{statement}");
                        resumed.push(name.clone());
                    }
                    assert!(!resumed.is_empty());
                }
                assert_eq!(resumed, [name.clone()], "after step {index}");
            }
            assert_eq!(installed, [name.clone()]);
            // The re-created original's stored body is exactly the compiled one.
            assert_eq!(steps[2], format!("CREATE TRIGGER {name} AFTER {} ON {} FOR EACH ROW PRECEDES {shadow} {}",
                definition.event, definition.table, definition.action));
        }
        assert!(interrupted_repair_ddl(&[definitions()[0].name.clone()]).is_empty());
    }
}
