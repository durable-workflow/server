use std::{env, error::Error, net::SocketAddr, str::FromStr};

use durable_workflow_server::database_tls::{self, Driver, Settings};
use durable_workflow_server::{settings, statement_cache};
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

/// The kind of database: SQLite unless `DB_CONNECTION` names another, for the
/// Server and for every command.
fn database_backend() -> String {
    env::var("DB_CONNECTION").unwrap_or_else(|_| "sqlite".into())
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

/// An authentication token, as it is: one with surrounding whitespace, a
/// control character or quotes is refused, because it would never match an
/// `Authorization` header (Server #554). A Kubernetes Secret written with
/// `echo` ends in a newline. The refusal names the setting, never the value.
fn token_setting(name: &str) -> Result<Option<String>, String> {
    let token = env::var(name).ok().filter(|token| !token.is_empty());
    token.as_deref().map_or(Ok(()), |token| token_shape(name, token))?;
    Ok(token)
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

fn token_shape(name: &str, token: &str) -> Result<(), String> {
    if token.trim() != token || token.chars().any(char::is_control) {
        return Err(format!("{name} has leading or trailing whitespace or a control character, such as a trailing newline from a Secret file; remove it"));
    }
    if token.starts_with(['"', '\'']) {
        return Err(format!("{name} starts with a quote; write the value without quotes"));
    }
    Ok(())
}

/// Whether the switch `name` is on. It can only be on together with every
/// switch in `needs`.
fn switch(is_on: impl Fn(&str) -> bool, name: &str, needs: &[&str]) -> Result<bool, String> {
    let on = is_on(name);
    match needs.iter().find(|needed| on && !is_on(needed)) {
        Some(missing) => Err(format!("{name} requires {missing}")),
        None => Ok(on),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AvroJsonSwitches {
    activity_arguments: bool,
    signal_input: bool,
    selected_run_signal_input: bool,
    signal_with_start_input: bool,
    update_input: bool,
    message_stream_input: bool,
    activity_worker_input: bool,
    workflow_worker_input: bool,
    workflow_task_responses: bool,
    strict_activity_workers: bool,
    strict_workflow_workers: bool,
}

/// Whether a default-on switch that depends on other switches is on.
/// When unset (`None`), it follows its prerequisites so disabling a
/// prerequisite alone does not refuse startup. When explicitly `true`,
/// every prerequisite must also be on.
fn dependent_switch(
    explicit: Option<bool>,
    name: &str,
    needs: &[(&str, bool)],
) -> Result<bool, String> {
    match explicit {
        Some(false) => Ok(false),
        Some(true) => match needs.iter().find(|(_, on)| !on) {
            Some((missing, _)) => Err(format!("{name} requires {missing}")),
            None => Ok(true),
        },
        None => Ok(needs.iter().all(|(_, on)| *on)),
    }
}

/// Resolves all eleven Avro JSON startup switches (Server #2046). Each
/// defaults to on and stays an off switch. The dependent response and strict
/// switches follow their prerequisites when unset, and refuse startup when
/// explicitly set to `true` without a prerequisite.
fn resolve_avro_json_switches(
    read: impl Fn(&str) -> Option<bool>,
) -> Result<AvroJsonSwitches, String> {
    let default_on = |name: &str| read(name).unwrap_or(true);
    let activity_arguments = default_on("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED");
    let signal_input = default_on("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED");
    let selected_run_signal_input = default_on("DW_AVRO_JSON_SELECTED_RUN_SIGNAL_INPUT_ENABLED");
    let signal_with_start_input = default_on("DW_AVRO_JSON_SIGNAL_WITH_START_INPUT_ENABLED");
    let update_input = default_on("DW_AVRO_JSON_UPDATE_INPUT_ENABLED");
    let message_stream_input = default_on("DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED");
    let activity_worker_input = default_on("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED");
    let workflow_worker_input = default_on("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED");
    // A worker that reads Avro JSON must also be able to write it, and a
    // strict worker (Server #1598) reads and writes nothing else.
    let workflow_task_responses = dependent_switch(
        read("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED"),
        "DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED",
        &[("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED", workflow_worker_input)],
    )?;
    let strict_activity_workers = dependent_switch(
        read("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED"),
        "DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED",
        &[
            ("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED", activity_arguments),
            ("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED", activity_worker_input),
        ],
    )?;
    let strict_workflow_workers = dependent_switch(
        read("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED"),
        "DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED",
        &[
            ("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED", workflow_worker_input),
            ("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED", workflow_task_responses),
        ],
    )?;
    Ok(AvroJsonSwitches {
        activity_arguments,
        signal_input,
        selected_run_signal_input,
        signal_with_start_input,
        update_input,
        message_stream_input,
        activity_worker_input,
        workflow_worker_input,
        workflow_task_responses,
        strict_activity_workers,
        strict_workflow_workers,
    })
}

/// The token driver always; the `none` driver, which admits every request as
/// an administrator, only in a development build.
fn auth_driver_allowed(driver: &str, release: bool) -> Result<(), &'static str> {
    match driver {
        "token" => Ok(()),
        "none" if !release => Ok(()),
        "none" => Err("DW_AUTH_DRIVER=none is refused in a release build; it admits every request as an administrator"),
        _ => Err("DW_AUTH_DRIVER must be `token`"),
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
    let backend = database_backend();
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
    if !release_build() && !settings::flag("DW_RUST_EXPERIMENTAL", false) {
        return Err("Rust development build requires DW_RUST_EXPERIMENTAL=1; release builds do not".into());
    }
    if env::args().nth(1).as_deref() == Some("backup-hold") {
        return backup_hold_command().await;
    }
    if env::args().nth(1).as_deref() == Some("history-archive") {
        return history_archive_command();
    }
    if let Some(command) = env::args().nth(1) {
        if env::args().count() != 2 || !matches!(command.as_str(), "schema-bootstrap" | "schema-check" | "schema-upgrade") {
            return Err(format!(
                "unknown command {command}. The commands are schema-bootstrap, schema-check, schema-upgrade, backup-hold and history-archive."
            ).into());
        }
        let backend = database_backend();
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
                            storage.close().await;
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
            }
            _ => return Err(format!(
                "{command} is for DB_CONNECTION=pgsql, mysql or mariadb. With SQLite, the Server creates and checks its file when it starts."
            ).into()),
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
        println!("{{\"backend\":\"{backend}\",\"schema_version\":2,\"status\":\"ready\"}}");
        return Ok(());
    }
    if let Some(warning) = settings::check(env::vars_os())? {
        eprintln!("{warning}");
    }
    let on = |name: &str| settings::flag(name, false);
    let turn_enrollment = on("DW_WORKFLOW_TURN_ENROLLMENT");
    let grouped_authoring = switch(on, "DW_GROUPED_WORKFLOW_TURN_INPUT_AUTHORING", &["DW_WORKFLOW_TURN_ENROLLMENT"])?;
    let avro_json = resolve_avro_json_switches(settings::optional_flag)?;
    let driver = settings::text("DW_AUTH_DRIVER").unwrap_or_else(|| "token".into());
    auth_driver_allowed(&driver, release_build())?;
    let (anonymous, runtime_credentials) = (driver == "none", on("DW_RUNTIME_CREDENTIALS_ENABLED"));
    let worker_token = token_setting("DW_WORKER_TOKEN")?;
    let operator_token = token_setting("DW_OPERATOR_TOKEN")?;
    let admin_token = token_setting("DW_ADMIN_TOKEN")?;
    let metrics_token = token_setting("DW_METRICS_TOKEN")?;
    let viewer_token = token_setting("DW_VIEWER_TOKEN")?;
    let token = token_setting("DW_AUTH_TOKEN")?
        .ok_or("DW_AUTH_TOKEN is required. Set it to a secret of your own. Clients and workers send it to the Server.")?;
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
    let address: SocketAddr = settings::text("DW_BIND_ADDRESS")
        .unwrap_or_else(|| "127.0.0.1:8080".into())
        .parse()
        .map_err(|_| "DW_BIND_ADDRESS must be an IP address and a port, such as 0.0.0.0:8080")?;
    let runtime = match database_backend().as_str()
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
        .with_avro_json_activity_poll(avro_json.activity_arguments)
        .with_avro_json_signal_input(avro_json.signal_input)
        .with_avro_json_selected_run_signal_input(avro_json.selected_run_signal_input)
        .with_avro_json_signal_with_start_input(avro_json.signal_with_start_input)
        .with_avro_json_update_input(avro_json.update_input)
        .with_avro_json_message_stream_input(avro_json.message_stream_input)
        .with_avro_json_activity_worker_input(avro_json.activity_worker_input)
        .with_avro_json_workflow_worker_input(avro_json.workflow_worker_input)
        .with_avro_json_workflow_task_responses(avro_json.workflow_task_responses)
        .with_avro_json_strict_workflow_workers(avro_json.strict_workflow_workers)
        .with_avro_json_strict_activity_workers(avro_json.strict_activity_workers)
        .with_activity_failure_causes(on("DW_ACTIVITY_FAILURE_CAUSES_ENABLED"))
        .with_observability_context(on("DW_OBSERVABILITY_CONTEXT_ENABLED"));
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
        async {
            shutdown_signal().await;
            runtime.end_polls();
        },
    )
    .await?;
    runtime.close().await;
    Ok(())
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn a_switch_refuses_to_be_on_without_what_it_needs() {
        let with = |on: &'static [&'static str]| move |name: &str| on.contains(&name);
        assert_eq!(switch(with(&[]), "A", &["B"]), Ok(false));
        assert_eq!(switch(with(&["B"]), "A", &["B"]), Ok(false));
        assert_eq!(switch(with(&["A", "B", "C"]), "A", &["B", "C"]), Ok(true));
        assert_eq!(switch(with(&["A", "B"]), "A", &["B", "C"]), Err("A requires C".into()));
    }

    #[test]
    fn avro_json_switches_default_on_and_dependents_follow_prerequisites_when_unset() {
        let lookup = |entries: &'static [(&'static str, bool)]| {
            move |name: &str| entries.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
        };

        // Unset: all eleven switches are on.
        assert_eq!(
            resolve_avro_json_switches(lookup(&[])),
            Ok(AvroJsonSwitches {
                activity_arguments: true,
                signal_input: true,
                selected_run_signal_input: true,
                signal_with_start_input: true,
                update_input: true,
                message_stream_input: true,
                activity_worker_input: true,
                workflow_worker_input: true,
                workflow_task_responses: true,
                strict_activity_workers: true,
                strict_workflow_workers: true,
            })
        );

        // Turning off only DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED turns off
        // unset DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED instead of refusing startup.
        let activity_input_off = resolve_avro_json_switches(lookup(&[(
            "DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED",
            false,
        )]))
        .expect("dependent strict switch follows prerequisite");
        assert!(!activity_input_off.activity_worker_input);
        assert!(!activity_input_off.strict_activity_workers);
        assert!(activity_input_off.activity_arguments);
        assert!(activity_input_off.strict_workflow_workers);

        // Turning off only DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED does the same.
        let activity_args_off = resolve_avro_json_switches(lookup(&[(
            "DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED",
            false,
        )]))
        .expect("dependent strict switch follows activity arguments prerequisite");
        assert!(!activity_args_off.activity_arguments);
        assert!(!activity_args_off.strict_activity_workers);
        assert!(activity_args_off.activity_worker_input);

        // Turning off only DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED turns off both
        // unset DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED and
        // DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED cleanly.
        let wf_input_off = resolve_avro_json_switches(lookup(&[(
            "DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED",
            false,
        )]))
        .expect("dependent workflow switches follow prerequisite");
        assert!(!wf_input_off.workflow_worker_input);
        assert!(!wf_input_off.workflow_task_responses);
        assert!(!wf_input_off.strict_workflow_workers);
        assert!(wf_input_off.strict_activity_workers);

        // Turning off only DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED turns off
        // unset DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED while keeping workflow input on.
        let wf_resp_off = resolve_avro_json_switches(lookup(&[(
            "DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED",
            false,
        )]))
        .expect("strict workflow switch follows responses prerequisite");
        assert!(wf_resp_off.workflow_worker_input);
        assert!(!wf_resp_off.workflow_task_responses);
        assert!(!wf_resp_off.strict_workflow_workers);

        // Explicitly setting a dependent switch to false keeps its prerequisites on.
        let strict_off = resolve_avro_json_switches(lookup(&[(
            "DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED",
            false,
        )]))
        .expect("explicit false turns off only strict activity workers");
        assert!(strict_off.activity_arguments);
        assert!(strict_off.activity_worker_input);
        assert!(!strict_off.strict_activity_workers);

        // Explicitly setting a dependent switch to true without its prerequisite refuses startup.
        assert_eq!(
            resolve_avro_json_switches(lookup(&[
                ("DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED", false),
                ("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED", true),
            ])),
            Err("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED requires DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED".into())
        );
        assert_eq!(
            resolve_avro_json_switches(lookup(&[
                ("DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED", false),
                ("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED", true),
            ])),
            Err("DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED requires DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED".into())
        );
        assert_eq!(
            resolve_avro_json_switches(lookup(&[
                ("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED", false),
                ("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED", true),
            ])),
            Err("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED requires DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED".into())
        );
        assert_eq!(
            resolve_avro_json_switches(lookup(&[
                ("DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED", false),
                ("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED", true),
            ])),
            Err("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED requires DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED".into())
        );
        assert_eq!(
            resolve_avro_json_switches(lookup(&[
                ("DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED", false),
                ("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED", true),
            ])),
            Err("DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED requires DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED".into())
        );
    }

    #[test]
    fn tokens_with_stray_whitespace_or_quotes_are_refused_without_their_value() {
        assert!(token_shape("DW_AUTH_TOKEN", "s3cret-token").is_ok());
        for token in ["s3cret-token\n", " s3cret-token", "s3cret-token\t", "s3cret\u{7}token", "\"s3cret\"", "'s3cret'"] {
            let refusal = token_shape("DW_WORKER_TOKEN", token).unwrap_err();
            assert!(refusal.starts_with("DW_WORKER_TOKEN "), "{refusal}");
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

