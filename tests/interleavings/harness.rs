//! One in-process Native Server per execution: a fresh database, the router
//! behind the published-spec checker, the simulated clock and a log of every
//! exchange.

use super::*;
use durable_workflow_server::runtime::{Runtime, router, simulation};
use sqlx::{ConnectOptions, MySql, Postgres, migrate::MigrateDatabase, mysql::MySqlConnectOptions, postgres::PgConnectOptions};
use std::str::FromStr;

pub(crate) const TOKEN: &str = "explorer-token";
pub(crate) const WORKER_PROTOCOL: &str = "1.20";

enum Database {
    Sqlite(tempfile::TempDir),
    Postgres { options: Box<PgConnectOptions>, url: String },
    MySql { options: Box<MySqlConnectOptions>, url: String },
}

/// The backend this process explores on, named for reports.
pub(crate) fn backend() -> &'static str {
    if std::env::var_os("DW_EXECUTION_MYSQL_URL").is_some() {
        "mysql"
    } else if std::env::var_os("DW_EXECUTION_POSTGRES_URL").is_some() {
        "postgres"
    } else {
        "sqlite"
    }
}

impl Database {
    async fn new() -> Self {
        let name = format!("dw_explorer_{}", ulid::Ulid::new().to_string().to_lowercase());
        if let Ok(url) = std::env::var("DW_EXECUTION_MYSQL_URL") {
            let options = MySqlConnectOptions::from_str(&url).unwrap().database(&name).timezone(Some("+00:00".into()));
            let url = options.to_url_lossy().to_string();
            MySql::create_database(&url).await.unwrap();
            return Self::MySql { options: Box::new(options), url };
        }
        if let Ok(url) = std::env::var("DW_EXECUTION_POSTGRES_URL") {
            let options = PgConnectOptions::from_str(&url).unwrap().database(&name);
            let url = options.to_url_lossy().to_string();
            Postgres::create_database(&url).await.unwrap();
            return Self::Postgres { options: Box::new(options), url };
        }
        let directory = tempfile::tempdir().unwrap();
        for (name, source) in sqlite_template().await {
            std::fs::copy(source, directory.path().join(name)).unwrap();
        }
        Self::Sqlite(directory)
    }

    async fn open(&self) -> Runtime {
        match self {
            Self::Sqlite(dir) => Runtime::open(dir.path().join("runtime.sqlite").to_str().unwrap(), TOKEN.into()).await,
            Self::Postgres { options, .. } => Runtime::open_postgres(options.as_ref().clone(), TOKEN.into()).await,
            Self::MySql { options, .. } => Runtime::open_mysql(options.as_ref().clone(), TOKEN.into()).await,
        }
        .expect("open the explorer runtime")
    }

    async fn remove(self) {
        match self {
            Self::Sqlite(dir) if std::env::var_os("DW_EXPLORER_KEEP").is_some() => {
                eprintln!("kept the database in {}", dir.keep().display());
            }
            Self::Sqlite(dir) => drop(dir),
            Self::Postgres { url, .. } => {
                let _ = Postgres::force_drop_database(&url).await;
            }
            Self::MySql { url, .. } => {
                let _ = MySql::drop_database(&url).await;
            }
        }
    }
}

/// A migrated SQLite database that each execution copies instead of
/// migrating its own: the files of a runtime opened once and closed.
async fn sqlite_template() -> Vec<(std::ffi::OsString, std::path::PathBuf)> {
    static TEMPLATE: tokio::sync::OnceCell<(tempfile::TempDir, Vec<(std::ffi::OsString, std::path::PathBuf)>)> =
        tokio::sync::OnceCell::const_new();
    let (_, files) = TEMPLATE
        .get_or_init(|| async {
            let directory = tempfile::tempdir().unwrap();
            let runtime = Runtime::open(directory.path().join("runtime.sqlite").to_str().unwrap(), TOKEN.into()).await.unwrap();
            runtime.close().await;
            let files = std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap())
                .map(|entry| (entry.file_name(), entry.path()))
                .collect();
            (directory, files)
        })
        .await;
    files.clone()
}

/// The most that the simulated clock goes on during one exchange. A slow machine
/// then ends none of the pauses, of which the shortest lasts a second.
const EXCHANGE_MS: i64 = 20;

/// One exchange, kept for the failure report.
#[derive(Clone)]
pub(crate) struct Exchange {
    pub(crate) line: String,
}

pub(crate) struct Server {
    pub(crate) runtime: Runtime,
    app: Router,
    /// The same router without the spec checker, for replaying a prefix
    /// whose exchanges were checked when it was first explored.
    plain: Router,
    /// Whether exchanges go through the spec checker now.
    pub(crate) specs: bool,
    database: Option<Database>,
    pub(crate) exchanges: Vec<Exchange>,
    /// Simulated seconds this execution moved the clock.
    pub(crate) advanced_seconds: i64,
    /// The first response at or above 500, or that was not JSON.
    pub(crate) server_error: Option<String>,
    /// The registered worker's heartbeat, sent whenever the clock moves:
    /// a live worker heartbeats every 10 seconds, and the Server offers
    /// update tasks only to a worker heard from in the last 60.
    pub(crate) heartbeat: Option<Value>,
    /// The longest exchange, in real time.
    pub(crate) slowest: (std::time::Duration, String),
    /// Two Servers on one database: the one that hands out tasks and does the
    /// maintenance has a clock that is this far ahead of the one that gets
    /// everything else.
    hands_out_ahead_ms: i64,
}

/// How far apart the clocks of two Servers are (`DW_EXPLORER_CLOCKS`, in
/// milliseconds). 0 is one Server. There's no other direction: a slower Server
/// hands a task out only after that time, and the model expects it at once.
pub(crate) fn clocks_apart_ms() -> i64 {
    std::env::var("DW_EXPLORER_CLOCKS").ok().filter(|ms| !ms.trim().is_empty())
        .map_or(0, |ms| ms.trim().parse::<u32>().expect("DW_EXPLORER_CLOCKS: milliseconds").into())
}

impl Server {
    pub(crate) async fn open(check_specs: bool) -> Self {
        simulation::reset();
        let database = Database::new().await;
        let runtime = database.open().await;
        let plain = router(runtime.clone());
        let app = if check_specs { published_schemas::checked(router(runtime.clone())) } else { plain.clone() };
        Self {
            runtime,
            app,
            plain,
            specs: true,
            database: Some(database),
            exchanges: Vec::new(),
            advanced_seconds: 0,
            server_error: None,
            heartbeat: None,
            slowest: Default::default(),
            hands_out_ahead_ms: clocks_apart_ms(),
        }
    }

    pub(crate) async fn close(mut self) {
        self.runtime.close().await;
        if let Some(database) = self.database.take() {
            database.remove().await;
        }
        simulation::reset();
    }

    pub(crate) async fn call(&mut self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let started = std::time::Instant::now();
        simulation::limit_clock_ms(EXCHANGE_MS);
        let ahead = if path.ends_with("/poll") { self.hands_out_ahead_ms } else { 0 };
        simulation::advance_clock_ms(ahead);
        let (status, answer) = exchange(self.router(), method.to_owned(), path.to_owned(), body.clone()).await;
        simulation::advance_clock_ms(-ahead);
        if started.elapsed() > self.slowest.0 {
            self.slowest = (started.elapsed(), format!("{method} {path}"));
        }
        self.record(method, path, &body, status, &answer);
        (status, answer)
    }

    /// The same exchange as a `'static` future, for a call that waits on
    /// the worker (a query). Record its answer with [`Self::record`].
    pub(crate) fn detached(
        &self,
        method: &str,
        path: &str,
        body: Value,
    ) -> impl std::future::Future<Output = (StatusCode, Value)> + Send + 'static {
        exchange(self.router(), method.to_owned(), path.to_owned(), body)
    }

    pub(crate) fn record(&mut self, method: &str, path: &str, body: &Value, status: StatusCode, answer: &Value) {
        if let Some(text) = answer.get("raw").and_then(Value::as_str) {
            self.server_error.get_or_insert_with(|| format!("{method} {path} -> {status}: body is not JSON: {text:.300}"));
        }
        if status.is_server_error() {
            self.server_error.get_or_insert_with(|| format!("{method} {path} -> {status}: {}", short(answer, 400)));
        }
        if method != "GET" {
            self.exchanges
                .push(Exchange { line: format!("{method} {path} {} -> {} {}", short(body, 240), status.as_u16(), short(answer, 360)) });
        }
    }

    fn router(&self) -> Router {
        if self.specs { self.app.clone() } else { self.plain.clone() }
    }

    /// Moves the simulated clock forward, then runs one maintenance pass:
    /// due timers, activity deadlines and lease expiry, and repair.
    pub(crate) async fn advance(&mut self, seconds: i64) {
        simulation::limit_clock_ms(EXCHANGE_MS);
        simulation::advance_clock_ms(seconds * 1000);
        self.advanced_seconds += seconds;
        self.exchanges.push(Exchange { line: format!("clock +{seconds}s (total +{}s), maintenance tick", self.advanced_seconds) });
        if let Some(body) = self.heartbeat.clone() {
            let (status, answer) = self.call("POST", "/api/worker/heartbeat", body).await;
            if status != StatusCode::OK {
                self.server_error.get_or_insert_with(|| format!("worker heartbeat -> {status}: {}", short(&answer, 300)));
            }
        }
        self.tick().await;
    }

    pub(crate) async fn tick(&mut self) {
        simulation::advance_clock_ms(self.hands_out_ahead_ms);
        let passed = self.runtime.simulation_maintenance_tick().await;
        simulation::advance_clock_ms(-self.hands_out_ahead_ms);
        if let Err(error) = passed {
            self.server_error.get_or_insert_with(|| format!("maintenance tick failed: {error:?}"));
        }
    }

    /// The Server's clock, simulated offset included.
    pub(crate) fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_micros(simulation::clock_us()).expect("current time")
    }
}

async fn exchange(app: Router, method: String, path: String, body: Value) -> (StatusCode, Value) {
    let worker = path.starts_with("/api/worker/");
    let mut request = Request::builder()
        .method(method.as_str())
        .uri(path.as_str())
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .header("x-namespace", "default");
    request = if worker {
        request.header("x-durable-workflow-protocol-version", WORKER_PROTOCOL)
    } else {
        request.header("x-durable-workflow-control-plane-version", "2")
    };
    let empty = body.is_null() || body.as_object().is_some_and(serde_json::Map::is_empty);
    let payload = if empty && matches!(method.as_str(), "GET" | "DELETE") { Body::empty() } else { Body::from(body.to_string()) };
    let response = app.oneshot(request.body(payload).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024).await.unwrap();
    let answer = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, answer)
}

/// A value's JSON text, cut to `limit` characters.
pub(crate) fn short(value: &Value, limit: usize) -> String {
    let text = value.to_string();
    if text.chars().count() <= limit {
        return text;
    }
    let cut: String = text.chars().take(limit).collect();
    format!("{cut}...")
}

/// `{codec: avro, blob}` for a value.
pub(crate) fn envelope(value: Payload) -> Value {
    json!({"codec": "avro", "blob": ValueCodec::new().unwrap().encode(&value).unwrap()})
}

/// The value inside an Avro envelope, if it decodes.
pub(crate) fn decode(envelope: &Value) -> Option<Payload> {
    let blob = envelope.get("blob")?.as_str()?;
    ValueCodec::new().ok()?.decode(blob).ok()
}
