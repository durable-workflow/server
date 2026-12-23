use std::{collections::BTreeMap, env, error::Error, net::SocketAddr, str::FromStr};

use durable_workflow_server::config_audit::{self, PhpValue};
use durable_workflow_server::database_tls::{self, Driver, Settings};
use durable_workflow_server::statement_cache;
use durable_workflow_server::runtime::{
    Runtime, RuntimeError, mysql::MySqlStorage, postgres::PostgresStorage,
    router,
};
use sqlx::mysql::MySqlConnectOptions;
use sqlx::postgres::PgConnectOptions;

/// The connection's TLS settings and its DB_URL without TLS parameters, as
/// published PHP resolves them. A refusal names PHP's reason and message.
fn tls_settings(driver: Driver) -> Result<(Settings, Option<String>), Box<dyn Error>> {
    let (settings, url) = database_tls::resolve(driver, |key| env::var(key).ok())?;
    Ok((settings, url.map(|url| url.without_tls)))
}

/// Published PHP boots while its database is unavailable
/// (`server:assert-php-database --allow-unavailable`), so an unchanged
/// Compose file may start the server before the database accepts
/// connections. Native waits for the database instead of exiting. Only a
/// database that cannot be reached yet is awaited; a refused login or a
/// configuration error still stops the process.
async fn open_when_reachable<F, Fut>(open: F) -> Result<Option<Runtime>, RuntimeError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Runtime, RuntimeError>>,
{
    // One listener covers every attempt: the pool retries a refused
    // connection inside each one, and a stop request must not wait for it.
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut delay = std::time::Duration::from_millis(250);
    let mut waiting = false;
    loop {
        let attempt = tokio::select! {
            result = open() => result,
            () = &mut shutdown => return Ok(None),
        };
        match attempt {
            Err(error) if unreachable(&error) => {
                if !waiting {
                    eprintln!("database unavailable ({error}); waiting for it to accept connections");
                    waiting = true;
                }
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = &mut shutdown => return Ok(None),
                }
                delay = (delay * 2).min(std::time::Duration::from_secs(5));
            }
            Err(error) => return Err(error),
            Ok(runtime) => {
                if waiting {
                    eprintln!("database reachable");
                }
                return Ok(Some(runtime));
            }
        }
    }
}

/// A database that is not accepting connections yet: the connection is
/// refused or drops, its host does not resolve yet, the pool times out, or
/// PostgreSQL is still starting (SQLSTATE 57P03).
fn unreachable(error: &RuntimeError) -> bool {
    fn retryable(error: &sqlx::Error) -> bool {
        match error {
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
            sqlx::Error::Database(error) => error.code().as_deref() == Some("57P03"),
            _ => false,
        }
    }
    match error {
        RuntimeError::Database(error) => retryable(error),
        RuntimeError::Migration(sqlx::migrate::MigrateError::Execute(error)) => retryable(error),
        _ => false,
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { () = ctrl_c => {}, _ = terminate => {} }
}

/// A connection that required TLS and failed is reported as PHP reports it.
fn tls_connection_error(settings: &Settings, error: RuntimeError) -> Box<dyn Error> {
    if settings.required() && matches!(error, RuntimeError::Database(_)) {
        return Box::new(database_tls::CONNECTION_FAILED);
    }
    Box::new(error)
}

/// Prepared statements each runtime connection keeps (Server #1174).
fn statement_cache_capacity(url: Option<&str>) -> Result<usize, Box<dyn Error>> {
    let configured = match env::var(statement_cache::ENV) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => return Err(statement_cache::INVALID.into()),
    };
    Ok(statement_cache::capacity(configured.as_deref(), url)?)
}

fn postgres_options() -> Result<PgConnectOptions, Box<dyn Error>> {
    let (tls, url) = tls_settings(Driver::Postgres)?;
    let capacity = statement_cache_capacity(url.as_deref())?;
    let options = if let Some(url) = url {
        // Parsing errors must not echo a connection URL or password.
        PgConnectOptions::from_str(&url).map_err(|_| "invalid DB_URL")?
    } else {
        let database = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
        let username = env::var("DB_USERNAME").map_err(|_| "DB_USERNAME is required")?;
        let port = env::var("DB_PORT")
            .unwrap_or_else(|_| "5432".into())
            .parse::<u16>()?;
        PgConnectOptions::new()
            .host(&env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into()))
            .port(port)
            .database(&database)
            .username(&username)
            .password(&env::var("DB_PASSWORD").unwrap_or_default())
    };
    let options = options
        .ssl_mode(tls.postgres_mode())
        .statement_cache_capacity(capacity);
    Ok(match &tls.root_cert {
        Some(path) => options.ssl_root_cert(path),
        None => options,
    })
}

fn mysql_options() -> Result<MySqlConnectOptions, Box<dyn Error>> {
    let (tls, url) = tls_settings(Driver::MySql)?;
    let capacity = statement_cache_capacity(url.as_deref())?;
    let options = if let Some(url) = url {
        MySqlConnectOptions::from_str(&url).map_err(|_| "invalid DB_URL")?
    } else {
        let database = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
        let username = env::var("DB_USERNAME").map_err(|_| "DB_USERNAME is required")?;
        let port = env::var("DB_PORT")
            .unwrap_or_else(|_| "3306".into())
            .parse::<u16>()?;
        MySqlConnectOptions::new()
            .host(&env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into()))
            .port(port)
            .database(&database)
            .username(&username)
            .password(&env::var("DB_PASSWORD").unwrap_or_default())
    };
    let options = options
        .ssl_mode(tls.mysql_mode())
        .statement_cache_capacity(capacity);
    Ok(match &tls.root_cert {
        Some(path) => options.ssl_ca(path),
        None => options,
    })
}

fn auth_value(key: &str) -> Result<Option<String>, Box<dyn Error>> {
    match env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err("unsupported development authentication configuration".into())
        }
    }
}

/// `EnvAuditor::env`: the primary name unless Laravel's `env()` reads it as
/// null, else PHP's legacy `WORKFLOW_SERVER_*` name, as PHP's `(string)`.
fn auth_setting(primary: &str, legacy: &str) -> Result<Option<String>, Box<dyn Error>> {
    auth_value(primary)?;
    auth_value(legacy)?;
    Ok(
        config_audit::effective(|key| env::var(key).ok(), primary, Some(legacy)).and_then(|value| match value {
            PhpValue::Null => None,
            value => Some(value.string().to_owned()),
        }),
    )
}

/// An authentication token as configured, refused when it has leading or
/// trailing whitespace or a control character (Server #554). A Kubernetes
/// Secret written with `echo` ends in a newline; such a token can never match
/// an `Authorization` header, so every request would fail as unauthorized.
/// The refusal names the setting, never the value.
fn token_setting(primary: &str, legacy: &str) -> Result<Option<String>, Box<dyn Error>> {
    let value = auth_setting(primary, legacy)?.filter(|value| !value.is_empty());
    if let Some(token) = &value {
        token_shape(primary, legacy, token)?;
    }
    Ok(value)
}

/// `DW_METRICS_TOKEN` (Server #534), native's scrape-only credential.
fn metrics_token_setting() -> Result<Option<String>, Box<dyn Error>> {
    native_token_setting("DW_METRICS_TOKEN")
}

/// A native-only credential such as `DW_METRICS_TOKEN` or `DW_VIEWER_TOKEN`.
/// It has no legacy name; an empty value leaves it unset.
fn native_token_setting(name: &str) -> Result<Option<String>, Box<dyn Error>> {
    auth_value(name)?;
    let value = config_audit::effective(|key| env::var(key).ok(), name, None)
        .map(|value| value.string().to_owned())
        .filter(|value| !value.is_empty());
    if let Some(token) = &value
        && (token.trim() != token || token.chars().any(char::is_control))
    {
        return Err(format!("{name} has leading or trailing whitespace or a control character, such as a trailing newline from a Secret file; remove it").into());
    }
    Ok(value)
}

/// The read-only credential (`DW_VIEWER_TOKEN`, server#1691) must be its own
/// secret: one shared with another token would make the viewer that token's
/// role, or make that token read-only.
fn distinct_viewer_token(viewer: Option<&str>, others: &[Option<&str>]) -> Result<(), &'static str> {
    match viewer {
        Some(viewer) if others.iter().flatten().any(|other| *other == viewer) => Err(
            "DW_VIEWER_TOKEN must differ from DW_AUTH_TOKEN, DW_METRICS_TOKEN and every role token; a shared value would give the read-only credential another role",
        ),
        _ => Ok(()),
    }
}

/// The scrape credential must be its own secret: one shared with another
/// token would let a scraper's secret act with that token's role.
fn distinct_metrics_token(metrics: Option<&str>, others: &[Option<&str>]) -> Result<(), &'static str> {
    match metrics {
        Some(metrics) if others.iter().flatten().any(|other| *other == metrics) => Err(
            "DW_METRICS_TOKEN must differ from DW_AUTH_TOKEN and every role token; a shared value would grant the scraper that token's role",
        ),
        _ => Ok(()),
    }
}

/// Warns at startup when legacy `DW_AUTH_TOKEN` is the only configured
/// credential, because it grants full worker, operator and admin access.
fn legacy_only_token_warning(
    anonymous: bool,
    runtime_credentials: bool,
    role_tokens: &[Option<&str>],
    viewer_token: Option<&str>,
    metrics_token: Option<&str>,
) -> Option<&'static str> {
    if !anonymous
        && !runtime_credentials
        && role_tokens.iter().all(Option::is_none)
        && viewer_token.is_none()
        && metrics_token.is_none()
    {
        Some(
            "Warning: DW_AUTH_TOKEN is the only configured credential and grants full worker, operator and admin access. Configure role-scoped tokens (DW_WORKER_TOKEN, DW_OPERATOR_TOKEN, DW_ADMIN_TOKEN, DW_VIEWER_TOKEN) or DW_RUNTIME_CREDENTIALS_ENABLED=true for least-privilege access.",
        )
    } else {
        None
    }
}

fn token_shape(primary: &str, legacy: &str, token: &str) -> Result<(), String> {
    if token.trim() != token || token.chars().any(char::is_control) {
        return Err(format!(
            "{primary} (or {legacy}) has leading or trailing whitespace or a control character, such as a trailing newline from a Secret file; remove it"
        ));
    }
    Ok(())
}

/// The process environment as PHP's `env:audit` sees it. Non-UTF-8 values
/// are compared lossily; the settings native reads itself refuse them.
fn environment_snapshot() -> BTreeMap<String, String> {
    env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            let snapshot_value = if name == "DW_TASK_DELIVERY_SEAL_KEYS" {
                // The native key loader validates this separately. The name is
                // enough for the environment audit.
                String::new()
            } else {
                value.to_string_lossy().into_owned()
            };
            Some((name, snapshot_value))
        })
        .collect()
}

/// `server.auth.driver`: DW-primary, WORKFLOW-legacy, token by default.
fn anonymous_driver() -> Result<bool, Box<dyn Error>> {
    Ok(auth_setting("DW_AUTH_DRIVER", "WORKFLOW_SERVER_AUTH_DRIVER")?.as_deref() == Some("none"))
}

/// `server.auth.runtime_credentials.enabled`: PHP's `FILTER_VALIDATE_BOOLEAN`
/// with `FILTER_NULL_ON_FAILURE`, so an unrecognized value disables it.
fn runtime_credentials_enabled() -> Result<bool, Box<dyn Error>> {
    auth_value("DW_RUNTIME_CREDENTIALS_ENABLED")?;
    auth_value("WORKFLOW_SERVER_RUNTIME_CREDENTIALS_ENABLED")?;
    Ok(config_audit::effective(
        |key| env::var(key).ok(),
        "DW_RUNTIME_CREDENTIALS_ENABLED",
        Some("WORKFLOW_SERVER_RUNTIME_CREDENTIALS_ENABLED"),
    )
    .and_then(|value| value.filter_bool())
    .unwrap_or(false))
}

fn workflow_turn_enrollment(value: Option<&str>) -> Result<bool, &'static str> {
    match value.map(str::trim) {
        None | Some("false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        _ => Err("DW_WORKFLOW_TURN_ENROLLMENT must be true, false, 1 or 0"),
    }
}

fn grouped_input_authoring(value: Option<&str>, turn_enrollment: bool) -> Result<bool, &'static str> {
    let enabled = workflow_turn_enrollment(value)
        .map_err(|_| "DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING must be true, false, 1 or 0")?;
    if enabled && !turn_enrollment {
        return Err("DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING requires DW_WORKFLOW_TURN_ENROLLMENT");
    }
    Ok(enabled)
}

fn avro_json_activity_arguments(value: Option<&str>) -> Result<bool, &'static str> {
    match value.map(str::trim) {
        None | Some("false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        _ => Err("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED must be true, false, 1 or 0"),
    }
}

fn avro_json_signal_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_SIGNAL_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_selected_run_signal_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_signal_with_start_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_update_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_UPDATE_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_message_stream_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_activity_worker_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED must be true, false, 1 or 0")
}

fn avro_json_workflow_worker_input(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED must be true, false, 1 or 0")
}

/// `DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED` (Server #1598, W2). A
/// worker that reads Avro JSON must also be able to write it, so the switch
/// is refused unless workflow-worker input is on.
fn avro_json_workflow_task_responses(value: Option<&str>, workflow_worker_input: bool) -> Result<bool, &'static str> {
    let enabled = avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED must be true, false, 1 or 0")?;
    if enabled && !workflow_worker_input {
        return Err("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED requires DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED");
    }
    Ok(enabled)
}

/// `DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED` (Server #1598, W3).
/// Strict workflow workers read every workflow-task payload as Avro JSON and
/// write every payload as Avro JSON, so the switch requires both workflow
/// switches.
fn avro_json_strict_workflow_workers(
    value: Option<&str>, workflow_worker_input: bool, workflow_task_responses: bool,
) -> Result<bool, &'static str> {
    let enabled = avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED must be true, false, 1 or 0")?;
    if enabled && !(workflow_worker_input && workflow_task_responses) {
        return Err("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED requires DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED and DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED");
    }
    Ok(enabled)
}

/// `DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED` (Server #1598). Strict
/// workers read only `task.arguments` and write only through activity-worker
/// input, so the switch is refused unless both of those switches are on.
fn avro_json_strict_activity_workers(
    value: Option<&str>, activity_arguments: bool, activity_worker_input: bool,
) -> Result<bool, &'static str> {
    let enabled = avro_json_activity_arguments(value)
        .map_err(|_| "DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED must be true, false, 1 or 0")?;
    if enabled && !(activity_arguments && activity_worker_input) {
        return Err("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED requires DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED and DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED");
    }
    Ok(enabled)
}

fn activity_failure_causes(value: Option<&str>) -> Result<bool, &'static str> {
    avro_json_activity_arguments(value)
        .map_err(|_| "DW_ACTIVITY_FAILURE_CAUSES_ENABLED must be true, false, 1 or 0")
}

/// The contract audit refuses unqualified auth providers, principal tokens,
/// forwarded attribution and disabled backward compatibility. Only the token
/// and none drivers are qualified.
fn validate_auth_configuration() -> Result<(), Box<dyn Error>> {
    // The contract audit compares this flag lossily; refuse a value that is
    // not text before it could be read as PHP's default.
    auth_value("DW_AUTH_BACKWARD_COMPATIBLE")?;
    auth_value("WORKFLOW_SERVER_AUTH_BACKWARD_COMPATIBLE")?;
    if let Some(driver) = auth_setting("DW_AUTH_DRIVER", "WORKFLOW_SERVER_AUTH_DRIVER")? {
        auth_driver_allowed(&driver, release_build())?;
    }
    Ok(())
}

/// The token driver always; the `none` driver, which admits every request as
/// an administrator, only in a development build. A release build refuses it
/// under either name before storage opens or the listener binds.
fn auth_driver_allowed(driver: &str, release: bool) -> Result<(), &'static str> {
    match driver {
        "token" => Ok(()),
        "none" if !release => Ok(()),
        "none" => Err("DW_AUTH_DRIVER=none is refused in a release build; it admits every request as an administrator"),
        _ => Err("unsupported development authentication configuration"),
    }
}

/// Stack for each runtime thread, workers and blocking threads alike. A
/// request body may nest 511 levels, as PHP's `json_decode` allows, and its
/// handlers walk it recursively; the Avro encoder (`apache-avro`) is the
/// deepest user, about 80 KiB per level in a debug build. The stack is
/// reserved address space, not committed memory, so resident memory does not
/// grow with it.
const THREAD_STACK_BYTES: usize = 64 * 1024 * 1024;

fn main() -> std::process::ExitCode {
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(THREAD_STACK_BYTES)
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| runtime.block_on(run()));
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", durable_workflow_server::runtime::explain(&*error));
            std::process::ExitCode::FAILURE
        }
    }
}

/// A schema command's refusal: the stable reason on a line of its own, for
/// scripts, then what it means and what to do.
fn print_refusal(reason: &str) {
    eprintln!("{reason}");
    if let Some(advice) = durable_workflow_server::runtime::advice(reason) {
        eprintln!("{advice}");
    }
}

/// `backup-hold release --owner <uuid>` and `backup-hold inspect`: what a
/// restore runs before any Server process starts (Server #973). It opens only
/// an initialized native database from the DB settings, `inspect` read-only,
/// prints the v1 report, and on refusal prints the reason and exits non-zero.
async fn backup_hold_command() -> Result<(), Box<dyn Error>> {
    use durable_workflow_server::runtime::backup_hold;
    let args: Vec<String> = env::args().skip(2).collect();
    let backend = env::var("DB_CONNECTION").unwrap_or_default();
    let result = match backup_hold::command(&args) {
        Err(error) => Err(error),
        Ok(command) => match backend.as_str() {
            "sqlite" => {
                let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
                backup_hold::console_sqlite(&path, &command).await
            }
            "pgsql" => backup_hold::console_postgres(postgres_options()?, &command).await,
            "mysql" | "mariadb" => backup_hold::console_mysql(mysql_options()?, &command).await,
            _ => {
                return Err(
                    "backup-hold requires DB_CONNECTION=sqlite, pgsql, mysql or mariadb".into(),
                );
            }
        },
    };
    match result {
        Ok(report) => {
            println!("{report}");
            Ok(())
        }
        Err(error) => {
            eprintln!("{}", backup_hold::console_failure(&error));
            Err("backup hold command refused".into())
        }
    }
}

/// `history-archive verify <dir>` (Server #520): verify a self-contained
/// history archive from its files alone, with no database, payload store or
/// network. Prints the v1 verification report; exits non-zero unless the
/// outcome is `verified`.
fn history_archive_command() -> Result<(), Box<dyn Error>> {
    use durable_workflow_server::history_archive;
    let args: Vec<String> = env::args().skip(2).collect();
    let [action, dir] = args.as_slice() else {
        return Err("usage: history-archive verify <archive-directory>".into());
    };
    if action != "verify" {
        return Err("usage: history-archive verify <archive-directory>".into());
    }
    let report = history_archive::verify(std::path::Path::new(dir));
    println!("{report}");
    if report["outcome"] == "verified" {
        Ok(())
    } else {
        Err(format!("history archive {}", report["outcome"].as_str().unwrap_or("refused")).into())
    }
}

/// A release build carries the version of its `native-` tag, built in as
/// `DW_SERVER_VERSION`, and starts without the opt-in. A development build
/// (no release version) still requires `DW_RUST_EXPERIMENTAL=1`, so an
/// untagged source build is never mistaken for a qualified release.
fn release_build() -> bool {
    option_env!("DW_SERVER_VERSION").is_some_and(|version| !version.is_empty())
}

async fn run() -> Result<(), Box<dyn Error>> {
    if !release_build() && env::var("DW_RUST_EXPERIMENTAL").as_deref() != Ok("1") {
        return Err("Rust development build requires DW_RUST_EXPERIMENTAL=1; release builds do not".into());
    }
    if env::args().nth(1).as_deref() == Some("backup-hold") {
        return backup_hold_command().await;
    }
    if env::args().nth(1).as_deref() == Some("history-archive") {
        return history_archive_command();
    }
    if let Some(command) = env::args().nth(1) {
        if env::args().count() != 2
            || !matches!(
                command.as_str(),
                "schema-bootstrap"
                    | "schema-check"
                    | "schema-upgrade"
                    | "schema-checkpoint-ddl"
                    | "upgrade-inspect"
                    | "upgrade-queue-inspect"
                    | "upgrade-payload-inspect"
                    | "upgrade-fingerprint"
                    | "upgrade-prepare-sqlite"
                    | "upgrade-takeover"
            )
        {
            return Err("unknown development command".into());
        }
        let backend = env::var("DB_CONNECTION").unwrap_or_default();
        if command == "schema-checkpoint-ddl" {
            use durable_workflow_server::runtime::schema_upgrade;
            if !matches!(backend.as_str(), "mysql" | "mariadb") {
                return Err("schema-checkpoint-ddl requires DB_CONNECTION=mysql or mariadb".into());
            }
            return match schema_upgrade::mysql_checkpoint_ddl(mysql_options()?).await {
                Ok(ddl) => {
                    print!("{ddl}");
                    Ok(())
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "storage_unavailable",
                    };
                    print_refusal(reason);
                    Err("checkpoint DDL export refused".into())
                }
            };
        }
        if command == "schema-upgrade" {
            use durable_workflow_server::runtime::schema_upgrade;
            let result = match backend.as_str() {
                "sqlite" => {
                    let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
                    schema_upgrade::upgrade_sqlite(&path).await
                }
                "pgsql" => schema_upgrade::upgrade_postgres(postgres_options()?).await,
                "mysql" | "mariadb" => schema_upgrade::upgrade_mysql(mysql_options()?).await,
                _ => {
                    return Err(
                        "schema-upgrade requires DB_CONNECTION=sqlite, pgsql, mysql or mariadb".into(),
                    );
                }
            };
            return match result {
                Ok(report) => {
                    println!("{report}");
                    Ok(())
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "storage_unavailable",
                    };
                    print_refusal(reason);
                    Err("native schema upgrade refused".into())
                }
            };
        }
        if command == "upgrade-prepare-sqlite" {
            if backend != "sqlite" {
                return Err("upgrade-prepare-sqlite requires DB_CONNECTION=sqlite".into());
            }
            let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
            return match durable_workflow_server::runtime::upgrade::prepare_sqlite_source(&path).await
            {
                Ok(report) => {
                    println!("{report}");
                    Ok(())
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "upgrade_prepare_unavailable",
                    };
                    eprintln!("{reason}");
                    Err("SQLite source preparation refused".into())
                }
            };
        }
        if command == "upgrade-takeover" {
            use durable_workflow_server::runtime::upgrade::{
                queue_binding::QueueSourceConfig, takeover,
            };
            if !matches!(backend.as_str(), "sqlite" | "pgsql" | "mysql" | "mariadb") {
                eprintln!("upgrade_takeover_backend_unqualified");
                return Err("upgrade takeover refused".into());
            }
            let fingerprint = env::var("DW_UPGRADE_BACKUP_FINGERPRINT")
                .map_err(|_| "DW_UPGRADE_BACKUP_FINGERPRINT is required")?;
            // The original Laravel queue transport, as for upgrade-queue-inspect.
            let (connection, default_connection, default_queue) = (
                env::var("DW_RUST_UPGRADE_QUEUE_CONNECTION")
                    .map_err(|_| "original queue connection is required")?,
                env::var("DW_RUST_UPGRADE_QUEUE_DEFAULT_CONNECTION")
                    .map_err(|_| "original default queue connection is required")?,
                env::var("DW_RUST_UPGRADE_QUEUE_DEFAULT_QUEUE")
                    .map_err(|_| "original default transport queue is required")?,
            );
            let queues = QueueSourceConfig {
                connection: &connection,
                default_connection: &default_connection,
                default_queue: &default_queue,
            };
            let result = if backend == "pgsql" {
                takeover::take_over_postgres(postgres_options()?, &fingerprint, &queues).await
            } else if backend != "sqlite" {
                takeover::take_over_mysql(mysql_options()?, &fingerprint, &queues).await
            } else {
                let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
                takeover::take_over_sqlite(&path, &fingerprint, &queues).await
            };
            return match result {
                Ok(report) => {
                    println!("{report}");
                    Ok(())
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "upgrade_takeover_unavailable",
                    };
                    eprintln!("{reason}");
                    Err("upgrade takeover refused".into())
                }
            };
        }
        if command == "upgrade-fingerprint" {
            use durable_workflow_server::runtime::upgrade::fingerprint;
            let result = match backend.as_str() {
                "sqlite" => {
                    let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
                    fingerprint::fingerprint_sqlite_cli(&path).await
                }
                "mysql" | "mariadb" => fingerprint::fingerprint_mysql(mysql_options()?).await,
                "pgsql" => fingerprint::fingerprint_postgres(postgres_options()?).await,
                _ => {
                    return Err(
                        "upgrade fingerprint requires DB_CONNECTION=sqlite, pgsql, mysql or mariadb"
                            .into(),
                    );
                }
            };
            return match result {
                Ok(report) => {
                    println!("{report}");
                    Ok(())
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "upgrade_fingerprint_unavailable",
                    };
                    eprintln!("{reason}");
                    Err("upgrade source fingerprint refused".into())
                }
            };
        }
        if matches!(
            command.as_str(),
            "upgrade-inspect" | "upgrade-queue-inspect" | "upgrade-payload-inspect"
        ) {
            use durable_workflow_server::runtime::upgrade::{
                self, queue_binding::QueueSourceConfig,
            };
            // Apache's allocation setting is process-global and write-once.
            // This standalone command sets its small ceiling before any Avro
            // decoder is constructed; the HTTP runtime keeps its own policy.
            if command == "upgrade-payload-inspect"
                && apache_avro::util::max_allocation_bytes(65536) != 65536
            {
                return Err("upgrade_inline_codec_budget_unavailable".into());
            }
            // These describe the original Laravel queue transport, not SDK
            // task queues or a newly selected native execution destination.
            let queue_options = if command == "upgrade-queue-inspect" {
                Some((
                    env::var("DW_RUST_UPGRADE_QUEUE_CONNECTION")
                        .map_err(|_| "original queue connection is required")?,
                    env::var("DW_RUST_UPGRADE_QUEUE_DEFAULT_CONNECTION")
                        .map_err(|_| "original default queue connection is required")?,
                    env::var("DW_RUST_UPGRADE_QUEUE_DEFAULT_QUEUE")
                        .map_err(|_| "original default transport queue is required")?,
                ))
            } else {
                None
            };
            let queues =
                queue_options
                    .as_ref()
                    .map(
                        |(connection, default_connection, default_queue)| QueueSourceConfig {
                            connection,
                            default_connection,
                            default_queue,
                        },
                    );
            let result = match backend.as_str() {
                "sqlite" => {
                    let path = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
                    upgrade::inspect_sqlite_cli(
                        &path,
                        queues.as_ref(),
                        command == "upgrade-payload-inspect",
                    )
                    .await
                }
                "mysql" | "mariadb" => {
                    if command == "upgrade-payload-inspect" {
                        upgrade::inspect_mysql_payloads(mysql_options()?).await
                    } else {
                        match queues.as_ref() {
                            Some(config) => {
                                upgrade::inspect_mysql_queues(mysql_options()?, config).await
                            }
                            None => upgrade::inspect_mysql(mysql_options()?).await,
                        }
                    }
                }
                "pgsql" => {
                    if command == "upgrade-payload-inspect" {
                        upgrade::inspect_postgres_payloads(postgres_options()?).await
                    } else {
                        match queues.as_ref() {
                            Some(config) => {
                                upgrade::inspect_postgres_queues(postgres_options()?, config).await
                            }
                            None => upgrade::inspect_postgres(postgres_options()?).await,
                        }
                    }
                }
                _ => {
                    return Err(
                        "upgrade inspection requires DB_CONNECTION=sqlite, pgsql, mysql or mariadb"
                            .into(),
                    );
                }
            };
            match result {
                Ok(report) => {
                    println!("{report}");
                    if report["status"] == "unqualified" {
                        eprintln!("upgrade_source_payload_metadata_unqualified");
                        return Err("upgrade source inspection refused".into());
                    }
                }
                Err(error) => {
                    let reason = match error {
                        RuntimeError::Refused { reason, .. } => reason,
                        _ => "upgrade_inspection_unavailable",
                    };
                    eprintln!("{reason}");
                    return Err("upgrade source inspection refused".into());
                }
            }
            return Ok(());
        }
        // The published Compose file lets its administrator account add them.
        let mut triggers_missing = false;
        let result = match backend.as_str() {
            "pgsql" => {
                let options = postgres_options()?;
                if command == "schema-check" {
                    PostgresStorage::check(options).await
                } else {
                    match PostgresStorage::open(options).await {
                        Ok(storage) => {
                            storage.close().await;
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            "mysql" | "mariadb" => {
                let options = mysql_options()?;
                if command == "schema-check" {
                    MySqlStorage::check(options).await
                } else {
                    match MySqlStorage::open(options).await {
                        Ok(storage) => {
                            let lacking = storage.lacks_child_summary_triggers().await;
                            storage.close().await;
                            lacking.map(|lacking| triggers_missing = lacking)
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            _ => return Err(
                "these development schema commands require DB_CONNECTION=pgsql, mysql or mariadb"
                    .into(),
            ),
        };
        if let Err(error) = result {
            let driver = if backend == "pgsql" {
                Driver::Postgres
            } else {
                Driver::MySql
            };
            let tls_required = tls_settings(driver).is_ok_and(|(tls, _)| tls.required());
            let reason = match error {
                RuntimeError::Refused { reason, .. } => reason,
                RuntimeError::Database(_) if tls_required => database_tls::CONNECTION_FAILED.reason,
                _ => "storage_unavailable",
            };
            print_refusal(reason);
            return Err("schema command refused".into());
        }
        let triggers = if triggers_missing { ",\"child_summary_triggers\":\"missing\"" } else { "" };
        println!("{{\"backend\":\"{backend}\",\"schema_version\":2,\"status\":\"ready\"{triggers}}}");
        return Ok(());
    }
    // PHP's `env:audit` warnings, plus the contract settings whose value
    // native cannot honor.
    let audit = config_audit::audit(&environment_snapshot());
    for warning in &audit.warnings {
        eprintln!("{warning}");
    }
    if let Some(refusal) = audit.refusal() {
        return Err(refusal.into());
    }
    validate_auth_configuration()?;
    let turn_enrollment = match env::var("DW_WORKFLOW_TURN_ENROLLMENT") {
        Ok(value) => workflow_turn_enrollment(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => return Err("DW_WORKFLOW_TURN_ENROLLMENT must be text".into()),
    };
    let grouped_authoring = match env::var("DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING") {
        Ok(value) => grouped_input_authoring(Some(&value), turn_enrollment)?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => return Err("DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING must be text".into()),
    };
    let avro_json_activity_arguments = match env::var("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED") {
        Ok(value) => avro_json_activity_arguments(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED must be text".into());
        }
    };
    let avro_json_signal_input = match env::var("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED") {
        Ok(value) => avro_json_signal_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_selected_run_signal_input = match env::var("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED") {
        Ok(value) => avro_json_selected_run_signal_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_signal_with_start_input = match env::var("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED") {
        Ok(value) => avro_json_signal_with_start_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_update_input = match env::var("DW_AVRO_JSON_UPDATE_INPUT_ENABLED") {
        Ok(value) => avro_json_update_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_UPDATE_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_message_stream_input = match env::var("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED") {
        Ok(value) => avro_json_message_stream_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_activity_worker_input = match env::var("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED") {
        Ok(value) => avro_json_activity_worker_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_workflow_worker_input = match env::var("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED") {
        Ok(value) => avro_json_workflow_worker_input(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED must be text".into());
        }
    };
    let avro_json_workflow_task_responses = match env::var("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED") {
        Ok(value) => avro_json_workflow_task_responses(Some(&value), avro_json_workflow_worker_input)?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED must be text".into());
        }
    };
    let avro_json_strict_activity_workers = match env::var("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED") {
        Ok(value) => avro_json_strict_activity_workers(
            Some(&value), avro_json_activity_arguments, avro_json_activity_worker_input,
        )?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED must be text".into());
        }
    };
    let avro_json_strict_workflow_workers = match env::var("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED") {
        Ok(value) => avro_json_strict_workflow_workers(
            Some(&value), avro_json_workflow_worker_input, avro_json_workflow_task_responses,
        )?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED must be text".into());
        }
    };
    let activity_failure_causes = match env::var("DW_ACTIVITY_FAILURE_CAUSES_ENABLED") {
        Ok(value) => activity_failure_causes(Some(&value))?,
        Err(env::VarError::NotPresent) => false,
        Err(env::VarError::NotUnicode(_)) => {
            return Err("DW_ACTIVITY_FAILURE_CAUSES_ENABLED must be text".into());
        }
    };
    // Every authentication setting is read before storage is selected, so an
    // unreadable value is refused as authentication configuration.
    let (anonymous, runtime_credentials) = (anonymous_driver()?, runtime_credentials_enabled()?);
    // Published PHP reads each token under its `DW_*` name, or else its
    // legacy `WORKFLOW_SERVER_*` name, so an unchanged deployment starts.
    let worker_token = token_setting("DW_WORKER_TOKEN", "WORKFLOW_SERVER_WORKER_TOKEN")?;
    let operator_token = token_setting("DW_OPERATOR_TOKEN", "WORKFLOW_SERVER_OPERATOR_TOKEN")?;
    let admin_token = token_setting("DW_ADMIN_TOKEN", "WORKFLOW_SERVER_ADMIN_TOKEN")?;
    let metrics_token = metrics_token_setting()?;
    let viewer_token = native_token_setting("DW_VIEWER_TOKEN")?;
    let token = auth_setting("DW_AUTH_TOKEN", "WORKFLOW_SERVER_AUTH_TOKEN")?
        .ok_or("DW_AUTH_TOKEN (or WORKFLOW_SERVER_AUTH_TOKEN) is required. Set it to a secret of your own. Clients and workers send it to the Server.")?;
    if token.trim().is_empty() {
        return Err("DW_AUTH_TOKEN must not be empty".into());
    }
    token_shape("DW_AUTH_TOKEN", "WORKFLOW_SERVER_AUTH_TOKEN", &token)?;
    distinct_metrics_token(
        metrics_token.as_deref(),
        &[Some(token.as_str()), worker_token.as_deref(), operator_token.as_deref(), admin_token.as_deref()],
    )?;
    distinct_viewer_token(
        viewer_token.as_deref(),
        &[Some(token.as_str()), worker_token.as_deref(), operator_token.as_deref(), admin_token.as_deref(), metrics_token.as_deref()],
    )?;
    if let Some(warning) = legacy_only_token_warning(
        anonymous,
        runtime_credentials,
        &[worker_token.as_deref(), operator_token.as_deref(), admin_token.as_deref()],
        viewer_token.as_deref(),
        metrics_token.as_deref(),
    ) {
        eprintln!("{warning}");
    }
    // Server #1746 (slice 4): the operator's invocable carriers, refused
    // before storage opens. Errors name the setting and the rule, never a
    // secret value. `Runtime::open` loads the same file into its store before
    // its service-call recovery loop starts, so a lapsed carrier dispatch is
    // never recovered without its carrier.
    let invocable_carriers = durable_workflow_server::runtime::InvocableCarriers::from_setting(
        env::var(durable_workflow_server::runtime::invocable_http::SETTING).ok().as_deref(),
        &|name| env::var(name).ok(),
    )?;
    for carrier in invocable_carriers.summary() {
        eprintln!("Invocable carrier {carrier}");
    }
    // DW_AUTH_FAILURE_* and DW_TRUSTED_PROXIES, refused before storage opens.
    let auth_guard = durable_workflow_server::runtime::AuthGuardSettings::from_lookup(|key| env::var(key).ok())?;
    // DW_WATERLINE_* (server#1691), refused before storage opens.
    let waterline = durable_workflow_server::runtime::WaterlineSettings::from_lookup(|key| env::var(key).ok())?;
    // A build without the UI refuses DW_WATERLINE_ENABLED=true, also before
    // storage opens, rather than serving a Waterline without pages.
    let waterline_ui = durable_workflow_server::runtime::WaterlineUi::for_startup(
        waterline.is_some(),
        durable_workflow_server::runtime::WaterlineUi::embedded(),
    )?;
    let waterline_ui_size = waterline_ui.as_ref().map(durable_workflow_server::runtime::WaterlineUi::size);
    let address: SocketAddr = env::var("DW_BIND_ADDRESS")
        .unwrap_or_else(|_| "127.0.0.1:8080".into())
        .parse()?;
    let runtime = match env::var("DB_CONNECTION")
        .unwrap_or_else(|_| "sqlite".into())
        .as_str()
    {
        "sqlite" => {
            let database = env::var("DB_DATABASE").map_err(|_| "DB_DATABASE is required")?;
            Runtime::open(&database, token).await?
        }
        "pgsql" => {
            let (tls, _) = tls_settings(Driver::Postgres)?;
            let options = postgres_options()?;
            let Some(runtime) =
                open_when_reachable(|| Runtime::open_postgres(options.clone(), token.clone()))
                    .await
                    .map_err(|error| tls_connection_error(&tls, error))?
            else {
                return Ok(());
            };
            database_tls::record(&tls);
            runtime
        }
        "mysql" | "mariadb" => {
            let (tls, _) = tls_settings(Driver::MySql)?;
            let options = mysql_options()?;
            let Some(runtime) =
                open_when_reachable(|| Runtime::open_mysql(options.clone(), token.clone()))
                    .await
                    .map_err(|error| tls_connection_error(&tls, error))?
            else {
                return Ok(());
            };
            database_tls::record(&tls);
            runtime
        }
        _ => {
            return Err("unsupported development database".into());
        }
    };
    let runtime = runtime
        .with_role_tokens(worker_token, operator_token, admin_token)
        .with_metrics_token(metrics_token)
        .with_viewer_token(viewer_token)
        .with_waterline(waterline.clone())
        .with_waterline_ui(waterline_ui)
        .with_auth_options(anonymous, runtime_credentials)
        .with_auth_guard(auth_guard)
        .with_avro_json_activity_poll(avro_json_activity_arguments)
        .with_avro_json_signal_input(avro_json_signal_input)
        .with_avro_json_selected_run_signal_input(avro_json_selected_run_signal_input)
        .with_avro_json_signal_with_start_input(avro_json_signal_with_start_input)
        .with_avro_json_update_input(avro_json_update_input)
        .with_avro_json_message_stream_input(avro_json_message_stream_input)
        .with_avro_json_activity_worker_input(avro_json_activity_worker_input)
        .with_avro_json_workflow_worker_input(avro_json_workflow_worker_input)
        .with_avro_json_workflow_task_responses(avro_json_workflow_task_responses)
        .with_avro_json_strict_workflow_workers(avro_json_strict_workflow_workers)
        .with_avro_json_strict_activity_workers(avro_json_strict_activity_workers)
        .with_activity_failure_causes(activity_failure_causes)
        .with_observability_context(matches!(env::var("DW_OBSERVABILITY_CONTEXT_ENABLED").as_deref(), Ok("1" | "true")));
    let runtime = if grouped_authoring {
        runtime.with_group_input_rollout()
    } else if turn_enrollment {
        runtime.with_workflow_turn_rollout()
    } else {
        runtime.with_workflow_turn_replay()
    };
    let listener = tokio::net::TcpListener::bind(address).await?;
    // A release build names its version; a source build stays a development runtime.
    match option_env!("DW_SERVER_VERSION").filter(|version| !version.is_empty()) {
        Some(version) => eprintln!(
            "Durable Workflow native server {version} listening on {}",
            listener.local_addr()?
        ),
        None => eprintln!(
            "Rust development runtime listening on {}",
            listener.local_addr()?
        ),
    }
    if let (Some(waterline), Some((files, bytes))) = (&waterline, waterline_ui_size) {
        eprintln!(
            "Waterline UI at {}/ ({files} files, {} KiB)",
            waterline.base_path,
            bytes.div_ceil(1024)
        );
    }
    durable_workflow_server::runtime::http_server::serve(
        listener,
        router(runtime.clone()),
        durable_workflow_server::runtime::http_server::header_read_timeout(),
        shutdown_signal(),
    )
    .await?;
    runtime.close().await;
    Ok(())
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn workflow_turn_enrollment_defaults_off_and_rejects_invalid_settings() {
        assert!(!workflow_turn_enrollment(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(workflow_turn_enrollment(Some(value)).unwrap(), enabled);
        }
        assert!(workflow_turn_enrollment(Some("unknown")).is_err());
    }

    #[test]
    fn grouped_input_authoring_is_explicit_and_requires_turn_enrollment() {
        assert!(!grouped_input_authoring(None, true).unwrap());
        assert!(!grouped_input_authoring(Some("false"), false).unwrap());
        assert!(grouped_input_authoring(Some("on"), true).is_err());
        assert!(grouped_input_authoring(Some("true"), false).is_err());
        assert!(grouped_input_authoring(Some("true"), true).unwrap());
    }

    #[test]
    fn avro_json_activity_arguments_default_off_and_require_an_explicit_setting() {
        assert!(!avro_json_activity_arguments(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_activity_arguments(Some(value)).unwrap(), enabled);
        }
        assert!(avro_json_activity_arguments(Some("on")).is_err());
        assert!(avro_json_activity_arguments(Some("")).is_err());
    }

    #[test]
    fn activity_failure_causes_default_off_and_require_an_explicit_setting() {
        assert!(!activity_failure_causes(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false), (" true ", true)] {
            assert_eq!(activity_failure_causes(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes", "TRUE"] {
            assert_eq!(
                activity_failure_causes(Some(invalid)),
                Err("DW_ACTIVITY_FAILURE_CAUSES_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_signal_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_signal_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_signal_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_signal_input(Some(invalid)),
                Err("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_selected_run_signal_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_selected_run_signal_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_selected_run_signal_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_selected_run_signal_input(Some(invalid)),
                Err("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_strict_activity_workers_defaults_off_and_requires_both_avro_json_worker_switches() {
        assert!(!avro_json_strict_activity_workers(None, false, false).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_strict_activity_workers(Some(value), true, true).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_strict_activity_workers(Some(invalid), true, true),
                Err("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED must be true, false, 1 or 0"),
            );
        }
        for (arguments, input) in [(false, true), (true, false), (false, false)] {
            assert!(avro_json_strict_activity_workers(Some("true"), arguments, input).unwrap_err().contains("requires"));
            assert!(!avro_json_strict_activity_workers(Some("false"), arguments, input).unwrap());
        }
    }

    #[test]
    fn avro_json_strict_workflow_workers_defaults_off_and_requires_both_workflow_switches() {
        assert!(!avro_json_strict_workflow_workers(None, false, false).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_strict_workflow_workers(Some(value), true, true).unwrap(), enabled);
        }
        for invalid in ["yes", "", "TRUE "] {
            assert_eq!(
                avro_json_strict_workflow_workers(Some(invalid), true, true),
                Err("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED must be true, false, 1 or 0"),
            );
        }
        for (input, responses) in [(false, false), (true, false), (false, true)] {
            assert!(avro_json_strict_workflow_workers(Some("true"), input, responses).unwrap_err().contains("requires"));
            assert!(!avro_json_strict_workflow_workers(Some("false"), input, responses).unwrap());
        }
    }

    #[test]
    fn avro_json_workflow_task_responses_defaults_off_and_requires_workflow_worker_input() {
        assert!(!avro_json_workflow_task_responses(None, false).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_workflow_task_responses(Some(value), true).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes", "TRUE "] {
            assert_eq!(
                avro_json_workflow_task_responses(Some(invalid), true),
                Err("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED must be true, false, 1 or 0"),
            );
        }
        assert!(avro_json_workflow_task_responses(Some("true"), false).unwrap_err().contains("requires"));
        assert!(!avro_json_workflow_task_responses(Some("false"), false).unwrap());
    }

    #[test]
    fn avro_json_workflow_worker_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_workflow_worker_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_workflow_worker_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes", "TRUE "] {
            assert_eq!(
                avro_json_workflow_worker_input(Some(invalid)),
                Err("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_activity_worker_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_activity_worker_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_activity_worker_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_activity_worker_input(Some(invalid)),
                Err("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_signal_with_start_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_signal_with_start_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_signal_with_start_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_signal_with_start_input(Some(invalid)),
                Err("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_update_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_update_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_update_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_update_input(Some(invalid)),
                Err("DW_AVRO_JSON_UPDATE_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn avro_json_message_stream_input_defaults_off_and_requires_an_explicit_setting() {
        assert!(!avro_json_message_stream_input(None).unwrap());
        for (value, enabled) in [("true", true), ("1", true), ("false", false), ("0", false)] {
            assert_eq!(avro_json_message_stream_input(Some(value)).unwrap(), enabled);
        }
        for invalid in ["on", "", "yes"] {
            assert_eq!(
                avro_json_message_stream_input(Some(invalid)),
                Err("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED must be true, false, 1 or 0"),
            );
        }
    }

    #[test]
    fn tokens_with_stray_whitespace_are_refused_without_their_value() {
        assert!(token_shape("DW_AUTH_TOKEN", "WORKFLOW_SERVER_AUTH_TOKEN", "s3cret-token").is_ok());
        for token in ["s3cret-token\n", " s3cret-token", "s3cret-token\t", "s3cret\u{7}token"] {
            let refusal = token_shape("DW_WORKER_TOKEN", "WORKFLOW_SERVER_WORKER_TOKEN", token).unwrap_err();
            assert!(refusal.starts_with("DW_WORKER_TOKEN (or WORKFLOW_SERVER_WORKER_TOKEN) has"), "{refusal}");
            assert!(!refusal.contains("s3cret"), "{refusal}");
        }
    }

    #[test]
    fn only_an_unreachable_database_is_awaited() {
        let refused = || std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(unreachable(&RuntimeError::Database(sqlx::Error::Io(refused()))));
        assert!(unreachable(&RuntimeError::Database(sqlx::Error::PoolTimedOut)));
        assert!(unreachable(&RuntimeError::Migration(
            sqlx::migrate::MigrateError::Execute(sqlx::Error::Io(refused()))
        )));
        assert!(!unreachable(&RuntimeError::Database(sqlx::Error::Configuration(
            "bad url".into()
        ))));
        assert!(!unreachable(&RuntimeError::Database(sqlx::Error::RowNotFound)));
        assert!(!unreachable(&RuntimeError::Io(refused())));
    }

    #[test]
    fn the_metrics_token_must_be_its_own_secret() {
        assert_eq!(distinct_metrics_token(None, &[Some("auth"), None]), Ok(()));
        assert_eq!(distinct_metrics_token(Some("scrape"), &[Some("auth"), Some("worker"), None, None]), Ok(()));
        for others in [[Some("scrape"), None], [Some("auth"), Some("scrape")]] {
            let refusal = distinct_metrics_token(Some("scrape"), &others).unwrap_err();
            assert!(refusal.starts_with("DW_METRICS_TOKEN must differ"), "{refusal}");
            assert!(!refusal.contains("scrape\""), "{refusal}");
        }
    }

    #[test]
    fn the_viewer_token_must_be_its_own_secret() {
        assert_eq!(distinct_viewer_token(None, &[Some("auth"), None]), Ok(()));
        assert_eq!(distinct_viewer_token(Some("read"), &[Some("auth"), Some("operator"), None, Some("scrape")]), Ok(()));
        for others in [[Some("read"), None], [Some("auth"), Some("read")]] {
            let refusal = distinct_viewer_token(Some("read"), &others).unwrap_err();
            assert!(refusal.starts_with("DW_VIEWER_TOKEN must differ"), "{refusal}");
        }
    }

    #[test]
    fn a_release_build_refuses_the_none_driver() {
        assert_eq!(auth_driver_allowed("token", true), Ok(()));
        assert_eq!(auth_driver_allowed("token", false), Ok(()));
        assert_eq!(auth_driver_allowed("none", false), Ok(()));
        assert!(auth_driver_allowed("none", true).unwrap_err().contains("refused in a release build"));
        assert!(auth_driver_allowed("signature", true).is_err());
        assert!(auth_driver_allowed("signature", false).is_err());
    }

    #[test]
    fn legacy_only_token_emits_a_startup_warning() {
        let warning = legacy_only_token_warning(false, false, &[None, None, None], None, None)
            .expect("legacy-only config warns");
        assert!(warning.contains("DW_AUTH_TOKEN"));
        assert!(warning.contains("DW_WORKER_TOKEN"));
        assert!(legacy_only_token_warning(false, false, &[Some("w"), None, None], None, None).is_none());
        assert!(legacy_only_token_warning(false, false, &[None, Some("o"), None], None, None).is_none());
        assert!(legacy_only_token_warning(false, false, &[None, None, Some("a")], None, None).is_none());
        assert!(legacy_only_token_warning(false, false, &[None, None, None], Some("v"), None).is_none());
        assert!(legacy_only_token_warning(false, false, &[None, None, None], None, Some("m")).is_none());
        assert!(legacy_only_token_warning(false, true, &[None, None, None], None, None).is_none());
        assert!(legacy_only_token_warning(true, false, &[None, None, None], None, None).is_none());
    }
}

