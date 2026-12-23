//! MySQL/MariaDB initialization and ownership checks for the native runtime.
//! DDL implicitly commits: only unchanged native initialization can resume.
use super::{Result, refuse, schema_upgrade::{DEVELOPMENT_ENGINE, Marker, Previous, UPGRADING_ENGINE, VERSION}};
use axum::http::StatusCode;
use sqlx::{
    AssertSqlSafe, Connection, Executor, MySqlConnection, MySqlPool, Row, SqlSafeStr,
    migrate::{Migration, MigrationType, Migrator},
    mysql::{MySqlConnectOptions, MySqlPoolOptions},
};
use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

/// Each table's name and its `SHOW CREATE TABLE` text.
type Catalog = BTreeMap<String, String>;
const MARKER_TABLE: &str = "dw_server_schema";
pub const MARKER_SQL: &str = "CREATE TABLE dw_server_schema (engine VARCHAR(64) NOT NULL PRIMARY KEY,version BIGINT NOT NULL,bootstrap_checksum VARBINARY(48) NOT NULL) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin";
pub const LEDGER_SQL: &str ="CREATE TABLE IF NOT EXISTS _sqlx_migrations (version BIGINT PRIMARY KEY,description TEXT NOT NULL,installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,success BOOLEAN NOT NULL,checksum BLOB NOT NULL,execution_time BIGINT NOT NULL) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci";

/// What Server 3.59.0 to 3.75.1 kept to speed up large groups of children: a
/// table, a view and a function that described the triggers, and three
/// triggers on each of these tables (#2129).
const CHILD_SUMMARY_TABLE: &str = "dw_child_summary_checkpoints";
const CHILD_SUMMARY_PREFIX: &str = "dw_child_summary_";
/// The name of both the view and the function.
const CHILD_SUMMARY_CATALOG: &str = "dw_child_summary_catalog";
const CHILD_SUMMARY_WATCHED: [&str; 9] = ["history", "wait", "call", "link", "task", "failure", "signal", "current", "summary"];

#[derive(Clone, Copy)]
pub(super) enum Flavor {
    MySql,
    MariaDb,
}
impl Flavor {
    pub(super) async fn detect(connection: &mut MySqlConnection) -> Result<Self> {
        let version: String = sqlx::query_scalar("SELECT VERSION()")
            .fetch_one(connection)
            .await?;
        Ok(if version.contains("MariaDB") {
            Self::MariaDb
        } else {
            Self::MySql
        })
    }
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::MySql => "mysql",
            Self::MariaDb => "mariadb",
        }
    }
    fn migrator(self) -> &'static Migrator {
        static MYSQL: OnceLock<Migrator> = OnceLock::new();
        static MARIA: OnceLock<Migrator> = OnceLock::new();
        let (slot, sql) = match self {
            Self::MySql => (&MYSQL, include_str!("../../migrations/mysql/schema.sql")),
            Self::MariaDb => (&MARIA, include_str!("../../migrations/mariadb/schema.sql")),
        };
        slot.get_or_init(|| {
            let mut migrations = Migrator::with_migrations(vec![Migration::new(
                VERSION, "complete schema".into(), MigrationType::Simple, sql.into_sql_str(), false,
            )]);
            migrations.set_locking(false);
            migrations
        })
    }
    fn migration(self) -> &'static Migration {
        self.migrator().iter().next().expect("one MySQL migration")
    }
    fn checksum(self) -> &'static [u8] {
        self.migration().checksum.as_ref()
    }
    /// The tables of the complete schema. Its statements are what the
    /// database prints for them.
    fn expected(self) -> Catalog {
        self.migration().sql.as_ref().split("CREATE TABLE IF NOT EXISTS `").skip(1).map(|statement| {
            let name = statement.split('`').next().unwrap_or_default();
            let end = statement.rfind(';').unwrap_or(statement.len());
            (name.to_owned(), canonical(&format!("CREATE TABLE `{}", &statement[..end])))
        }).collect()
    }
    /// The schema of Server 3.59.0 to 3.75.1.
    fn previous(self) -> &'static Previous {
        match self {
            Self::MySql => &Previous {
                version: 33,
                checksum: "8cf9d50b4a1cf222020d80ec4af5fd207c4ada98e9b4d5051799773096ac388222ab6f1f5dae97f07567670c25ec28a3",
            },
            Self::MariaDb => &Previous {
                version: 32,
                checksum: "1c921dd8ff67c9c068d2dcb7c98471f05e6d9f88b5416d267680334c1bf56555a8f9853ab8f45c99e44e03103db7bf89",
            },
        }
    }
    /// The tables of the previous schema. An upgrade checks them before its
    /// first change, because no change can be taken back here.
    fn previous_catalog(self) -> Result<Catalog> {
        let rows: Vec<(String, String)> = serde_json::from_str(match self {
            Self::MySql => include_str!("../../migrations/mysql/0033_catalog.json"),
            Self::MariaDb => include_str!("../../migrations/mariadb/0032_catalog.json"),
        })?;
        Ok(rows.into_iter().map(|(name, ddl)| (name, canonical(&ddl))).collect())
    }
}

/// The database user lacks a right on triggers, routines, views or tables.
/// 1419: binary logging without SUPER or trusted function creators.
fn missing_right(error: &sqlx::Error) -> bool {
    database_error(error).is_some_and(|number| matches!(number, 1044 | 1142 | 1227 | 1370 | 1419))
}

fn database_error(error: &sqlx::Error) -> Option<u16> {
    Some(error.as_database_error()?.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()?.number())
}

fn options(options: MySqlConnectOptions) -> MySqlConnectOptions {
    options
        .charset("utf8mb4")
        .collation("utf8mb4_unicode_ci")
        .timezone(Some("+00:00".into()))
}
pub(super) async fn configure(connection: &mut MySqlConnection) -> Result<()> {
    sqlx::query("SET sql_quote_show_create=1,lock_wait_timeout=5,innodb_lock_wait_timeout=5")
        .execute(connection)
        .await?;
    Ok(())
}

fn table_sql(prefix: &str, table: &str, suffix: &str) -> Result<AssertSqlSafe<String>> {
    if table.is_empty()
        || !table
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            "native_schema_catalog_mismatch",
        ));
    }
    // Only database-owned ASCII identifiers are interpolated, quoted. All
    // request data in the execution runtime continues to use bound parameters.
    Ok(AssertSqlSafe(format!("{prefix}`{table}`{suffix}")))
}

/// `CHARACTER SET x COLLATE x_…` and `COLLATE x_…` define the same column,
/// because a collation names its character set. MySQL prints the longer form
/// for columns restored from a dump and the shorter one for the same columns
/// as PHP's migrations created them, so catalogs compare the shorter form.
pub(super) fn canonical(sql: &str) -> String {
    const CHARSET: &str = " CHARACTER SET ";
    let mut result = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find(CHARSET) {
        let after = &rest[at + CHARSET.len()..];
        let length = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let (charset, tail) = after.split_at(length);
        if length > 0
            && tail
                .strip_prefix(" COLLATE ")
                .is_some_and(|collation| {
                    collation.starts_with(charset) && collation[length..].starts_with('_')
                })
        {
            result.push_str(&rest[..at]);
        } else {
            result.push_str(&rest[..at + CHARSET.len() + length]);
        }
        rest = tail;
    }
    result.push_str(rest);
    result
}

pub fn definition(sql: String) -> String {
    let Some(footer) = sql.rfind(") ENGINE=") else {
        return sql;
    };
    let Some(relative) = sql[footer..].find(" AUTO_INCREMENT=") else {
        return sql;
    };
    let start = footer + relative;
    if sql[footer..]
        .find(" COMMENT=")
        .is_some_and(|comment| footer + comment < start)
    {
        return sql;
    }
    let mut end = start + " AUTO_INCREMENT=".len();
    while sql.as_bytes().get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    format!("{}{}", &sql[..start], &sql[end..])
}

async fn table_names(connection: &mut MySqlConnection) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_TYPE='BASE TABLE' ORDER BY TABLE_NAME")
        .fetch_all(connection).await?)
}

/// The names of all views, routines, events and triggers that the user may
/// see. This Server has none of its own.
async fn stored_code(connection: &mut MySqlConnection) -> Result<Vec<String>> {
    // A trigger always lives in its table's schema. MariaDB looks up only
    // EVENT_OBJECT_SCHEMA; filtering on TRIGGER_SCHEMA read every database's
    // tables and waited behind other databases' DDL (Server #1204).
    let mut names = Vec::new();
    for sql in [
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_TYPE<>'BASE TABLE'",
        "SELECT ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA=DATABASE()",
        "SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA=DATABASE()",
        "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE()",
    ] {
        names.extend(sqlx::query_scalar::<_, String>(sql).fetch_all(&mut *connection).await?);
    }
    names.sort();
    Ok(names)
}

/// The stored code that must not be in a current database: all but what
/// [`remove`] may have left.
async fn foreign_code(connection: &mut MySqlConnection) -> Result<Vec<String>> {
    Ok(stored_code(connection).await?.into_iter().filter(|name| name != CHILD_SUMMARY_CATALOG).collect())
}

async fn catalog(connection: &mut MySqlConnection) -> Result<Catalog> {
    let mut result = Catalog::new();
    for name in table_names(connection).await? {
        let row = sqlx::query(table_sql("SHOW CREATE TABLE ", &name, "")?)
            .fetch_one(&mut *connection)
            .await?;
        result.insert(name, canonical(&definition(row.try_get(1)?)));
    }
    Ok(result)
}

fn mismatch() -> super::RuntimeError {
    refuse(StatusCode::CONFLICT, "native_schema_catalog_mismatch")
}

/// Whether the database has no table, view or stored code at all.
async fn empty(connection: &mut MySqlConnection) -> Result<bool> {
    Ok(table_names(connection).await?.is_empty() && stored_code(connection).await?.is_empty())
}

/// Whether the database has the marker of this Server. Anything else that
/// isn't empty is refused.
async fn marked(connection: &mut MySqlConnection) -> Result<bool> {
    let tables = table_names(connection).await?;
    if tables.iter().any(|name| name == MARKER_TABLE) {
        return Ok(true);
    }
    if tables.is_empty() && stored_code(connection).await?.is_empty() {
        return Ok(false);
    }
    Err(super::schema_upgrade::not_ours(tables.iter().any(|name| name == "workflow_runs")))
}

async fn initialized(connection: &mut MySqlConnection) -> Result<()> {
    match marked(connection).await? {
        true => Ok(()),
        false => Err(refuse(StatusCode::CONFLICT, "native_schema_not_initialized")),
    }
}

async fn markers(connection: &mut MySqlConnection) -> Result<Vec<(String, i64, Vec<u8>)>> {
    Ok(sqlx::query_as("SELECT engine,version,bootstrap_checksum FROM dw_server_schema").fetch_all(connection).await?)
}

/// The recorded migrations; none without the table for them.
async fn applied(connection: &mut MySqlConnection) -> Result<Vec<(i64, bool, Vec<u8>)>> {
    match sqlx::query_as("SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version").fetch_all(connection).await {
        Err(error) if database_error(&error) == Some(1146) => Ok(Vec::new()),
        rows => Ok(rows?),
    }
}

fn marker_of(markers: &[(String, i64, Vec<u8>)], flavor: Flavor) -> Result<Marker> {
    let names: Vec<(String, i64)> = markers.iter().map(|(engine, version, _)| (engine.clone(), *version)).collect();
    Marker::of(&names, flavor.previous())
}

async fn history(connection: &mut MySqlConnection, flavor: Flavor) -> Result<()> {
    let markers = markers(connection).await?;
    marker_of(&markers, flavor)?.current()?;
    if markers[0].2 != flavor.checksum() {
        return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
    }
    super::schema_upgrade::recorded(&applied(connection).await?, flavor.migration())
}

pub(super) async fn verify_history(connection: &mut MySqlConnection) -> Result<()> {
    let flavor = Flavor::detect(connection).await?;
    history(connection, flavor).await?;
    match foreign_code(connection).await?.is_empty() {
        true => Ok(()),
        false => Err(mismatch()),
    }
}

pub(super) async fn verify(connection: &mut MySqlConnection, flavor: Flavor) -> Result<()> {
    initialized(connection).await?;
    history(connection, flavor).await?;
    if !foreign_code(connection).await?.is_empty() || catalog(connection).await? != flavor.expected() {
        return Err(mismatch());
    }
    Ok(())
}

/// Checks an interrupted first start: every table is one of this Server's and
/// empty. Returns whether its migration is recorded, and as complete.
async fn verify_initializing(
    connection: &mut MySqlConnection,
    flavor: Flavor,
) -> Result<Option<bool>> {
    let actual = catalog(connection).await?;
    let expected = flavor.expected();
    // A partial bootstrap may contain only exact compiled relations. Never
    // repair a changed table/index/default, adopt rows, or erase unknown history.
    if !stored_code(connection).await?.is_empty() || actual.iter().any(|(name, ddl)| expected.get(name) != Some(ddl)) {
        return Err(mismatch());
    }
    if !matches!(markers(connection).await?.as_slice(), [(_, version, checksum)] if *version == VERSION && checksum == flavor.checksum()) {
        return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
    }
    let applied = match applied(connection).await?.as_slice() {
        [] => None,
        [(version, success, checksum)] if *version == VERSION && checksum == flavor.checksum() => Some(*success),
        _ => return Err(refuse(StatusCode::CONFLICT, "native_migration_history_mismatch")),
    };
    for name in actual.keys() {
        if matches!(name.as_str(), MARKER_TABLE | "_sqlx_migrations") {
            continue;
        }
        let occupied: bool = sqlx::query_scalar(table_sql(
            "SELECT EXISTS(SELECT 1 FROM ",
            name,
            " LIMIT 1)",
        )?)
        .fetch_one(&mut *connection)
        .await?;
        if occupied {
            return Err(refuse(
                StatusCode::CONFLICT,
                "native_initialization_contains_data",
            ));
        }
    }
    Ok(applied)
}

async fn preflight(connection: &mut MySqlConnection, flavor: Flavor) -> Result<()> {
    if !marked(connection).await? {
        return Ok(());
    }
    let markers = markers(connection).await?;
    match markers.as_slice() {
        // Another node is between creating the marker table and recording its
        // marker (DDL commits on its own). Its bootstrap lock decides the rest.
        [] if table_names(connection).await? == [MARKER_TABLE] => Ok(()),
        [(engine, ..)] if engine == "rust-initializing" => verify_initializing(connection, flavor).await.map(|_| ()),
        _ => verify(connection, flavor).await,
    }
}

/// Server #2109: a run that no worker could replay is tried again by itself
/// now. Of the runs that are blocked, one task each becomes an open one: one
/// that runs the workflow, before an update's.
const OPEN_BLOCKED_TASKS: &str = "UPDATE workflow_tasks SET status='ready',blocked_since=COALESCE(updated_at,leased_at,created_at),
    available_at=UTC_TIMESTAMP(6)+INTERVAL 1 MINUTE,ready_origin_at=UTC_TIMESTAMP(6),
    leased_at=NULL,lease_owner=NULL,lease_expires_at=NULL,repair_available_at=NULL
WHERE id IN (
    SELECT id FROM (
        SELECT t.id AS id,ROW_NUMBER() OVER (PARTITION BY t.workflow_run_id ORDER BY CASE WHEN NULLIF(JSON_UNQUOTE(JSON_EXTRACT(t.payload,'$.workflow_update_id')),'null') IS NULL THEN 0 ELSE 1 END,t.available_at,t.created_at,t.id) AS place
        FROM workflow_tasks t JOIN workflow_runs r ON r.id=t.workflow_run_id
        WHERE t.task_type='workflow' AND t.status='failed' AND JSON_UNQUOTE(JSON_EXTRACT(t.payload,'$.replay_blocked'))='true' AND r.status IN ('pending','running','waiting')
            AND NOT EXISTS (SELECT 1 FROM workflow_tasks o WHERE o.workflow_run_id=t.workflow_run_id AND o.task_type='workflow' AND o.status IN ('ready','leased') AND NULLIF(JSON_UNQUOTE(JSON_EXTRACT(o.payload,'$.workflow_update_id')),'null') IS NULL)
    ) blocked WHERE place=1
)";

const BLOCKED_SINCE: &str = "`blocked_since`";

/// The indexes that no query needs (Server #2118), by table. Each change of a
/// summary or a task had to write them.
const UNUSED_INDEXES: [(&str, &[&str]); 2] = [
    ("workflow_run_summaries", &[
        "wfrs_decl_contract_source_idx", "wfrs_decl_entry_mode_idx", "wfrs_namespace_sort_idx",
        "workflow_run_summaries_archive_command_id_index", "workflow_run_summaries_archived_at_index",
        "workflow_run_summaries_business_key_index", "workflow_run_summaries_is_current_run_index",
        "workflow_run_summaries_namespace_index", "workflow_run_summaries_repair_attention_index",
        "workflow_run_summaries_repair_blocked_reason_index", "workflow_run_summaries_sort_key_index",
        "workflow_run_summaries_sort_order_index", "workflow_run_summaries_status_bucket_index",
        "workflow_run_summaries_status_bucket_started_at_index",
    ]),
    ("workflow_tasks", &[
        "workflow_tasks_dispatch_order_index", "workflow_tasks_prom_metrics_queue_idx",
        "workflow_tasks_sticky_claimed_at_index", "workflow_tasks_sticky_replay_mode_index",
        "workflow_tasks_sticky_until_index", "workflow_tasks_sticky_worker_id_index",
        "workflow_tasks_workflow_run_id_index",
    ]),
];

/// The statements that change the schema, each with the errors for a change
/// that is already made. They remove [`CHILD_SUMMARY_TABLE`] and its triggers,
/// the table after them: a trigger without it would make every write to the
/// trigger's table fail.
fn changes() -> Vec<(String, &'static [u16])> {
    let mut statements = Vec::new();
    // 3.75.1 and older replaced a trigger by way of a second one, `_repair`.
    for suffix in ["", "_repair"] {
        for table in CHILD_SUMMARY_WATCHED {
            for event in ["insert", "update", "delete"] {
                statements.push((format!("DROP TRIGGER {CHILD_SUMMARY_PREFIX}{table}_{event}{suffix}"), &[1360][..]));
            }
        }
    }
    statements.push((format!("DROP TABLE IF EXISTS {CHILD_SUMMARY_TABLE}"), &[]));
    // An interruption leaves each statement's table as it was or as it has to
    // be after it.
    for (table, indexes) in UNUSED_INDEXES {
        let parts: Vec<String> = indexes.iter().map(|index| format!("DROP INDEX {index}")).collect();
        statements.push((format!("ALTER TABLE {table} {}", parts.join(",")), &[1091]));
    }
    // On its own, because MySQL and MariaDB then change only the table's
    // description. Together with the indexes, they copy the whole table.
    statements.push((format!("ALTER TABLE workflow_tasks ADD COLUMN {BLOCKED_SINCE} datetime(6) DEFAULT NULL"), &[1060]));
    statements
}

/// Moves the marker from one state of the previous schema to another.
async fn mark(connection: &mut MySqlConnection, flavor: Flavor, from: &str, to: &str) -> Result<()> {
    let moved = sqlx::query("UPDATE dw_server_schema SET engine=? WHERE engine=? AND version=?")
        .bind(to).bind(from).bind(flavor.previous().version).execute(connection).await?;
    match moved.rows_affected() {
        1 => Ok(()),
        _ => Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema")),
    }
}

/// Everything that an upgrade checks before its first change. Returns whether
/// it goes on after an interrupted one.
async fn recognise_previous(connection: &mut MySqlConnection, flavor: Flavor) -> Result<bool> {
    let previous = flavor.previous();
    let markers = markers(connection).await?;
    let resumed = matches!(markers.as_slice(), [(engine, version, _)] if engine == UPGRADING_ENGINE && *version == previous.version);
    if !resumed {
        marker_of(&markers, flavor)?;
    }
    previous.recorded(&[(previous.version, true, markers[0].2.clone())])?;
    previous.recorded(&applied(connection).await?)?;
    let mut expected = flavor.previous_catalog()?;
    let actual = catalog(connection).await?;
    if resumed && !actual.contains_key(CHILD_SUMMARY_TABLE) {
        expected.remove(CHILD_SUMMARY_TABLE);
        let changed = flavor.expected();
        for (table, _) in UNUSED_INDEXES {
            // The column comes after the indexes, so it can still be missing.
            let without_column = |ddl: &String| ddl.lines().filter(|line| !line.contains(BLOCKED_SINCE)).collect::<Vec<_>>().join("\n");
            if let (Some(found), Some(new)) = (actual.get(table), changed.get(table))
                && (found == new || *found == without_column(new))
            {
                expected.insert(table.to_owned(), found.clone());
            }
        }
    }
    if actual != expected || stored_code(connection).await?.iter().any(|name| !name.starts_with(CHILD_SUMMARY_PREFIX)) {
        return Err(mismatch());
    }
    Ok(resumed)
}

/// Makes [`changes`], and removes the stored code that this schema no longer
/// has.
async fn change(connection: &mut MySqlConnection, flavor: Flavor, mut changed: bool) -> Result<()> {
    for (statement, done) in changes() {
        match connection.execute(AssertSqlSafe(statement)).await {
            Ok(_) => changed = true,
            Err(error) if database_error(&error).is_some_and(|number| done.contains(&number)) => {}
            Err(error) if missing_right(&error) => {
                // Nothing has changed yet, so the former version still runs.
                if !changed {
                    mark(connection, flavor, UPGRADING_ENGINE, DEVELOPMENT_ENGINE).await?;
                }
                return Err(refuse(StatusCode::CONFLICT, "native_schema_upgrade_rights_required"));
            }
            Err(error) => return Err(error.into()),
        }
    }
    // MySQL lets only an administrator drop what belongs to an administrator,
    // for example if the Server once ran as `root`. Nothing uses these two, so
    // they may stay. The view goes first: it reads the function.
    if stored_code(connection).await?.iter().any(|name| name == CHILD_SUMMARY_CATALOG) {
        for kind in ["VIEW", "FUNCTION"] {
            match connection.execute(AssertSqlSafe(format!("DROP {kind} IF EXISTS {CHILD_SUMMARY_CATALOG}"))).await {
                Ok(_) => {}
                Err(error) if missing_right(&error) => {
                    eprintln!(
                        "This user may not remove the view and the function {CHILD_SUMMARY_CATALOG}. The Server doesn't use them, and they can stay. \
                         An administrator can remove them with: DROP VIEW IF EXISTS {CHILD_SUMMARY_CATALOG}; DROP FUNCTION IF EXISTS {CHILD_SUMMARY_CATALOG};"
                    );
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

/// Upgrades the previous schema to this one under the bootstrap named lock.
/// DDL commits on its own here, so the marker first moves to
/// `rust-upgrading`, which keeps every Server out, and a rerun goes on from
/// whatever the interrupted run left. Returns the backend and the version
/// found; a current database is only verified.
pub(super) async fn upgrade(connect_options: MySqlConnectOptions) -> Result<(&'static str, i64)> {
    let mut connection = MySqlConnection::connect_with(&options(connect_options)).await?;
    let result = async {
        configure(&mut connection).await?;
        let locked: Option<i64> = sqlx::query_scalar("SELECT GET_LOCK(CONCAT('dw-native-bootstrap:',SHA1(DATABASE())),60)")
            .fetch_one(&mut connection)
            .await?;
        if locked != Some(1) {
            return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "native_initialization_busy"));
        }
        let flavor = Flavor::detect(&mut connection).await?;
        initialized(&mut connection).await?;
        if matches!(marker_of(&markers(&mut connection).await?, flavor), Ok(Marker::Current)) {
            verify(&mut connection, flavor).await?;
            return Ok((flavor.name(), VERSION));
        }
        let resumed = recognise_previous(&mut connection, flavor).await?;
        if !resumed {
            mark(&mut connection, flavor, DEVELOPMENT_ENGINE, UPGRADING_ENGINE).await?;
        }
        change(&mut connection, flavor, resumed).await?;
        if catalog(&mut connection).await? != flavor.expected() {
            return Err(mismatch());
        }
        let migration = flavor.migration();
        let mut tx = connection.begin().await?;
        sqlx::query(OPEN_BLOCKED_TASKS).execute(&mut *tx).await?;
        // The first maintenance pass writes the summary of every open run (#2069).
        sqlx::query("INSERT INTO dw_run_summary_outbox(run_id) SELECT id FROM workflow_runs WHERE closed_at IS NULL")
            .execute(&mut *tx).await?;
        sqlx::query("UPDATE _sqlx_migrations SET version=?,description=?,checksum=?")
            .bind(migration.version).bind(migration.description.as_ref()).bind(migration.checksum.as_ref())
            .execute(&mut *tx).await?;
        let marked = sqlx::query("UPDATE dw_server_schema SET engine=?,version=?,bootstrap_checksum=? WHERE engine=?")
            .bind(DEVELOPMENT_ENGINE).bind(VERSION).bind(flavor.checksum()).bind(UPGRADING_ENGINE)
            .execute(&mut *tx).await?;
        if marked.rows_affected() != 1 {
            return Err(refuse(StatusCode::CONFLICT, "unsupported_rust_schema"));
        }
        tx.commit().await?;
        verify(&mut connection, flavor).await?;
        Ok::<_, super::RuntimeError>((flavor.name(), flavor.previous().version))
    }
    .await;
    // Named locks are session scoped, including on errors/process death.
    connection.close().await?;
    result
}

pub struct MySqlStorage {
    pool: MySqlPool,
}

fn runtime_pool_options() -> MySqlPoolOptions {
    runtime_pool_options_within(super::backend::ReplyBounds::RUNTIME)
}

/// [`runtime_pool_options`] with explicit reply bounds (tests shorten them).
/// A new connection starts with the statement reply bound and a released
/// one waits for the session reset and SQLx's release ping only up to the
/// release bound, then is discarded (Server #1368).
pub(super) fn runtime_pool_options_within(bounds: super::backend::ReplyBounds) -> MySqlPoolOptions {
    super::backend::test_idle_connections_within(MySqlPoolOptions::new(), bounds)
        .max_connections(crate::statement_cache::REQUEST_CONNECTIONS)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.statement));
                sqlx::query("SET lock_wait_timeout=5,innodb_lock_wait_timeout=5")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .after_release(move |connection, _| {
            Box::pin(async move {
                connection.set_reply_timeout(Some(bounds.release));
                // A cancelled BEGIN can leave a physical transaction open
                // before SQLx increments its logical transaction depth. Drain
                // pending replies, then reset the session before pool reuse
                // unless it is known to be idle outside a transaction. The
                // released connection keeps its pool slot until this hook
                // returns, so an unneeded reset round trip kept the slot busy
                // for a whole database stall (Server #1204). After an error
                // reply the status is not known, so the session is reset; a
                // half-read statement prepare cannot be drained and fails the
                // hook. SQLx closes the connection if this hook fails.
                tokio::time::timeout(Duration::from_secs(5), async {
                    connection.read_pending_replies().await?;
                    if !connection.is_idle_outside_transaction() {
                        connection.execute("ROLLBACK").await?;
                    }
                    Ok::<_, sqlx::Error>(())
                })
                .await
                .map_err(|_| {
                    sqlx::Error::Protocol("native MySQL pool reset deadline exceeded".into())
                })??;
                Ok(true)
            })
        })
}

impl MySqlStorage {
    pub(super) fn into_pool(self) -> MySqlPool {
        self.pool
    }
    /// Opens the database for a Server. Creates its tables on the first start,
    /// and upgrades those of the schema before this one.
    pub async fn open(connect_options: MySqlConnectOptions) -> Result<Self> {
        let connect_options = options(connect_options);
        let mut read = MySqlConnection::connect_with(&connect_options).await?;
        let result = async {
            configure(&mut read).await?;
            let flavor = Flavor::detect(&mut read).await?;
            let mut tx = read.begin_with("START TRANSACTION READ ONLY").await?;
            preflight(&mut tx, flavor).await?;
            tx.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        read.close().await?;
        if super::schema_upgrade::needed(&result) {
            super::schema_upgrade::upgraded_at_start(upgrade(connect_options.clone()).await?.1);
        } else {
            result?;
        }
        let mut connection = MySqlConnection::connect_with(&connect_options).await?;
        let result=async {
            configure(&mut connection).await?;
            let locked:Option<i64>=sqlx::query_scalar("SELECT GET_LOCK(CONCAT('dw-native-bootstrap:',SHA1(DATABASE())),60)").fetch_one(&mut connection).await?;
            if locked!=Some(1) {return Err(refuse(StatusCode::SERVICE_UNAVAILABLE,"native_initialization_busy"));}
            let flavor=Flavor::detect(&mut connection).await?;
            preflight(&mut connection,flavor).await?;
            if empty(&mut connection).await? {
                connection.execute(MARKER_SQL).await?;
            }
            // A node killed between creating the marker table and recording its
            // marker leaves the table empty. Preflight accepted that state only
            // when nothing else exists yet.
            let marked:i64=sqlx::query_scalar("SELECT COUNT(*) FROM dw_server_schema").fetch_one(&mut connection).await?;
            if marked==0 {
                sqlx::query("INSERT INTO dw_server_schema(engine,version,bootstrap_checksum) VALUES ('rust-initializing',?,?)").bind(VERSION).bind(flavor.checksum()).execute(&mut connection).await?;
            }
            let engine:String=sqlx::query_scalar("SELECT engine FROM dw_server_schema").fetch_one(&mut connection).await?;
            if engine=="rust-initializing" {
                let applied=verify_initializing(&mut connection,flavor).await?;
                connection.execute(LEDGER_SQL).await?;
                if applied!=Some(true) {
                    // Journaled as SQLx does, dirty first, since the DDL commits
                    // implicitly. A dirty journal resumes only after the exact
                    // partial catalog, checksum and absence of application
                    // data were verified.
                    let migration=flavor.migration();
                    if applied.is_none() {
                        sqlx::query("INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time) VALUES (?,?,FALSE,?,-1)").bind(migration.version).bind(migration.description.as_ref()).bind(migration.checksum.as_ref()).execute(&mut connection).await?;
                    }
                    let started=std::time::Instant::now();
                    connection.execute(AssertSqlSafe(migration.sql.as_ref())).await?;
                    let elapsed=i64::try_from(started.elapsed().as_nanos()).unwrap_or(i64::MAX);
                    sqlx::query("UPDATE _sqlx_migrations SET success=TRUE,execution_time=? WHERE version=? AND checksum=? AND success=FALSE").bind(elapsed).bind(VERSION).bind(flavor.checksum()).execute(&mut connection).await?;
                }
                if catalog(&mut connection).await?!=flavor.expected() {return Err(mismatch());}
                let mut tx=connection.begin().await?;
                sqlx::query("UPDATE dw_server_schema SET engine='rust-development' WHERE engine='rust-initializing' AND version=? AND bootstrap_checksum=?").bind(VERSION).bind(flavor.checksum()).execute(&mut *tx).await?;
                tx.commit().await?;
            }
            verify(&mut connection,flavor).await?;
            Ok::<_,super::RuntimeError>(())
        }.await;
        // Named locks are session scoped, including on errors/process death.
        connection.close().await?;
        result?;
        let pool = runtime_pool_options().connect_with(connect_options).await?;
        // Server #1234: every session starts with the global packet limit.
        let packet: u64 = sqlx::query_scalar("SELECT CAST(@@max_allowed_packet AS UNSIGNED)").fetch_one(&pool).await?;
        super::payload_limits::record_database_packet(packet);
        Ok(Self { pool })
    }
    /// Open an initialized native database for an offline console command
    /// (Server #973). There is no bootstrap path: the pool's own connection
    /// must find the native marker and the exact schema, or the database is
    /// refused as it is. The check only reads, in one read-only transaction.
    pub(super) async fn open_existing(connect_options: MySqlConnectOptions) -> Result<MySqlPool> {
        let pool = runtime_pool_options()
            .max_connections(1)
            .connect_with(options(connect_options))
            .await?;
        let result = async {
            let mut connection = pool.acquire().await?;
            configure(&mut connection).await?;
            let flavor = Flavor::detect(&mut connection).await?;
            let mut tx = connection.begin_with("START TRANSACTION READ ONLY").await?;
            verify(&mut tx, flavor).await?;
            tx.rollback().await?;
            Ok::<_, super::RuntimeError>(())
        }
        .await;
        if let Err(error) = result {
            pool.close().await;
            return Err(error);
        }
        Ok(pool)
    }
    pub async fn check(connect_options: MySqlConnectOptions) -> Result<()> {
        let mut connection = MySqlConnection::connect_with(&options(connect_options)).await?;
        let result = async {
            configure(&mut connection).await?;
            let flavor = Flavor::detect(&mut connection).await?;
            let mut tx = connection.begin_with("START TRANSACTION READ ONLY").await?;
            verify(&mut tx, flavor).await?;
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
#[path = "mysql_pool_tests.rs"]
mod pool_tests;

#[cfg(test)]
#[path = "mysql_stall_tests.rs"]
mod stall_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use serde_json::{Value, json};
    use sqlx::{ConnectOptions, MySql, migrate::MigrateDatabase, types::Json};
    use std::{process::Command, str::FromStr};

    struct Database {
        options: MySqlConnectOptions,
        url: String,
    }
    impl Database {
        async fn new() -> Self {
            let url = std::env::var("DW_TEST_MYSQL_URL")
                .expect("Set DW_TEST_MYSQL_URL to an isolated create-database/create-user role");
            let name = format!("dw_schema_{}", ulid::Ulid::new().to_string().to_lowercase());
            let options = MySqlConnectOptions::from_str(&url).unwrap().database(&name);
            let url = options.to_url_lossy().to_string();
            MySql::create_database(&url).await.unwrap();
            // Serialize maintenance options before adding collation: SQLx 0.9
            // currently writes collation as a second charset URL parameter.
            Self {
                options: super::options(options),
                url,
            }
        }
        async fn connection(&self) -> MySqlConnection {
            MySqlConnection::connect_with(&self.options).await.unwrap()
        }
        async fn remove(self) {
            MySql::drop_database(&self.url).await.unwrap();
        }
    }
    fn refused<T>(result: Result<T>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            Err(error) => panic!("unexpected qualification error: {error}"),
            Ok(_) => panic!("unsafe database accepted"),
        }
    }
    async fn initializing(connection: &mut MySqlConnection, flavor: Flavor) {
        connection.execute(MARKER_SQL).await.unwrap();
        sqlx::query("INSERT INTO dw_server_schema VALUES ('rust-initializing',?,?)")
            .bind(VERSION)
            .bind(flavor.checksum())
            .execute(connection)
            .await
            .unwrap();
    }
    async fn partial(connection: &mut MySqlConnection, flavor: Flavor) {
        let migration = flavor.migrator().iter().next().unwrap();
        // This prefix ends immediately before the third PHP relation; both
        // first relations have been acknowledged by the real database.
        let sql = migration.sql.as_ref();
        let end = sql
            .find("CREATE TABLE IF NOT EXISTS `failed_jobs`")
            .unwrap();
        connection
            .execute(AssertSqlSafe(sql[..end].to_owned()))
            .await
            .unwrap();
        sqlx::query("SET FOREIGN_KEY_CHECKS=1")
            .execute(connection)
            .await
            .unwrap();
    }
    async fn dirty(connection: &mut MySqlConnection, flavor: Flavor) {
        connection.execute(LEDGER_SQL).await.unwrap();
        sqlx::query("INSERT INTO _sqlx_migrations VALUES (?, 'interrupted qualification', CURRENT_TIMESTAMP, FALSE, ?, -1)").bind(VERSION).bind(flavor.checksum()).execute(connection).await.unwrap();
    }

    #[test]
    fn restored_column_character_sets_compare_as_their_collation() {
        let created = "CREATE TABLE `t` (\n  `a` varchar(26) COLLATE utf8mb4_unicode_ci NOT NULL,\n  `b` char(8) COLLATE ascii_bin\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci";
        let restored = "CREATE TABLE `t` (\n  `a` varchar(26) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NOT NULL,\n  `b` char(8) CHARACTER SET ascii COLLATE ascii_bin\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci";
        assert_eq!(canonical(restored), created);
        assert_eq!(canonical(created), created);
        // Only a character set its collation names is redundant.
        for kept in [
            "`a` text CHARACTER SET utf8 COLLATE utf8mb4_bin",
            "`a` text CHARACTER SET utf8mb4",
            "`a` text CHARACTER SET latin1 COLLATE utf8mb4_bin",
            "`a` text COMMENT ' CHARACTER SET '",
        ] {
            assert_eq!(canonical(kept), kept);
        }
    }

    /// Server #1234: a statement over the server's `max_allowed_packet` is a
    /// size fact, not an outage. A completion that meets it is refused with a
    /// typed, non-retryable 413, never `503 storage_unavailable`.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_packet_overflow_is_a_typed_size_refusal() {
        let database = Database::new().await;
        let storage = MySqlStorage::open(database.options.clone()).await.unwrap();
        let pool = storage.into_pool();
        let packet: u64 = sqlx::query_scalar("SELECT CAST(@@max_allowed_packet AS UNSIGNED)").fetch_one(&pool).await.unwrap();
        assert_eq!(super::super::payload_limits::database_packet_bytes(), packet);
        if packet <= 128 * 1024 * 1024 {
            let oversized = "z".repeat(packet as usize + 1024);
            let error = sqlx::query_scalar::<_, i64>("SELECT CAST(LENGTH(?) AS SIGNED)").bind(oversized)
                .fetch_one(&pool).await.map_err(super::super::RuntimeError::from).unwrap_err();
            match super::super::payload_limits::packet_refusal(error) {
                super::super::RuntimeError::Protocol { status, response } => {
                    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
                    assert_eq!(response["reason"], "payload_too_large");
                    assert_eq!(response["limit_kind"], "database_max_allowed_packet");
                    assert_eq!(response["limit"], packet);
                }
                other => panic!("packet overflow was not a typed refusal: {other:?}"),
            }
        }
        // Other storage errors keep their own classification.
        let error = sqlx::query("SELECT * FROM dw_no_such_table").execute(&pool).await
            .map_err(super::super::RuntimeError::from).unwrap_err();
        assert!(matches!(super::super::payload_limits::packet_refusal(error), super::super::RuntimeError::Database(_)));
        pool.close().await;
        database.remove().await;
    }

    /// Server #1174: a runtime pool connection keeps a working set larger
    /// than SQLx's 100-entry default, so a statement is prepared once and
    /// never closed and prepared again. SQLx's default re-prepares all of it.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_runtime_statement_cache_holds_the_hot_path() {
        async fn status(connection: &mut MySqlConnection, name: &'static str) -> i64 {
            // Text protocol: the probe itself is neither prepared nor cached.
            let row = connection.fetch_one(name).await.unwrap();
            sqlx::Row::get::<String, _>(&row, 1).parse().unwrap()
        }
        const PREPARED: &str = "SHOW SESSION STATUS LIKE 'Com_stmt_prepare'";
        const CLOSED: &str = "SHOW SESSION STATUS LIKE 'Com_stmt_close'";
        let db = Database::new().await;
        let capacity = crate::statement_cache::capacity(None, None).unwrap();
        let working_set: i64 = 180;
        assert!(working_set > 100 && working_set as usize <= capacity);
        let storage = MySqlStorage::open(db.options.clone().statement_cache_capacity(capacity)).await.unwrap();
        let pool = storage.into_pool();
        let mut connection = pool.acquire().await.unwrap();
        for pass in 0..2 {
            let (prepared, closed) = (status(&mut connection, PREPARED).await, status(&mut connection, CLOSED).await);
            for statement in 0..working_set {
                let sql = AssertSqlSafe(format!("SELECT ?+{statement}"));
                let value: i64 = sqlx::query_scalar(sql).bind(1_i64).fetch_one(&mut *connection).await.unwrap();
                assert_eq!(value, statement + 1);
            }
            let prepared = status(&mut connection, PREPARED).await - prepared;
            let closed = status(&mut connection, CLOSED).await - closed;
            assert_eq!((prepared, closed), (if pass == 0 { working_set } else { 0 }, 0), "pass {pass}");
        }
        drop(connection);
        pool.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_activity_completion_snapshot_skips_readback() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_activity_completion_without_readback().await;
        store.qualify_sticky_completion_statements().await;
        store.qualify_replay_clock_statements().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_poll_cache_single_statement_writes() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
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
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_carried_activity_polls() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        // Boxed: these qualifications' futures are large enough that, in a
        // debug test thread's default stack, one more poll frame overflowed.
        Box::pin(store.qualify_carried_activity_polls()).await;
        Box::pin(store.qualify_carried_workflow_polls()).await;
        Box::pin(store.qualify_workflow_completion_carriers()).await;
        Box::pin(store.qualify_retained_workflow_poll_keys()).await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_activity_deliveries() {
        let db = Database::new().await;
        let writer = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        let reader = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        Box::pin(writer.qualify_activity_deliveries(&reader)).await;
        reader.close().await;
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_poll_transaction_counts() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_workflow_poll_transactions().await;
        store.qualify_first_candidate_batch().await;
        store.qualify_same_run_offer_fence().await;
        store.qualify_claim_history_sequence().await;
        store.qualify_fenced_registration_reuse().await;
        store.qualify_poll_registration_reads().await;
        store.qualify_expired_binding_replaced_in_place().await;
        store.qualify_query_poll_transactions().await;
        store.qualify_task_offer_key_usage().await;
        store.qualify_exact_update_validation_claim().await;
        store.qualify_execution_offer_receipts().await;
        store.qualify_condition_clock_offer_refusal().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_describe_snapshot_under_repeatable_read_and_read_committed() {
        use super::super::{describe_snapshot_tests::reader_pool, store::Store};
        use std::sync::{Arc, atomic::AtomicUsize};
        let db = Database::new().await;
        let writer = Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        for level in ["SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                      "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"] {
            let checkouts = Arc::new(AtomicUsize::new(0));
            let pool = reader_pool(runtime_pool_options(),checkouts.clone())
                .connect_with(db.options.clone()).await.unwrap();
            pool.acquire().await.unwrap().execute(level).await.unwrap();
            let reader = Store::new(pool);
            if level.ends_with("READ COMMITTED") {
                reader.qualify_describe_snapshot(&writer,&checkouts,true).await;
            }
            reader.qualify_describe_snapshot(&writer,&checkouts,false).await;
            if level.ends_with("READ COMMITTED") {
                // The one-transaction override must leave the session intact.
                reader.qualify_describe_snapshot(&writer,&checkouts,true).await;
            }
            reader.close().await;
        }
        writer.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_transition_queue_preserves_reads_fifo_and_timeout_admission() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_transition_queue().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL transition queue qualification");
    }

    // Server #1683: run summaries projected after the transition commits on
    // this backend: byte-identical to the inline projection, repaired after
    // a crash between commit and projection, and applied only in version
    // order, with a deliberately broken guard caught.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_async_run_summary() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_async_run_summary().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL run summary qualification");
    }

    // Server #1683: group commit on this backend: every joinable kind in
    // one group, per-member fencing, a lost group retried alone, a member
    // needing its own transition retried behind its group, and wakes and
    // replies only after COMMIT.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_group_commit() {
        tokio::time::timeout(Duration::from_secs(180), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_group_commit().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL group commit qualification");
    }

    // Server #1181 (#1079 controls) on this backend: remembered history
    // follows every write and both savepoints rewind it, and a registration
    // replaced after a v2 continuation's admission declines it.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_continuation_v2_transition_state() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_remembered_history().await;
            // Server #1683: the run snapshot's invalidation rules.
            store.qualify_run_snapshot().await;
            store.qualify_v2_staged_group().await;
            store.qualify_v2_grouped_admission().await;
            store.close().await;
            let runtime = super::super::Runtime::open_mysql(db.options.clone(), "test-token".into()).await.unwrap();
            super::super::execution::continuation_atomic_tests::qualify_registration_replaced_after_admission(&runtime).await;
            runtime.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL v2 transition-state qualification");
    }

    // Server #1683: a v2 step's statements, savepoints included, do not
    // depend on the history length on this backend either.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_v2_step_statements() {
        tokio::time::timeout(Duration::from_secs(120), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            Box::pin(store.qualify_v2_statement_counts()).await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL v2 step statement qualification");
    }

    // Server #1683: held history polls share one timed read on this backend.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_shared_history_reads() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_shared_history_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL shared history read qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_commit_handoff_and_history_allocation() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_commit_handoff().await;
            store.qualify_history_sequence_allocation().await;
            store.qualify_local_write_batches().await;
            store.qualify_authored_sequence_reads().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL commit/sequence qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_sweep_expiry_and_batch_bounds() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_sweeps().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_mysql_candidates_use_ordered_status_ranges() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let db = Database::new().await;
            let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
            store.qualify_mysql_candidate_ranges().await;
            store.close().await;
            db.remove().await;
        }).await.expect("bounded MySQL ordered candidate qualification");
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_list_status_filters_seek_the_status_index() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_list_status_filters().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_maintenance_scans_seek_open_work_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_maintenance_scan_plans().await;
        store.close().await;
        db.remove().await;
    }

    // Server #1898: the periodic service-call recovery seeks the open status,
    // not the retained query and update calls.
    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_service_call_recovery_seeks_open_calls_only() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_service_call_recovery_plan().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_poll_query_plan_bounds() {
        let db = Database::new().await;
        let store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_poll_query_plans().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_ready_age_origins_and_committed_poll_answers() {
        let db=Database::new().await;
        let mut store=super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_ready_age().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_schedule_list_complete_summary_and_join_plans() {
        let db=Database::new().await;
        let store=super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_schedule_list_summary().await;
        store.qualify_schedule_dispatch_summary().await;
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_schedule_creation_keeps_original_audit_and_unsigned_counters() {
        use super::super::{schedules, store::Store};
        use crate::codec::{Value as Payload, ValueCodec};
        let db = Database::new().await;
        let store = Store::new(
            MySqlStorage::open(db.options.clone())
                .await
                .unwrap()
                .into_pool(),
        );
        let input = ValueCodec::new()
            .unwrap()
            .encode(&Payload::Array(vec![Payload::Long(9007199254740993)]))
            .unwrap();
        let definition = schedules::definition(&json!({"schedule_id":"schedule-storage-audit",
            "spec":{"intervals":[{"every":"P1D"}],"timezone":"UTC"},
            "action":{"workflow_type":"echo","task_queue":"test","input":{"codec":"avro","blob":input},
                "execution_timeout_seconds":3600,"run_timeout_seconds":600},
            "overlap_policy":"skip","jitter_seconds":0})).unwrap();
        // This isolated synthetic test surfaces typed-driver failures which
        // the public HTTP boundary correctly redacts as storage_unavailable.
        store
            .create_schedule(definition, json!({"test":"schedule admission"}), json!({}))
            .await
            .unwrap();
        let history = store
            .schedule_history("schedule-storage-audit", 0, 2)
            .await
            .unwrap();
        assert_eq!(history["events"].as_array().unwrap().len(), 1);
        assert_eq!(history["events"][0]["sequence"], 1);
        assert_eq!(
            history["events"][0]["payload"]["schedule"]["fires_count"],
            0
        );
        assert_eq!(
            store
                .describe_schedule("schedule-storage-audit")
                .await
                .unwrap()["fires_count"],
            0
        );
        store.close().await;
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_read_snapshot_hides_later_commits_and_refuses_writes() {
        let database = Database::new().await;
        let mut writer = database.connection().await;
        sqlx::query("CREATE TABLE snapshot_probe (id BIGINT PRIMARY KEY)")
            .execute(&mut writer)
            .await
            .unwrap();
        let mut reader = database.connection().await;
        let mut read = reader
            .begin_with(<MySql as super::super::backend::Backend>::READ_SNAPSHOT_BEGIN)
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

    /// Server #1057: a session below REPEATABLE READ. The ordinary snapshot
    /// begin keeps that level, so a later commit becomes visible inside it;
    /// the lock-free poll's begin fixes one snapshot for its transaction only.
    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_repeatable_snapshot_is_fixed_under_a_read_committed_session() {
        use super::super::backend::Backend;
        let database = Database::new().await;
        let mut writer = database.connection().await;
        sqlx::query("CREATE TABLE snapshot_probe (id BIGINT PRIMARY KEY)")
            .execute(&mut writer)
            .await
            .unwrap();
        let mut reader = database.connection().await;
        sqlx::query("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut reader)
            .await
            .unwrap();
        let count = "SELECT COUNT(*) FROM snapshot_probe";
        // Returns (first read, read after a concurrent commit) inside one
        // transaction begun with `begin`.
        async fn reads(reader: &mut MySqlConnection, writer: &mut MySqlConnection, begin: &'static str, id: i64) -> (i64, i64) {
            let mut read = reader.begin_with(begin).await.unwrap();
            let count = "SELECT COUNT(*) FROM snapshot_probe";
            let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
            sqlx::query("INSERT INTO snapshot_probe VALUES (?)").bind(id).execute(&mut *writer).await.unwrap();
            let during: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
            read.rollback().await.unwrap();
            (before, during)
        }
        // The predecessor's premise fails on this session: no fixed snapshot.
        assert_eq!(reads(&mut reader, &mut writer, MySql::READ_SNAPSHOT_BEGIN, 1).await, (0, 1));
        // The successor's begin fixes one, and it stays read-only.
        let mut read = reader.begin_with(MySql::REPEATABLE_READ_SNAPSHOT_BEGIN).await.unwrap();
        let before: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        sqlx::query("INSERT INTO snapshot_probe VALUES (2)").execute(&mut writer).await.unwrap();
        let during: i64 = sqlx::query_scalar(count).fetch_one(&mut *read).await.unwrap();
        assert_eq!((before, during), (1, 1), "the later commit stays invisible to the fixed snapshot");
        assert!(sqlx::query("INSERT INTO snapshot_probe VALUES (3)").execute(&mut *read).await.is_err());
        read.rollback().await.unwrap();
        // The level was for that transaction only: the session is still
        // READ COMMITTED, so the ordinary begin sees later commits again.
        // (Rows 1 and 2 exist; the refused read-only insert added nothing.)
        assert_eq!(reads(&mut reader, &mut writer, MySql::READ_SNAPSHOT_BEGIN, 4).await, (2, 3));
        drop((reader, writer));
        database.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires the existing disposable mysql source suite"]
    async fn qualification_empty_query_poll_is_lock_free_only_when_proven() {
        let db = Database::new().await;
        let mut store = super::super::store::Store::new(MySqlStorage::open(db.options.clone()).await.unwrap().into_pool());
        store.qualify_empty_query_poll().await;
        store.close().await;
        db.remove().await;
    }

    /// Server #1204: the readiness and bootstrap catalog check reads this
    /// database's triggers only. MariaDB does not use `TRIGGER_SCHEMA` to
    /// select schemas, so filtering on it read every database's tables and
    /// waited behind DDL holding their metadata locks; `EVENT_OBJECT_SCHEMA`
    /// is the schema it does look up. Another database here holds a `DROP
    /// TABLE` that has taken one table and waits on a transaction's read of
    /// the other, as a test database drop waited in CI.
    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_catalog_check_does_not_wait_on_another_databases_ddl() {
        let db = Database::new().await;
        let storage = MySqlStorage::open(db.options.clone()).await.unwrap();
        let blocked = BlockedDrop::start().await;
        let pool = storage.into_pool();
        let mut connection = pool.acquire().await.unwrap();
        let started = std::time::Instant::now();
        // Well inside the pool session's own lock_wait_timeout (5 s), which
        // would otherwise end the old query's wait at the same moment.
        let checked = tokio::time::timeout(std::time::Duration::from_secs(2), verify_history(&mut *connection)).await;
        let elapsed = started.elapsed();
        blocked.release().await;
        checked.expect("the catalog check waited on another database's metadata lock").unwrap();
        assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        drop(connection);
        pool.close().await;
        db.remove().await;
    }

    /// Another database whose `DROP TABLE a, b` has taken `a` (which has a
    /// trigger) and waits on a transaction's read of `b`, as a test database
    /// drop waited in CI (Server #1204, #1339).
    struct BlockedDrop {
        other: Database,
        holder: MySqlConnection,
        dropping: tokio::task::JoinHandle<(MySqlConnection, sqlx::Result<()>)>,
    }

    impl BlockedDrop {
        async fn start() -> Self {
            let other = Database::new().await;
            let mut holder = other.connection().await;
            for statement in [
                "CREATE TABLE a (id INT PRIMARY KEY) ENGINE=InnoDB",
                "CREATE TABLE b (id INT PRIMARY KEY) ENGINE=InnoDB",
                "CREATE TRIGGER a_insert AFTER INSERT ON a FOR EACH ROW SET @dw_other=1",
                "CREATE TRIGGER b_insert AFTER INSERT ON b FOR EACH ROW SET @dw_other=2",
                "INSERT INTO b VALUES (1)",
                "START TRANSACTION",
                "SELECT id FROM b",
            ] {
                holder.execute(statement).await.unwrap();
            }
            let mut dropper = other.connection().await;
            let dropper_id: u64 = sqlx::query_scalar("SELECT CONNECTION_ID()").fetch_one(&mut dropper).await.unwrap();
            dropper.execute("SET SESSION lock_wait_timeout=30").await.unwrap();
            let dropping = tokio::spawn(async move {
                let dropped = dropper.execute("DROP TABLE a, b").await.map(|_| ());
                (dropper, dropped)
            });
            let mut observer = other.connection().await;
            let waiting = async {
                loop {
                    let state: Option<String> = sqlx::query_scalar(
                        "SELECT STATE FROM information_schema.PROCESSLIST WHERE ID=?")
                        .bind(dropper_id).fetch_optional(&mut observer).await.unwrap().flatten();
                    if state.is_some_and(|state| state.contains("metadata lock")) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), waiting).await
                .expect("the other database's DROP TABLE waits on the open transaction");
            observer.close().await.unwrap();
            Self { other, holder, dropping }
        }

        async fn release(mut self) {
            self.holder.execute("ROLLBACK").await.unwrap();
            let (dropper, dropped) = self.dropping.await.unwrap();
            dropped.unwrap();
            for connection in [self.holder, dropper] {
                connection.close().await.unwrap();
            }
            self.other.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_concurrent_bootstrap_and_reopen() {
        let db = Database::new().await;
        let (a, b, c) = tokio::join!(
            MySqlStorage::open(db.options.clone()),
            MySqlStorage::open(db.options.clone()),
            MySqlStorage::open(db.options.clone())
        );
        let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
        a.close().await;
        b.close().await;
        c.close().await;
        MySqlStorage::check(db.options.clone()).await.unwrap();
        let reopened = MySqlStorage::open(db.options.clone()).await.unwrap();
        reopened.close().await;
        let mut connection = db.connection().await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&mut connection)
            .await
            .unwrap();
        assert_eq!(count, 1);
        connection.close().await.unwrap();
        db.remove().await;
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_empty_check_and_existing_rows_and_counter_refusal() {
        let db = Database::new().await;
        assert!(MySqlStorage::check(db.options.clone()).await.is_err());
        let mut connection = db.connection().await;
        assert!(empty(&mut connection).await.unwrap());
        connection.execute("CREATE TABLE acknowledged_php_data (id BIGINT PRIMARY KEY AUTO_INCREMENT,payload TEXT NOT NULL) ENGINE=InnoDB").await.unwrap();
        sqlx::query("INSERT INTO acknowledged_php_data VALUES (9007199254740993,'preserve acknowledged input')").execute(&mut connection).await.unwrap();
        let before = catalog(&mut connection).await.unwrap();
        let counter:Option<u64>=sqlx::query_scalar("SELECT AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='acknowledged_php_data'").fetch_one(&mut connection).await.unwrap();
        refused(
            MySqlStorage::open(db.options.clone()).await,
            "database_not_empty",
        );
        assert_eq!(catalog(&mut connection).await.unwrap(), before);
        let after:Option<u64>=sqlx::query_scalar("SELECT AUTO_INCREMENT FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='acknowledged_php_data'").fetch_one(&mut connection).await.unwrap();
        assert_eq!(counter, after);
        let row: (i64, String) = sqlx::query_as("SELECT id,payload FROM acknowledged_php_data")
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

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_typed_values_and_read_only_role() {
        let db = Database::new().await;
        let storage = MySqlStorage::open(db.options.clone()).await.unwrap();
        let timestamp = chrono::NaiveDateTime::parse_from_str(
            "2026-10-09 12:34:56.123456",
            "%Y-%m-%d %H:%M:%S%.f",
        )
        .unwrap()
        .and_utc();
        let payload = json!({"int64":9007199254740993_i64,"unicode":"雪 🦀","null":null,"nested":[true,{"text":"value"}]});
        sqlx::query("INSERT INTO workflow_instances(id,workflow_type,workflow_class,started_at,memo) VALUES ('typed-sentinel','echo','echo',?,?)").bind(timestamp).bind(Json(&payload)).execute(&storage.pool).await.unwrap();
        storage.close().await;
        let mut connection = db.connection().await;
        let row: (chrono::DateTime<chrono::Utc>, Json<Value>) = sqlx::query_as(
            "SELECT started_at,memo FROM workflow_instances WHERE id='typed-sentinel'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(row, (timestamp, Json(payload)));
        let role = format!("dw_ro_{}", ulid::Ulid::new().to_string().to_lowercase());
        let database = db.options.get_database().unwrap();
        // A fresh password for every run, from the operating system's secure
        // source (Server #779). It is hex, so it cannot leave the quoted
        // literal below, and the connection that sends it logs no statements.
        let mut secret = [0_u8; 32];
        getrandom::fill(&mut secret).unwrap();
        let password: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        assert!(password.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let mut admin = MySqlConnection::connect_with(&db.options.clone().disable_statement_logging())
            .await
            .unwrap();
        // These identifiers contain only a fixed prefix and a ULID alphabet.
        admin
            .execute(AssertSqlSafe(format!("CREATE USER '{role}'@'%' IDENTIFIED BY '{password}'")))
            .await
            .unwrap();
        let reader = db.options.clone().username(&role).password(&password);
        // The user's removal is attempted whether or not the grant and the
        // checks pass: MySQL commits CREATE USER on its own.
        let checked = std::panic::AssertUnwindSafe(async {
            admin
                .execute(AssertSqlSafe(format!("GRANT SELECT ON `{database}`.* TO '{role}'@'%'")))
                .await
                .unwrap();
            MySqlStorage::check(reader.clone()).await.unwrap();
            let mut read = MySqlConnection::connect_with(&reader).await.unwrap();
            assert!(
                sqlx::query("DELETE FROM workflow_instances")
                    .execute(&mut read)
                    .await
                    .is_err()
            );
            read.close().await.unwrap();
        })
        .catch_unwind()
        .await;
        let dropped = admin
            .execute(AssertSqlSafe(format!("DROP USER '{role}'@'%'")))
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
            "cleanup failed (user dropped {dropped}, connections closed {closed}, database removed {removed}); checks passed {}",
            checked.is_ok()
        );
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_corrupt_catalog_and_history_refusal() {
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
                "UPDATE dw_server_schema SET bootstrap_checksum=X'00'",
                "unsupported_rust_schema",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum=X'00'",
                "native_migration_history_mismatch",
            ),
            (
                "UPDATE _sqlx_migrations SET success=FALSE",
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
                "ALTER TABLE workflow_runs MODIFY started_at TIMESTAMP(3) NULL",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_tasks DROP INDEX dw_workflow_tasks_poll",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE dw_task_completions DROP FOREIGN KEY dw_task_completions_task",
                "native_schema_catalog_mismatch",
            ),
            (
                "ALTER TABLE workflow_runs ALTER status SET DEFAULT 'unexpected'",
                "native_schema_catalog_mismatch",
            ),
            (
                "CREATE TABLE unexpected (id BIGINT)",
                "native_schema_catalog_mismatch",
            ),
            (
                "CREATE TRIGGER unexpected BEFORE INSERT ON workflow_runs FOR EACH ROW SET NEW.status='pending'",
                "native_schema_catalog_mismatch",
            ),
        ] {
            let db = Database::new().await;
            let storage = MySqlStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            let mut connection = db.connection().await;
            connection.execute(mutation).await.unwrap();
            let before = catalog(&mut connection).await.unwrap();
            let history: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
                "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut connection)
            .await
            .unwrap();
            refused(MySqlStorage::open(db.options.clone()).await, reason);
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
            assert_eq!(history, after, "refusal changed journal: {mutation}");
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_changed_or_occupied_partial_initialization_is_refused() {
        for (mutation, reason) in [
            (
                "ALTER TABLE activity_attempts MODIFY started_at TIMESTAMP(3) NOT NULL",
                "native_schema_catalog_mismatch",
            ),
            (
                "INSERT INTO activity_executions(id,workflow_run_id,sequence,activity_class,activity_type,status) VALUES ('acknowledged','run',1,'echo','echo','scheduled')",
                "native_initialization_contains_data",
            ),
            (
                "UPDATE _sqlx_migrations SET checksum=X'00'",
                "native_migration_history_mismatch",
            ),
        ] {
            let db = Database::new().await;
            let mut connection = db.connection().await;
            let flavor = Flavor::detect(&mut connection).await.unwrap();
            initializing(&mut connection, flavor).await;
            dirty(&mut connection, flavor).await;
            partial(&mut connection, flavor).await;
            connection.execute(mutation).await.unwrap();
            let before = catalog(&mut connection).await.unwrap();
            refused(MySqlStorage::open(db.options.clone()).await, reason);
            assert_eq!(catalog(&mut connection).await.unwrap(), before);
            let marker: String = sqlx::query_scalar("SELECT engine FROM dw_server_schema")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert_eq!(marker, "rust-initializing");
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_views_and_stored_code_cannot_look_empty() {
        for statement in [
            "CREATE VIEW unexpected AS SELECT 1 AS value",
            "CREATE FUNCTION unexpected() RETURNS INTEGER DETERMINISTIC RETURN 1",
            "CREATE EVENT unexpected ON SCHEDULE AT CURRENT_TIMESTAMP + INTERVAL 1 DAY DO SELECT 1",
            "CREATE TABLE acknowledged (id BIGINT); CREATE TRIGGER unexpected BEFORE INSERT ON acknowledged FOR EACH ROW SET NEW.id=1",
        ] {
            let db = Database::new().await;
            let mut connection = db.connection().await;
            connection.execute(statement).await.unwrap();
            refused(
                MySqlStorage::open(db.options.clone()).await,
                "database_not_empty",
            );
            let marker:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='dw_server_schema')").fetch_one(&mut connection).await.unwrap();
            assert!(!marker, "refusal created a native marker: {statement}");
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "invoked only as a subprocess by the interruption qualification"]
    async fn bootstrap_child() {
        let url = std::env::var("DW_SCHEMA_TEST_DATABASE").unwrap();
        let phase = std::env::var("DW_SCHEMA_TEST_PHASE").unwrap();
        let mut connection =
            MySqlConnection::connect_with(&options(MySqlConnectOptions::from_str(&url).unwrap()))
                .await
                .unwrap();
        configure(&mut connection).await.unwrap();
        let lock: Option<i64> = sqlx::query_scalar(
            "SELECT GET_LOCK(CONCAT('dw-native-bootstrap:',SHA1(DATABASE())),5)",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        assert_eq!(lock, Some(1));
        let flavor = Flavor::detect(&mut connection).await.unwrap();
        if phase == "marker-table" {
            // Killed after the marker table is created, before its marker.
            connection.execute(MARKER_SQL).await.unwrap();
        } else {
            initializing(&mut connection, flavor).await;
        }
        if phase == "dirty-partial" {
            dirty(&mut connection, flavor).await;
            partial(&mut connection, flavor).await;
        }
        if phase == "before-marker" {
            connection.execute(LEDGER_SQL).await.unwrap();
            flavor.migrator().run(&mut connection).await.unwrap();
        }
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
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_real_kill_resumes_only_recognized_initialization() {
        use std::os::unix::process::ExitStatusExt;
        for phase in ["marker-table", "marker", "dirty-partial", "before-marker"] {
            let db = Database::new().await;
            let directory = tempfile::tempdir().unwrap();
            let receipt = directory.path().join("boundary");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runtime::mysql::tests::bootstrap_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("DW_SCHEMA_TEST_DATABASE", &db.url)
                .env("DW_SCHEMA_TEST_PHASE", phase)
                .env("DW_SCHEMA_TEST_RECEIPT", &receipt)
                .spawn()
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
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
            if phase == "marker-table" {
                // A node starting now sees only the empty marker table. It must
                // wait for the holder's bootstrap lock rather than refuse.
                let open = MySqlStorage::open(db.options.clone());
                tokio::pin!(open);
                tokio::select! {
                    result = &mut open => panic!(
                        "a concurrent start finished while the bootstrap lock was held (ok: {})",
                        result.is_ok()
                    ),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                child.kill().unwrap();
                assert_eq!(child.wait().unwrap().signal(), Some(9));
                let storage = open.await.unwrap();
                storage.close().await;
                MySqlStorage::check(db.options.clone()).await.unwrap();
                db.remove().await;
                continue;
            }
            child.kill().unwrap();
            assert_eq!(child.wait().unwrap().signal(), Some(9));
            let mut connection = db.connection().await;
            let flavor = Flavor::detect(&mut connection).await.unwrap();
            let applied = verify_initializing(&mut connection, flavor).await.unwrap();
            assert_eq!(
                applied,
                match phase {
                    "marker" => None,
                    "dirty-partial" => Some(false),
                    _ => Some(true),
                }
            );
            let before: Option<(String, chrono::DateTime<chrono::Utc>)> = if applied.is_some() {
                sqlx::query_as("SELECT description,installed_on FROM _sqlx_migrations")
                    .fetch_optional(&mut connection)
                    .await
                    .unwrap()
            } else {
                None
            };
            connection.close().await.unwrap();
            let storage = MySqlStorage::open(db.options.clone()).await.unwrap();
            storage.close().await;
            MySqlStorage::check(db.options.clone()).await.unwrap();
            if let Some(before) = before {
                let mut connection = db.connection().await;
                let after: (String, chrono::DateTime<chrono::Utc>) =
                    sqlx::query_as("SELECT description,installed_on FROM _sqlx_migrations")
                        .fetch_one(&mut connection)
                        .await
                        .unwrap();
                assert_eq!(
                    before, after,
                    "resume replaced the acknowledged journal row"
                );
                connection.close().await.unwrap();
            }
            db.remove().await;
        }
    }

    /// What `removals` removes, as 3.75.1 creates it apart from the bodies.
    fn child_summary_objects(flavor: Flavor) -> Vec<String> {
        let tables = ["workflow_history_events", "workflow_run_waits", "workflow_child_calls", "workflow_links", "workflow_tasks",
            "workflow_failures", "workflow_signal_records", "workflow_instances", "workflow_run_summaries"];
        let mut statements = vec![
            flavor.previous_catalog().unwrap()[CHILD_SUMMARY_TABLE].clone(),
            "CREATE FUNCTION dw_child_summary_catalog() RETURNS INTEGER DETERMINISTIC RETURN 1".to_owned(),
            "CREATE VIEW dw_child_summary_catalog AS SELECT dw_child_summary_catalog() AS catalog".to_owned(),
        ];
        for (name, table) in CHILD_SUMMARY_WATCHED.into_iter().zip(tables) {
            for event in ["insert", "update", "delete"] {
                statements.push(format!("CREATE TRIGGER dw_child_summary_{name}_{event} AFTER {event} ON {table} FOR EACH ROW
                    UPDATE dw_child_summary_checkpoints SET generation=generation+1"));
            }
        }
        statements
    }

    /// A database of the previous schema. The upgrade tests with released
    /// images cover the real ones.
    async fn previous_database(db: &Database) -> (MySqlConnection, Flavor) {
        MySqlStorage::open(db.options.clone()).await.unwrap().close().await;
        let mut connection = db.connection().await;
        let flavor = Flavor::detect(&mut connection).await.unwrap();
        // The tables whose columns or indexes the step changes.
        let mut tables = flavor.previous_catalog().unwrap();
        connection.execute("SET FOREIGN_KEY_CHECKS=0").await.unwrap();
        for (table, _) in UNUSED_INDEXES {
            connection.execute(AssertSqlSafe(format!("DROP TABLE {table}"))).await.unwrap();
            connection.execute(AssertSqlSafe(tables.remove(table).unwrap())).await.unwrap();
        }
        connection.execute("SET FOREIGN_KEY_CHECKS=1").await.unwrap();
        for statement in child_summary_objects(flavor) {
            connection.execute(AssertSqlSafe(statement)).await.unwrap();
        }
        let previous = flavor.previous();
        // Without the first one, which drops the new column.
        for statement in super::super::schema_upgrade::BLOCKED_RUNS.iter().skip(1).map(|statement| (*statement).to_owned()).chain([
            format!("UPDATE dw_server_schema SET version={},bootstrap_checksum=X'{}'", previous.version, previous.checksum),
            format!("UPDATE _sqlx_migrations SET version={},checksum=X'{}'", previous.version, previous.checksum),
        ]) {
            connection.execute(AssertSqlSafe(statement)).await.unwrap();
        }
        (connection, flavor)
    }

    fn upgrade_refused(result: Result<(&'static str, i64)>, expected: &str) {
        match result {
            Err(super::super::RuntimeError::Refused { reason, .. }) => assert_eq!(reason, expected),
            result => panic!("{expected}: {result:?}"),
        }
    }

    async fn upgraded(db: &Database, connection: &mut MySqlConnection) {
        MySqlStorage::check(db.options.clone()).await.unwrap();
        // The first maintenance pass writes the summary of every open run.
        let queued: Vec<String> = sqlx::query_scalar("SELECT run_id FROM dw_run_summary_outbox ORDER BY run_id").fetch_all(&mut *connection).await.unwrap();
        assert_eq!(queued, ["goes-on", "open", "update"]);
        let (sql, expected) = super::super::schema_upgrade::TRIED_AGAIN;
        assert_eq!(sqlx::query_scalar::<_, String>(sql).fetch_all(&mut *connection).await.unwrap(), expected);
        assert_eq!(upgrade(db.options.clone()).await.unwrap().1, VERSION, "a second run only checks");
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_schema_upgrade_goes_on_after_a_stop_at_any_statement() {
        let last = changes().len();
        // Before the first statement, among the triggers, before and after the
        // removed table, and after each change of a table.
        // `last + 1` also removes the view.
        for stop in [0, 1, 27, 28, last - 4, last - 3, last - 2, last - 1, last, last + 1] {
            let db = Database::new().await;
            let (mut connection, flavor) = previous_database(&db).await;
            refused(MySqlStorage::open_existing(db.options.clone()).await, "native_schema_upgrade_required");
            mark(&mut connection, flavor, DEVELOPMENT_ENGINE, UPGRADING_ENGINE).await.unwrap();
            let view = (format!("DROP VIEW {CHILD_SUMMARY_CATALOG}"), &[][..]);
            for (statement, done) in changes().into_iter().chain([view]).take(stop) {
                if let Err(error) = connection.execute(AssertSqlSafe(statement)).await {
                    assert!(database_error(&error).is_some_and(|number| done.contains(&number)), "{error}");
                }
            }
            refused(MySqlStorage::open_existing(db.options.clone()).await, "native_schema_upgrade_incomplete");
            // Three Servers start at once: one goes on, the others wait.
            let open = || MySqlStorage::open(db.options.clone());
            let (one, two, three) = tokio::join!(open(), open(), open());
            for storage in [one, two, three] {
                storage.unwrap_or_else(|error| panic!("stopped after {stop}: {error}")).close().await;
            }
            upgraded(&db, &mut connection).await;
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_schema_upgrade_refuses_before_its_first_change() {
        for (mutation, reason) in [
            ("ALTER TABLE workflow_namespaces ADD COLUMN unexpected TEXT", "native_schema_catalog_mismatch"),
            ("CREATE VIEW unexpected AS SELECT 1 AS value", "native_schema_catalog_mismatch"),
            ("DROP TABLE dw_child_summary_checkpoints", "native_schema_catalog_mismatch"),
            ("UPDATE _sqlx_migrations SET checksum=X'00'", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET bootstrap_checksum=X'00'", "native_migration_history_mismatch"),
            ("UPDATE dw_server_schema SET version=31", "native_schema_too_old"),
            ("UPDATE dw_server_schema SET version=31,engine='rust-upgrading'", "native_schema_too_old"),
            ("UPDATE dw_server_schema SET version=99", "native_schema_newer_than_binary"),
            ("UPDATE dw_server_schema SET version=8,engine='rust-takeover:php-2.11.8'", "database_of_php_server"),
            ("DROP TABLE dw_server_schema", "database_of_php_server"),
        ] {
            let db = Database::new().await;
            let (mut connection, _) = previous_database(&db).await;
            connection.execute(mutation).await.unwrap();
            let before = (catalog(&mut connection).await.unwrap(), stored_code(&mut connection).await.unwrap());
            upgrade_refused(upgrade(db.options.clone()).await, reason);
            let after = (catalog(&mut connection).await.unwrap(), stored_code(&mut connection).await.unwrap());
            assert_eq!(after, before, "{mutation}");
            connection.close().await.unwrap();
            db.remove().await;
        }
    }

    /// The triggers, the view and the function belong to an administrator,
    /// because the Server once ran as one. The owner of the database upgrades
    /// it all the same: MySQL doesn't let it drop the view and the function,
    /// and they stay. A user without the right to triggers is refused before
    /// the first change, and the former version still runs.
    #[tokio::test]
    #[ignore = "requires disposable MySQL/MariaDB; run qualification_ explicitly"]
    async fn qualification_schema_upgrade_without_the_rights_changes_nothing() {
        let tables = "SELECT,INSERT,UPDATE,DELETE,CREATE,DROP,ALTER,INDEX,REFERENCES";
        for (rights, code) in [(tables, true), ("ALL PRIVILEGES", true), (tables, false)] {
            let db = Database::new().await;
            let (mut connection, flavor) = previous_database(&db).await;
            if !code {
                // Server #2105: 3.75.0 and 3.75.1 ran without the stored code.
                let stored = [format!("DROP VIEW {CHILD_SUMMARY_CATALOG}"), format!("DROP FUNCTION {CHILD_SUMMARY_CATALOG}")];
                for statement in stored.into_iter().chain(changes().into_iter().take(27).map(|(statement, _)| statement)) {
                    connection.execute(AssertSqlSafe(statement)).await.unwrap();
                }
            }
            let database = db.options.get_database().unwrap();
            let user = format!("dw_up_{}", ulid::Ulid::new().to_string().to_lowercase());
            let mut secret = [0_u8; 32];
            getrandom::fill(&mut secret).unwrap();
            let password: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
            let mut admin = MySqlConnection::connect_with(&db.options.clone().disable_statement_logging()).await.unwrap();
            for statement in [
                format!("CREATE USER '{user}'@'%' IDENTIFIED BY '{password}'"),
                format!("GRANT {rights} ON `{database}`.* TO '{user}'@'%'"),
            ] {
                admin.execute(AssertSqlSafe(statement)).await.unwrap();
            }
            let before = (catalog(&mut connection).await.unwrap(), stored_code(&mut connection).await.unwrap());
            let result = upgrade(db.options.clone().username(&user).password(&password)).await;
            admin.execute(AssertSqlSafe(format!("DROP USER '{user}'@'%'"))).await.unwrap();
            let mut left = Vec::new();
            if code && rights == tables {
                upgrade_refused(result, "native_schema_upgrade_rights_required");
                assert_eq!((catalog(&mut connection).await.unwrap(), stored_code(&mut connection).await.unwrap()), before);
                assert_eq!(marker_of(&markers(&mut connection).await.unwrap(), flavor).unwrap(), Marker::Previous);
                upgrade(db.options.clone()).await.unwrap();
            } else {
                assert_eq!(result.unwrap().1, flavor.previous().version, "{rights}");
                if code && matches!(flavor, Flavor::MySql) {
                    left = vec![CHILD_SUMMARY_CATALOG; 2];
                }
            }
            assert_eq!(stored_code(&mut connection).await.unwrap(), left);
            upgraded(&db, &mut connection).await;
            for open in [admin, connection] {
                open.close().await.unwrap();
            }
            db.remove().await;
        }
    }
}
