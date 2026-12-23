//! Server #2102: the running Server keeps SQLite's temporary data in memory.
//!
//! SQLite puts the journal of a savepoint into a file in `/var/tmp` once it
//! holds more than 64 KiB of pages. The Server then waited for a busy disk in
//! the middle of a transition, also with its database in memory.

use super::harness::{Server, envelope};
use super::model::registration;
use super::*;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The temporary files of SQLite that this process holds open.
fn open_files() -> Vec<String> {
    let Ok(descriptors) = std::fs::read_dir("/proc/self/fd") else { return Vec::new() };
    descriptors
        .flatten()
        .filter_map(|descriptor| std::fs::read_link(descriptor.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .filter(|target| target.contains("etilqs_"))
        .collect()
}

/// Looks for such files until it is told to stop.
struct Watch {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<(usize, Vec<String>)>,
}

impl Watch {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let (mut looks, mut found) = (0, Vec::new());
            while !stopped.load(Ordering::Relaxed) {
                found.extend(open_files());
                looks += 1;
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
            (looks, found)
        });
        Self { stop, thread }
    }

    fn end(self) -> (usize, Vec<String>) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap()
    }
}

/// Changes 40 pages under a savepoint, as a large claim does.
async fn large_savepoint(options: SqliteConnectOptions) -> Vec<String> {
    let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
    for sql in [
        "CREATE TABLE pages(id INTEGER PRIMARY KEY, body TEXT)",
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<40) INSERT INTO pages SELECT i,printf('%03500d',i) FROM n",
        "BEGIN IMMEDIATE",
        "SAVEPOINT claim",
        "UPDATE pages SET body=printf('%03500d',id+1000)",
    ] {
        sqlx::query(sql).execute(&mut connection).await.unwrap();
    }
    // A statement that changes many pages has a journal of its own; the one of
    // the savepoint is what stays open now.
    let found = open_files();
    sqlx::query("COMMIT").execute(&mut connection).await.unwrap();
    connection.close().await.unwrap();
    found
}

async fn ok(server: &mut Server, path: &str, body: Value) -> Value {
    let (status, answer) = server.call("POST", path, body).await;
    assert!(status.is_success(), "{path}: {status} {answer}");
    answer
}

/// Runs with a group of activities, large payloads, signals and a second turn.
async fn ordinary_workload() {
    const WORKER: &str = "temporary-files";
    let mut server = Server::open(false).await;
    let token = ok(&mut server, "/api/worker/register", registration(WORKER, "files", "files", &["step"])).await["registration_token"].clone();
    let poll = json!({"worker_id": WORKER, "task_queue": "files", "timeout_seconds": 0, "registration_token": token});
    let large = || envelope(Payload::Array(vec![Payload::String("0123456789abcdef".repeat(1024))]));
    for run in 0..6 {
        ok(&mut server, "/api/workflows", json!({"workflow_id": format!("files-{run}"), "workflow_type": "files", "task_queue": "files", "input": large()})).await;
    }
    let mut finished = 0;
    while finished < 6 {
        let task = ok(&mut server, "/api/worker/workflow-tasks/poll", poll.clone()).await["task"].clone();
        if task.is_object() {
            let first = !task["history_events"].to_string().contains("ActivityScheduled");
            let commands: Vec<Value> = if first {
                (0..8).map(|_| json!({"type": "schedule_activity", "activity_type": "step", "arguments": large()})).collect()
            } else if task["history_events"].to_string().matches("\"ActivityCompleted\"").count() < 8 {
                Vec::new()
            } else {
                finished += 1;
                vec![json!({"type": "complete_workflow", "result": large()})]
            };
            let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "registration_token": token});
            let route = if commands.is_empty() {
                body["failure"] = json!({"message": "waits for the other activities", "type": "WorkflowTaskWaitingForHistory"});
                "fail"
            } else {
                body["commands"] = json!(commands);
                "complete"
            };
            ok(&mut server, &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body).await;
            continue;
        }
        let task = ok(&mut server, "/api/worker/activity-tasks/poll", poll.clone()).await["task"].clone();
        assert!(task.is_object(), "neither a workflow task nor an activity task is left, and {finished} runs have finished");
        let body = json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"], "registration_token": token, "result": large()});
        ok(&mut server, &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await;
    }
    server.close().await;
}

#[test]
fn the_running_server_opens_no_temporary_file() {
    if !cfg!(target_os = "linux") || harness::backend() != "sqlite" {
        return;
    }
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // The check itself: with SQLite's default, such a savepoint opens a file.
    let directory = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new().filename(directory.path().join("savepoint.sqlite")).create_if_missing(true).journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let found = explore::block_on(move || large_savepoint(options));
    assert!(!found.is_empty(), "the check no longer sees a temporary file of SQLite");
    let watch = Watch::start();
    explore::block_on(ordinary_workload);
    let (looks, found) = watch.end();
    assert!(looks > 100, "looked only {looks} times");
    assert!(found.is_empty(), "{} of {looks} looks saw a temporary file: {:?}", found.len(), found.first());
}
