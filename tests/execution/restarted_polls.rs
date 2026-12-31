//! A worker that loses the answer to its poll repeats the request, and gets the
//! task that it was handed: the same attempt with the same lease. Here the
//! Server is a process of its own that is killed (SIGKILL) once its answer has
//! left, and another one starts on the same database.
use super::*;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Server {
    process: Child,
    address: String,
}

impl Server {
    async fn start(database: &TestDatabase) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_durable-workflow-server"));
        command.env_clear().env("DW_RUST_EXPERIMENTAL", "1").env("DW_RUST_MAINTENANCE_LOOP", "1")
            .env("DW_AUTH_TOKEN", "test-token").env("DW_BIND_ADDRESS", "127.0.0.1:0").stderr(Stdio::piped());
        for name in ["DW_MYSQL_GROUP_COMMIT", "DW_WORKER_STALE_AFTER_SECONDS", "DW_WORKFLOW_TASK_TIMEOUT"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        match database {
            TestDatabase::Sqlite(dir) => command.env("DB_CONNECTION", "sqlite").env("DB_DATABASE", dir.path().join("runtime.sqlite")),
            TestDatabase::Postgres { url, .. } => command.env("DB_CONNECTION", "pgsql").env("DB_URL", url),
            TestDatabase::MySql { url, .. } => command.env("DB_CONNECTION", "mysql").env("DB_URL", url),
        };
        let mut process = command.spawn().unwrap();
        let mut lines = std::io::BufReader::new(process.stderr.take().unwrap()).lines();
        let address = tokio::task::spawn_blocking(move || {
            let mut seen = Vec::new();
            let address = lines.by_ref().map_while(Result::ok).find_map(|line| {
                let address = line.split_once("listening on ").map(|(_, address)| address.to_owned());
                seen.push(line);
                address
            });
            // Its log is read on, so that a full pipe never holds it up.
            std::thread::spawn(move || lines.for_each(drop));
            address.unwrap_or_else(|| panic!("the Server didn't start: {seen:?}"))
        }).await.unwrap();
        Self { process, address }
    }

    /// Sends a request without waiting for its answer.
    async fn send(&self, path: &str, body: Value) -> TcpStream {
        let mut socket = TcpStream::connect(&self.address).await.unwrap();
        let version = if path.starts_with("/api/worker/") { "x-durable-workflow-protocol-version: 1.20" }
            else { "x-durable-workflow-control-plane-version: 2" };
        let body = body.to_string();
        socket.write_all(format!("POST {path} HTTP/1.1\r\nhost: server\r\nauthorization: Bearer test-token\r\nx-namespace: default\r\n\
            {version}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        socket
    }

    fn kill(mut self) {
        // On Unix, this is SIGKILL.
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}

async fn answer(mut socket: TcpStream) -> Value {
    let mut bytes = Vec::new();
    socket.read_to_end(&mut bytes).await.unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{text}");
    serde_json::from_str(body).unwrap()
}

/// What a worker reads of a poll's answer, without the clock of the moment.
fn handed_out(mut answer: Value) -> Value {
    assert!(answer["task"].is_object(), "no task: {answer}");
    answer["task"].as_object_mut().unwrap().remove("server_time");
    answer.as_object_mut().unwrap().remove("server_time");
    answer
}

/// Polls, kills the Server once the answer has left, and repeats the request on
/// a new one. Returns the task of the lost answer.
async fn repeated_after_a_kill(database: &TestDatabase, kind: &str, caller: Option<(&str, Value)>) -> Value {
    let path = format!("/api/worker/{kind}-tasks/poll");
    let body = |id: &str, wait: u64| json!({"worker_id":"worker","task_queue":"test","timeout_seconds":wait,"poll_request_id":id});
    let server = Server::start(database).await;
    let caller = match caller {
        Some((path, body)) => Some(server.send(path, body).await),
        None => None,
    };
    let polled = server.send(&path, body("lost", 20)).await;
    polled.readable().await.unwrap();
    server.kill();
    drop(caller);
    // The worker never reads this answer; the test does, to know what it held.
    let lost = handed_out(answer(polled).await);

    let server = Server::start(database).await;
    let other = answer(server.send(&path, body("another", 0)).await).await;
    assert!(other["task"].is_null(), "another request gets nothing: {other}");
    for _ in 0..2 {
        let again = answer(server.send(&path, body("lost", 0)).await).await;
        assert_eq!(handed_out(again), lost, "the repeated {kind} poll gets the same task");
    }
    server.kill();
    lost["task"].clone()
}

#[tokio::test]
async fn a_repeated_workflow_poll_gets_its_task_after_the_server_was_killed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    start(&app, "killed").await;
    runtime.close().await;

    let task = repeated_after_a_kill(&database, "workflow", None).await;
    assert_eq!(task["workflow_task_attempt"], 1, "{task}");

    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let done = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_repeated_activity_poll_gets_its_task_after_the_server_was_killed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "worker", json!([]), json!(["act"])).await;
    let (status, started) = request(&app, "POST", "/api/activities", json!({"activity_id":"killed","activity_type":"act","task_queue":"test"})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    runtime.close().await;

    let task = repeated_after_a_kill(&database, "activity", None).await;
    assert_eq!(task["attempt_number"], 1, "{task}");
    database.remove().await;
}

#[tokio::test]
async fn a_repeated_query_poll_gets_its_task_after_the_server_was_killed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "worker").await;
    let started = start(&app, "killed").await;
    let task = poll(&app, "worker", "workflow").await;
    let done = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    runtime.close().await;

    let query = format!("/api/workflows/killed/runs/{}/query/state", started["run_id"].as_str().unwrap());
    let task = repeated_after_a_kill(&database, "query", Some((&query, super::update_validation::update_body(1, None)))).await;
    assert_eq!(task["query_task_attempt"], 1, "{task}");
    database.remove().await;
}

#[tokio::test]
async fn a_repeated_validation_poll_gets_its_task_after_the_server_was_killed() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    super::update_validation::validating_worker(&app, "worker", "test", Some(json!(["approve_me"])), true).await;
    super::update_validation::waiting_run(&app, "killed", "test", "worker").await;
    runtime.close().await;

    let update = ("/api/workflows/killed/update/approve_me", super::update_validation::update_body(1, Some("update")));
    let task = repeated_after_a_kill(&database, "update-validation", Some(update)).await;
    assert_eq!(task["update_validation_attempt"], 1, "{task}");
    database.remove().await;
}

#[tokio::test]
async fn a_repeated_query_poll_gets_a_query_after_the_server_was_killed_while_it_waited() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "worker").await;
    let started = start(&app, "killed").await;
    let task = poll(&app, "worker", "workflow").await;
    let done = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    runtime.close().await;

    let path = "/api/worker/query-tasks/poll";
    let body = json!({"worker_id":"worker","task_queue":"test","timeout_seconds":5,"poll_request_id":"waited"});
    let server = Server::start(&database).await;
    let waiting = server.send(path, body.clone()).await;
    assert!(tokio::time::timeout(std::time::Duration::from_secs(1), waiting.readable()).await.is_err(), "the poll waits");
    server.kill();

    let server = Server::start(&database).await;
    let query = format!("/api/workflows/killed/runs/{}/query/state", started["run_id"].as_str().unwrap());
    let caller = server.send(&query, json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await;
    let repeated = server.send(path, body).await;
    let answered = tokio::time::timeout(std::time::Duration::from_secs(5), answer(repeated)).await.expect("the repeated poll gets the query at once");
    assert_eq!(answered["task"]["query_task_attempt"], 1, "{answered}");
    drop(caller);
    server.kill();
    database.remove().await;
}

/// A worker's connection breaks while its query poll waits, and it repeats the
/// poll with the same ID. The Server learns of the break at once (`noticed`),
/// or not at all: then the first poll waits on, and can take the query too.
#[tokio::test]
async fn a_repeated_query_poll_gets_the_query_after_its_connection_broke() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "worker").await;
    let started = start(&app, "broken").await;
    let task = poll(&app, "worker", "workflow").await;
    let done = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
    assert_eq!(done.0, StatusCode::OK, "{}", done.1);
    let token = runtime.current_registration_token("default", "worker").await.unwrap().unwrap();
    runtime.close().await;

    let server = Server::start(&database).await;
    let query = format!("/api/workflows/broken/runs/{}/query/state", started["run_id"].as_str().unwrap());
    let input = json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))});
    let poll = |id: String| server.send("/api/worker/query-tasks/poll",
        json!({"worker_id":"worker","task_queue":"test","timeout_seconds":5,"poll_request_id":id}));
    let soon = std::time::Duration::from_secs(3);
    for round in 0..6 {
        let noticed = round % 2 == 1;
        let id = format!("broken-{round}");
        let broken = poll(id.clone()).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let unread = if noticed {
            broken.set_zero_linger().unwrap();
            drop(broken);
            None
        } else {
            Some(broken)
        };
        // The second query comes while the first poll may still wait. It
        // must not go there.
        for id in [id, format!("next-{round}")] {
            let repeated = poll(id).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let caller = server.send(&query, input.clone()).await;
            let answered = tokio::time::timeout(soon, answer(repeated)).await.expect("the live poll gets the query soon");
            let task = &answered["task"];
            assert_eq!(task["query_task_attempt"], 1, "round {round}: {answered}");
            let done = server.send(&format!("/api/worker/query-tasks/{}/complete", task["query_task_id"].as_str().unwrap()),
                json!({"lease_owner":"worker","registration_token":token,"query_task_attempt":1,"result_envelope":envelope(Payload::Long(7))})).await;
            answer(done).await;
            tokio::time::timeout(soon, answer(caller)).await.expect("the caller gets its answer soon");
        }
        drop(unread);
    }
    server.kill();
    database.remove().await;
}
