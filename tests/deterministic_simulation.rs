//! Deterministic simulation testing (DST) harness around the Server's
//! database-wide transition lock (Server #1960).
//!
//! Uses in-process simulated clock advancement, transition-lock fault
//! injection, file-backed SQLite crash-restarts, background maintenance/repair
//! sweeps, simulated dropped responses, and long-poll cancellation/deadline
//! interleavings driven by a single reproducible `u64` seed.
//!
//! Run the default CI seed sweep:
//!   cargo test --test deterministic_simulation -- --nocapture
//!
//! Reproduce any exact seed:
//!   DW_DST_SEED=0xd5701960cafe0001 cargo test --test deterministic_simulation -- --nocapture
//!
//! Run a deeper local sweep:
//!   DW_DST_SEEDS=32 cargo test --test deterministic_simulation -- --nocapture

#![cfg(debug_assertions)]

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use durable_workflow_server::{
    codec::{Value as Payload, ValueCodec},
    config_audit::WorkerLeaseCredential,
    runtime::{Runtime, router, simulation},
};
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tower::ServiceExt;

const PROTOCOL: &str = "1.20";
const TOKEN: &str = "dst-test-token";
const BASE_SEED: u64 = 0xD570_1960_CAFE_0001;
const LEASE_TOKEN: &str = "lease_registration_token";
const DELIVERY_RELEASE: &str = "activity_delivery_release_v1";

static SIM_SERIAL: Mutex<()> = Mutex::new(());
static DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deterministic SplitMix64 PRNG keyed by a single `u64` seed.
#[derive(Clone)]
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn configured_seeds(default_count: usize, suite_salt: u64) -> Vec<u64> {
    if let Ok(raw) = std::env::var("DW_DST_SEED") {
        let trimmed = raw.trim();
        let parsed = if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16)
        } else {
            trimmed.parse::<u64>()
        };
        return vec![parsed.expect("DW_DST_SEED must be a valid u64 (decimal or 0x hex)")];
    }
    let count = std::env::var("DW_DST_SEEDS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default_count);
    let mut mixer = Rng::new(BASE_SEED ^ suite_salt);
    (0..count).map(|_| mixer.next_u64()).collect()
}

/// Resets simulated clock and fault state on drop even when a test panics.
struct SimulationResetGuard;

impl SimulationResetGuard {
    fn enter() -> Self {
        simulation::reset();
        Self
    }
}

impl Drop for SimulationResetGuard {
    fn drop(&mut self) {
        simulation::reset();
    }
}

/// File-backed SQLite database for realistic crash-restart testing.
struct FileDb {
    path: PathBuf,
    url: String,
}

impl FileDb {
    fn new(label: &str, seed: u64) -> Self {
        let id = DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "dw-dst-{label}-{}-{seed:016x}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create dst temp dir");
        let path = dir.join("sim.sqlite");
        let url = format!("sqlite://{}?mode=rwc", path.display());
        Self { path, url }
    }

    async fn open_runtime(&self) -> Runtime {
        Runtime::open_with_worker_lease_credential(
            self.path.to_str().expect("utf8 sqlite path"),
            TOKEN.to_owned(),
            WorkerLeaseCredential::Required,
        )
        .await
        .expect("open file-backed SQLite runtime")
    }

    async fn inspect_pool(&self) -> SqlitePool {
        SqlitePool::connect(&self.url)
            .await
            .expect("open inspect SQLite pool")
    }
}

impl Drop for FileDb {
    fn drop(&mut self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

/// Compact schedule recorder for deterministic failure diagnostics.
struct SimLog {
    seed: u64,
    steps: Vec<String>,
    restarts: usize,
    faults_injected: usize,
    clock_advanced_secs: i64,
}

impl SimLog {
    fn new(seed: u64) -> Self {
        Self {
            seed,
            steps: Vec::new(),
            restarts: 0,
            faults_injected: 0,
            clock_advanced_secs: 0,
        }
    }

    fn record(&mut self, entry: impl Into<String>) {
        let idx = self.steps.len() + 1;
        self.steps.push(format!("step {idx:03}: {}", entry.into()));
    }

    fn fail(&self, message: &str) -> ! {
        let tail_start = self.steps.len().saturating_sub(40);
        let recent = self.steps[tail_start..].join("\n  ");
        panic!(
            "DST invariant violated: {message}\n\
             Reproduce with:\n  DW_DST_SEED=0x{:016x} cargo test --test deterministic_simulation -- --nocapture\n\
             Schedule summary: transitions={}, restarts={}, faults_injected={}, clock_advanced=+{}s, total_steps={}\n\
             Recent schedule:\n  {recent}",
            self.seed,
            simulation::transition_count(),
            self.restarts,
            self.faults_injected,
            self.clock_advanced_secs,
            self.steps.len(),
        );
    }

    fn check(&self, cond: bool, message: impl AsRef<str>) {
        if !cond {
            self.fail(message.as_ref());
        }
    }
}

fn envelope(value: Payload) -> Value {
    json!({
        "codec": "avro",
        "blob": ValueCodec::new().unwrap().encode(&value).unwrap()
    })
}

async fn http(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .header("x-namespace", "default");
    if path.starts_with("/api/worker/") {
        builder = builder.header("x-durable-workflow-protocol-version", PROTOCOL);
    } else {
        builder = builder.header("x-durable-workflow-control-plane-version", "2");
    }
    let body_bytes = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let req = builder.body(Body::from(body_bytes)).unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let raw = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let parsed = serde_json::from_slice(&raw).unwrap_or_else(|_| {
        json!({"raw": String::from_utf8_lossy(&raw).into_owned()})
    });
    (status, parsed)
}

async fn register_worker(app: &Router, worker_id: &str) -> Result<String, (StatusCode, Value)> {
    let (status, body) = http(
        app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": worker_id,
            "task_queue": "sim",
            "runtime": "rust",
            "supported_workflow_types": ["sim-wf"],
            "supported_activity_types": ["sim-act"],
            "capabilities": [LEASE_TOKEN, DELIVERY_RELEASE],
            "capability_manifest": {
                "local_activities": {"supported": false, "minimum_protocol_version": "1.18"},
                "worker_sessions": {"supported": false, "minimum_protocol_version": "1.18"},
                "sticky_execution": {"supported": false, "minimum_protocol_version": "1.18"},
            },
        }),
    )
    .await;
    if status == StatusCode::CREATED {
        Ok(body["registration_token"].as_str().unwrap().to_owned())
    } else {
        Err((status, body))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkflowKind {
    ActivityThenComplete,
    TimerThenActivityThenComplete,
    ActivityOrCancel,
}

#[derive(Clone, Debug)]
struct TrackedRun {
    workflow_id: String,
    run_id: String,
    kind: WorkflowKind,
    min_history_len: usize,
    terminal_status: Option<String>,
    terminal_history_len: Option<usize>,
}

const TERMINAL_STATUSES: &[&str] = &["completed", "failed", "cancelled", "timed_out"];
const TERMINAL_EVENTS: &[&str] = &[
    "WorkflowCompleted",
    "WorkflowFailed",
    "WorkflowCancelled",
    "WorkflowCanceled",
    "WorkflowTimedOut",
    "WorkflowContinuedAsNew",
    "WorkflowTerminated",
];

fn is_terminal_status(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

fn decide_workflow_commands(kind: WorkflowKind, events: &[Value]) -> Value {
    let has_event = |name: &str| events.iter().any(|e| e["event_type"].as_str() == Some(name));
    let activity_settled = has_event("ActivityCompleted")
        || has_event("ActivityFailed")
        || has_event("ActivityTimedOut")
        || has_event("ActivityCancelled");
    match kind {
        WorkflowKind::ActivityThenComplete => {
            if activity_settled {
                json!([{"type": "complete_workflow", "result": envelope(Payload::String("ok-act".into()))}])
            } else if !has_event("ActivityScheduled") {
                json!([{
                    "type": "schedule_activity",
                    "activity_type": "sim-act",
                    "arguments": envelope(Payload::Array(vec![])),
                    "schedule_to_close_timeout": 900,
                    "start_to_close_timeout": 20,
                    "retry_policy": {"max_attempts": 8, "backoff_seconds": [0]}
                }])
            } else {
                json!([])
            }
        }
        WorkflowKind::TimerThenActivityThenComplete => {
            if activity_settled {
                json!([{"type": "complete_workflow", "result": envelope(Payload::String("ok-timer-act".into()))}])
            } else if has_event("TimerFired") {
                if !has_event("ActivityScheduled") {
                    json!([{
                        "type": "schedule_activity",
                        "activity_type": "sim-act",
                        "arguments": envelope(Payload::Array(vec![])),
                        "schedule_to_close_timeout": 900,
                        "start_to_close_timeout": 20,
                        "retry_policy": {"max_attempts": 8, "backoff_seconds": [0]}
                    }])
                } else {
                    json!([])
                }
            } else if !has_event("TimerScheduled") && !has_event("TimerStarted") {
                json!([{"type": "start_timer", "delay_seconds": 30}])
            } else {
                json!([])
            }
        }
        WorkflowKind::ActivityOrCancel => {
            if activity_settled {
                json!([{"type": "complete_workflow", "result": envelope(Payload::String("ok-race".into()))}])
            } else if !has_event("ActivityScheduled") {
                json!([{
                    "type": "schedule_activity",
                    "activity_type": "sim-act",
                    "arguments": envelope(Payload::Array(vec![])),
                    "schedule_to_close_timeout": 900,
                    "start_to_close_timeout": 20,
                    "retry_policy": {"max_attempts": 8, "backoff_seconds": [0]}
                }])
            } else {
                json!([])
            }
        }
    }
}

/// Checks all safety invariants across live HTTP views and direct SQLite rows:
/// 1. No double-active leases (workflow tasks or activity attempts).
/// 2. Every leased task carries a non-empty lease_owner.
/// 3. Strictly contiguous monotone history `1..=N` for every tracked run.
/// 4. At most one terminal event, always strictly last.
/// 5. Once terminal, run status and history length never change.
async fn verify_safety_invariants(
    app: &Router,
    db: &FileDb,
    runs: &mut [TrackedRun],
    log: &SimLog,
    phase: &str,
) {
    let pool = db.inspect_pool().await;

    // 1. No leased task with missing lease_owner.
    let orphan_leases: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workflow_tasks WHERE status = 'leased' AND (lease_owner IS NULL OR lease_owner = '')",
    )
    .fetch_one(&pool)
    .await
    .expect("query orphan leases");
    log.check(
        orphan_leases == 0,
        format!("{phase}: found {orphan_leases} leased workflow_tasks with empty lease_owner"),
    );

    // 2. No workflow run has two active (leased) workflow tasks simultaneously.
    let double_wf_leases: Vec<(String, i64)> = sqlx::query(
        "SELECT workflow_run_id, COUNT(*) AS c FROM workflow_tasks \
         WHERE task_type = 'workflow' AND status = 'leased' \
         GROUP BY workflow_run_id HAVING COUNT(*) > 1",
    )
    .fetch_all(&pool)
    .await
    .expect("query double workflow leases")
    .into_iter()
    .map(|row| (row.get::<String, _>(0), row.get::<i64, _>(1)))
    .collect();
    log.check(
        double_wf_leases.is_empty(),
        format!("{phase}: double-active workflow lease detected: {double_wf_leases:?}"),
    );

    // 3. No activity execution has two simultaneously running attempts.
    let double_act_attempts: Vec<(String, i64)> = sqlx::query(
        "SELECT activity_execution_id, COUNT(*) AS c FROM activity_attempts \
         WHERE status = 'running' \
         GROUP BY activity_execution_id HAVING COUNT(*) > 1",
    )
    .fetch_all(&pool)
    .await
    .expect("query double activity attempts")
    .into_iter()
    .map(|row| (row.get::<String, _>(0), row.get::<i64, _>(1)))
    .collect();
    log.check(
        double_act_attempts.is_empty(),
        format!("{phase}: double-active activity attempts detected: {double_act_attempts:?}"),
    );

    pool.close().await;

    // 4. Per-run history monotonicity, contiguity, and terminal immutability.
    for run in runs.iter_mut() {
        let (st_status, desc) = http(
            app,
            "GET",
            &format!("/api/workflows/{}/runs/{}", run.workflow_id, run.run_id),
            Value::Null,
        )
        .await;
        log.check(
            st_status == StatusCode::OK,
            format!("{phase}: describe {} failed: {st_status} {desc}", run.workflow_id),
        );
        let status = desc["status"]
            .as_str()
            .unwrap_or("<missing>")
            .to_owned();

        let (h_status, hist_body) = http(
            app,
            "GET",
            &format!("/api/workflows/{}/runs/{}/history", run.workflow_id, run.run_id),
            Value::Null,
        )
        .await;
        log.check(
            h_status == StatusCode::OK,
            format!("{phase}: history {} failed: {h_status} {hist_body}", run.workflow_id),
        );
        let events = hist_body["events"]
            .as_array()
            .expect("history.events array");
        log.check(
            !events.is_empty(),
            format!("{phase}: empty history for {}", run.workflow_id),
        );
        log.check(
            events.len() >= run.min_history_len,
            format!(
                "{phase}: history shrank for {} ({} -> {})",
                run.workflow_id,
                run.min_history_len,
                events.len()
            ),
        );
        run.min_history_len = events.len();

        let mut terminal_indices = Vec::new();
        for (idx, event) in events.iter().enumerate() {
            let expected_seq = (idx + 1) as i64;
            let got_seq = event["sequence"].as_i64();
            log.check(
                got_seq == Some(expected_seq),
                format!(
                    "{phase}: non-contiguous history sequence for {} at index {idx}: expected {expected_seq}, got {got_seq:?}",
                    run.workflow_id
                ),
            );
            if let Some(kind) = event["event_type"].as_str() {
                if TERMINAL_EVENTS.contains(&kind) {
                    terminal_indices.push((idx, kind.to_owned()));
                }
            }
        }
        log.check(
            terminal_indices.len() <= 1,
            format!(
                "{phase}: multiple terminal events in {} history: {terminal_indices:?}",
                run.workflow_id
            ),
        );
        if let Some((term_idx, term_kind)) = terminal_indices.first() {
            log.check(
                *term_idx + 1 == events.len(),
                format!(
                    "{phase}: event appended after terminal {term_kind} at index {term_idx} (total {}) in {}",
                    events.len(),
                    run.workflow_id
                ),
            );
        }

        if let Some(ref prev_term) = run.terminal_status {
            log.check(
                status == *prev_term,
                format!(
                    "{phase}: terminal run {} mutated status from {prev_term} to {status}",
                    run.workflow_id
                ),
            );
            log.check(
                Some(events.len()) == run.terminal_history_len,
                format!(
                    "{phase}: terminal run {} history grew from {:?} to {}",
                    run.workflow_id,
                    run.terminal_history_len,
                    events.len()
                ),
            );
        } else if is_terminal_status(&status) {
            run.terminal_status = Some(status);
            run.terminal_history_len = Some(events.len());
        }
    }
}

async fn run_seeded_chaos_simulation(seed: u64) {
    let _reset = SimulationResetGuard::enter();
    let mut rng = Rng::new(seed);
    let mut log = SimLog::new(seed);
    let db = FileDb::new("chaos", seed);

    let mut runtime = db.open_runtime().await;
    let mut app = router(runtime.clone());

    let worker_names = ["sim-w0", "sim-w1", "sim-w2"];
    let mut worker_tokens: BTreeMap<String, String> = BTreeMap::new();
    for w in worker_names {
        let tok = register_worker(&app, w).await.expect("initial worker register");
        worker_tokens.insert(w.to_owned(), tok);
    }
    log.record("registered 3 initial workers");

    let workflow_specs = [
        ("sim-wf-0", WorkflowKind::ActivityThenComplete),
        ("sim-wf-1", WorkflowKind::TimerThenActivityThenComplete),
        ("sim-wf-2", WorkflowKind::ActivityOrCancel),
    ];
    let mut runs = Vec::new();
    for (wf_id, kind) in workflow_specs {
        let (status, body) = http(
            &app,
            "POST",
            "/api/workflows",
            json!({
                "workflow_id": wf_id,
                "workflow_type": "sim-wf",
                "task_queue": "sim",
                "input": envelope(Payload::String(wf_id.into())),
            }),
        )
        .await;
        log.check(
            status == StatusCode::CREATED || status == StatusCode::OK,
            format!("start {wf_id} failed: {status} {body}"),
        );
        let run_id = body["run_id"].as_str().unwrap().to_owned();
        runs.push(TrackedRun {
            workflow_id: wf_id.to_owned(),
            run_id,
            kind,
            min_history_len: 1,
            terminal_status: None,
            terminal_history_len: None,
        });
    }
    log.record("started 3 workflows (activity, timer+activity, activity/cancel)");

    let mut poll_seq: u64 = 0;
    let mut cancelled_wf2 = false;
    let mut forced_restarts = 0usize;

    // Chaos phase: 45 seeded steps exercising every fault class.
    for step_idx in 0..45 {
        let action = if step_idx == 15 || step_idx == 32 {
            // Guarantee at least two crash-restarts per seed.
            7
        } else {
            rng.usize(9)
        };

        match action {
            // 0: Poll workflow task (with optional dropped-response idempotent retry or lease abandonment)
            0 | 1 => {
                let w = worker_names[rng.usize(worker_names.len())];
                let tok = worker_tokens.get(w).cloned().unwrap_or_default();
                poll_seq += 1;
                let poll_req_id = format!("dst-wf-poll-{seed:x}-{poll_seq}");
                let payload = json!({
                    "worker_id": w,
                    "task_queue": "sim",
                    "timeout_seconds": 0,
                    "poll_request_id": poll_req_id,
                    "registration_token": tok,
                });
                let (status, body) = http(&app, "POST", "/api/worker/workflow-tasks/poll", payload.clone()).await;
                if status == StatusCode::OK && body["task"].is_object() {
                    let task = &body["task"];
                    let task_id = task["task_id"].as_str().unwrap().to_owned();
                    let wf_id = task["workflow_id"].as_str().unwrap().to_owned();
                    let wf_attempt = task["workflow_task_attempt"].clone();

                    // Simulate dropped response + idempotent poll retry 33% of the time.
                    if rng.usize(3) == 0 {
                        let (r_status, r_body) =
                            http(&app, "POST", "/api/worker/workflow-tasks/poll", payload).await;
                        if r_status == StatusCode::OK {
                            log.check(
                                r_body["task"]["task_id"].as_str() == Some(task_id.as_str()),
                                format!("idempotent poll replay mismatch for {poll_req_id}: {r_body}"),
                            );
                        }
                        log.record(format!("wf poll {w} got {task_id} ({wf_id}) + verified idempotent replay"));
                    }

                    // 25% of the time abandon the lease to test expiry + sweep recovery.
                    if rng.usize(4) == 0 {
                        log.record(format!("wf poll {w} abandoned lease on {task_id} ({wf_id})"));
                    } else if let Some(tracked) = runs.iter().find(|r| r.workflow_id == wf_id) {
                        let (_, hist) = http(
                            &app,
                            "GET",
                            &format!("/api/workflows/{}/runs/{}/history", tracked.workflow_id, tracked.run_id),
                            Value::Null,
                        )
                        .await;
                        let events = hist["events"].as_array().cloned().unwrap_or_default();
                        let commands = decide_workflow_commands(tracked.kind, &events);
                        let (c_status, _) = http(
                            &app,
                            "POST",
                            &format!("/api/worker/workflow-tasks/{task_id}/complete"),
                            json!({
                                "lease_owner": w,
                                "workflow_task_attempt": wf_attempt,
                                "registration_token": tok,
                                "commands": commands,
                            }),
                        )
                        .await;
                        log.record(format!("wf complete {w} on {task_id} ({wf_id}) -> {c_status}"));
                    }
                } else {
                    log.record(format!("wf poll {w} -> {status} (empty/refused)"));
                }
            }

            // 2: Poll activity task (complete, heartbeat, forged-token attempt, or abandon)
            2 | 3 => {
                let w = worker_names[rng.usize(worker_names.len())];
                let tok = worker_tokens.get(w).cloned().unwrap_or_default();
                poll_seq += 1;
                let (status, body) = http(
                    &app,
                    "POST",
                    "/api/worker/activity-tasks/poll",
                    json!({
                        "worker_id": w,
                        "task_queue": "sim",
                        "timeout_seconds": 0,
                        "poll_request_id": format!("dst-act-poll-{seed:x}-{poll_seq}"),
                        "registration_token": tok,
                    }),
                )
                .await;
                if status == StatusCode::OK && body["task"].is_object() {
                    let task = &body["task"];
                    let task_id = task["task_id"].as_str().unwrap().to_owned();
                    let attempt_id = task["activity_attempt_id"].clone();

                    // Confirm provisional delivery if admission is required.
                    if task["admission_required"] == true {
                        let _ = http(
                            &app,
                            "POST",
                            &format!("/api/worker/activity-tasks/{task_id}/admit"),
                            json!({
                                "lease_owner": w,
                                "activity_attempt_id": attempt_id,
                                "registration_token": tok,
                            }),
                        )
                        .await;
                    }

                    // Occasionally probe forged registration-token safety before settling.
                    if rng.usize(3) == 0 {
                        let (f_status, f_body) = http(
                            &app,
                            "POST",
                            &format!("/api/worker/activity-tasks/{task_id}/complete"),
                            json!({
                                "lease_owner": w,
                                "activity_attempt_id": attempt_id,
                                "registration_token": "forged-dst-registration-token",
                                "result": envelope(Payload::String("forged".into())),
                            }),
                        )
                        .await;
                        log.check(
                            !f_status.is_success(),
                            format!("forged activity token unexpectedly succeeded on {task_id}: {f_status} {f_body}"),
                        );
                    }

                    match rng.usize(4) {
                        0 => {
                            // Abandon lease to force lease-expiry recovery.
                            log.record(format!("act poll {w} abandoned {task_id}"));
                        }
                        1 => {
                            // Heartbeat only.
                            let (hb_status, _) = http(
                                &app,
                                "POST",
                                &format!("/api/worker/activity-tasks/{task_id}/heartbeat"),
                                json!({
                                    "lease_owner": w,
                                    "activity_attempt_id": attempt_id,
                                    "registration_token": tok,
                                }),
                            )
                            .await;
                            log.record(format!("act heartbeat {w} on {task_id} -> {hb_status}"));
                        }
                        _ => {
                            let (c_status, _) = http(
                                &app,
                                "POST",
                                &format!("/api/worker/activity-tasks/{task_id}/complete"),
                                json!({
                                    "lease_owner": w,
                                    "activity_attempt_id": attempt_id,
                                    "registration_token": tok,
                                    "result": envelope(Payload::String("act-done".into())),
                                }),
                            )
                            .await;
                            log.record(format!("act complete {w} on {task_id} -> {c_status}"));
                        }
                    }
                } else {
                    log.record(format!("act poll {w} -> {status} (empty/refused)"));
                }
            }

            // 4: Simulated clock advancement (skew / lease expiry / due timers)
            4 => {
                let deltas = [10_i64, 25, 45, 75];
                let delta_s = deltas[rng.usize(deltas.len())];
                simulation::advance_clock_ms(delta_s * 1_000);
                log.clock_advanced_secs += delta_s;
                log.record(format!("advance_clock(+{delta_s}s)"));
            }

            // 5: Background maintenance tick / repair pass
            5 => {
                if rng.bool() {
                    let res = runtime.simulation_maintenance_tick().await;
                    log.record(format!("simulation_maintenance_tick -> {}", res.is_ok()));
                } else {
                    let (status, _) = http(
                        &app,
                        "POST",
                        "/api/system/repair/pass",
                        json!({"respect_throttle": false}),
                    )
                    .await;
                    log.record(format!("repair_pass -> {status}"));
                }
            }

            // 6: Transition-lock fault injection + transient retry safety
            6 => {
                simulation::arm_transition_faults(1);
                log.faults_injected += 1;
                let w = worker_names[rng.usize(worker_names.len())];
                let tok = worker_tokens.get(w).cloned().unwrap_or_default();
                let (status, _) = http(
                    &app,
                    "POST",
                    "/api/worker/workflow-tasks/poll",
                    json!({
                        "worker_id": w,
                        "task_queue": "sim",
                        "timeout_seconds": 0,
                        "registration_token": tok,
                    }),
                )
                .await;
                simulation::clear_transition_faults();
                log.record(format!("fault_injected transition -> poll status {status}"));
            }

            // 7: Crash-restart Server on the same file-backed SQLite database
            7 => {
                simulation::clear_transition_faults();
                runtime.close().await;
                runtime = db.open_runtime().await;
                app = router(runtime.clone());
                log.restarts += 1;
                forced_restarts += 1;
                log.record(format!("crash_restart #{forced_restarts}"));
                verify_safety_invariants(&app, &db, &mut runs, &log, "post-crash-restart").await;
            }

            // 8: Worker token rotation / deregistration or workflow cancel
            _ => {
                if !cancelled_wf2 && rng.bool() {
                    cancelled_wf2 = true;
                    let (status, _) = http(
                        &app,
                        "POST",
                        "/api/workflows/sim-wf-2/cancel",
                        json!({"reason": "dst-simulated-cancel"}),
                    )
                    .await;
                    log.record(format!("cancel sim-wf-2 -> {status}"));
                } else {
                    let w = worker_names[rng.usize(worker_names.len())];
                    if let Ok(new_tok) = register_worker(&app, w).await {
                        worker_tokens.insert(w.to_owned(), new_tok);
                        log.record(format!("rotated worker registration token for {w}"));
                    }
                }
            }
        }
    }

    simulation::clear_transition_faults();
    verify_safety_invariants(&app, &db, &mut runs, &log, "end-of-chaos").await;

    // Liveness / convergence drain phase:
    // Disarm faults, re-register a clean worker, advance clock & sweep, and
    // assert EVERY started workflow reaches a terminal state with zero wedged
    // runs and zero open tasks/timers left behind.
    let drain_worker = "sim-drain";
    let mut drain_token = register_worker(&app, drain_worker)
        .await
        .expect("register drain worker");
    log.record("entering liveness drain phase");

    let mut converged = false;
    for drain_round in 0..80 {
        let mut all_terminal = true;
        for run in &runs {
            let (st, desc) = http(
                &app,
                "GET",
                &format!("/api/workflows/{}/runs/{}", run.workflow_id, run.run_id),
                Value::Null,
            )
            .await;
            log.check(st == StatusCode::OK, format!("drain describe {}: {st}", run.workflow_id));
            let status = desc["status"].as_str().unwrap_or("");
            if !is_terminal_status(status) {
                all_terminal = false;
            }
        }
        if all_terminal {
            converged = true;
            log.record(format!("all runs converged to terminal state in {drain_round} drain rounds"));
            break;
        }

        let mut made_progress = false;

        // Drain any ready workflow task.
        let (wf_st, wf_body) = http(
            &app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({
                "worker_id": drain_worker,
                "task_queue": "sim",
                "timeout_seconds": 0,
                "registration_token": drain_token,
            }),
        )
        .await;
        if wf_st == StatusCode::OK && wf_body["task"].is_object() {
            made_progress = true;
            let task = &wf_body["task"];
            let task_id = task["task_id"].as_str().unwrap();
            let wf_id = task["workflow_id"].as_str().unwrap();
            let wf_attempt = task["workflow_task_attempt"].clone();
            if let Some(tracked) = runs.iter().find(|r| r.workflow_id == wf_id) {
                let (_, hist) = http(
                    &app,
                    "GET",
                    &format!("/api/workflows/{}/runs/{}/history", tracked.workflow_id, tracked.run_id),
                    Value::Null,
                )
                .await;
                let events = hist["events"].as_array().cloned().unwrap_or_default();
                let commands = decide_workflow_commands(tracked.kind, &events);
                let (fin_st, _) = http(
                    &app,
                    "POST",
                    &format!("/api/worker/workflow-tasks/{task_id}/complete"),
                    json!({
                        "lease_owner": drain_worker,
                        "workflow_task_attempt": wf_attempt,
                        "registration_token": drain_token,
                        "commands": commands,
                    }),
                )
                .await;
                log.record(format!("drain wf {wf_id} task={task_id} -> {fin_st}"));
            }
        }

        // Drain any ready activity task.
        let (act_st, act_body) = http(
            &app,
            "POST",
            "/api/worker/activity-tasks/poll",
            json!({
                "worker_id": drain_worker,
                "task_queue": "sim",
                "timeout_seconds": 0,
                "registration_token": drain_token,
            }),
        )
        .await;
        if act_st == StatusCode::OK && act_body["task"].is_object() {
            made_progress = true;
            let task = &act_body["task"];
            let task_id = task["task_id"].as_str().unwrap();
            let attempt_id = task["activity_attempt_id"].clone();
            if task["admission_required"] == true {
                let (adm_st, _) = http(
                    &app,
                    "POST",
                    &format!("/api/worker/activity-tasks/{task_id}/admit"),
                    json!({
                        "lease_owner": drain_worker,
                        "activity_attempt_id": attempt_id,
                        "registration_token": drain_token,
                    }),
                )
                .await;
                log.record(format!("drain act admit {task_id} -> {adm_st}"));
            }
            let (fin_st, _) = http(
                &app,
                "POST",
                &format!("/api/worker/activity-tasks/{task_id}/complete"),
                json!({
                    "lease_owner": drain_worker,
                    "activity_attempt_id": attempt_id,
                    "registration_token": drain_token,
                    "result": envelope(Payload::String("drain-ok".into())),
                }),
            )
            .await;
            log.record(format!("drain act complete {task_id} -> {fin_st}"));
        }

        if !made_progress {
            // Advance simulated clock past abandoned leases and pending timers,
            // refresh the healthy drain worker's registration at the new clock,
            // then run maintenance + repair sweep.
            simulation::advance_clock_ms(45_000);
            log.clock_advanced_secs += 45;
            drain_token = register_worker(&app, drain_worker)
                .await
                .expect("refresh drain worker registration");
            let _ = runtime.simulation_maintenance_tick().await;
            let _ = http(
                &app,
                "POST",
                "/api/system/repair/pass",
                json!({"respect_throttle": false}),
            )
            .await;
        }
    }

    if !converged {
        let mut statuses = Vec::new();
        for run in &runs {
            let (_, desc) = http(
                &app,
                "GET",
                &format!("/api/workflows/{}/runs/{}", run.workflow_id, run.run_id),
                Value::Null,
            )
            .await;
            statuses.push(format!("{}:{}", run.workflow_id, desc["status"]));
        }
        log.fail(&format!(
            "liveness failure: runs did not converge to terminal state within drain budget ({statuses:?})"
        ));
    }

    verify_safety_invariants(&app, &db, &mut runs, &log, "post-drain").await;

    // Liveness cleanup check: closed runs must leave zero open tasks or pending timers.
    let pool = db.inspect_pool().await;
    let open_tasks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM workflow_tasks WHERE status IN ('ready', 'leased')")
            .fetch_one(&pool)
            .await
            .expect("count open tasks");
    let pending_timers: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM workflow_run_timers WHERE status = 'pending'")
            .fetch_one(&pool)
            .await
            .expect("count pending timers");
    pool.close().await;

    log.check(
        open_tasks == 0,
        format!("post-drain leaked {open_tasks} ready/leased tasks after all runs closed"),
    );
    log.check(
        pending_timers == 0,
        format!("post-drain leaked {pending_timers} pending timers after all runs closed"),
    );

    runtime.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seeded_simulation_preserves_safety_and_liveness_across_faults() {
    let _serial = SIM_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let seeds = configured_seeds(6, 0x1111_2222);
    for seed in seeds {
        run_seeded_chaos_simulation(seed).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_poll_deadlines_and_cancellation_interleavings() {
    let _serial = SIM_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let seeds = configured_seeds(3, 0x3333_4444);

    for seed in seeds {
        let _reset = SimulationResetGuard::enter();
        let mut rng = Rng::new(seed);
        let mut log = SimLog::new(seed);
        let db = FileDb::new("longpoll", seed);

        let runtime = db.open_runtime().await;
        let app = router(runtime.clone());
        let w1_tok = register_worker(&app, "lp-w1").await.expect("register lp-w1");
        let _w2_tok = register_worker(&app, "lp-w2").await.expect("register lp-w2");

        // 1. Empty-queue long-poll deadline: must return within timeout_seconds + slack.
        let t0 = Instant::now();
        let (st_wf, body_wf) = http(
            &app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({
                "worker_id": "lp-w1",
                "task_queue": "sim",
                "timeout_seconds": 1,
                "registration_token": w1_tok,
            }),
        )
        .await;
        let elapsed_wf = t0.elapsed();
        log.record(format!("empty wf long-poll(1s) returned {st_wf} in {:?}", elapsed_wf));
        log.check(
            st_wf == StatusCode::OK && body_wf["task"].is_null(),
            format!("empty wf long-poll unexpected response: {st_wf} {body_wf}"),
        );
        log.check(
            elapsed_wf <= Duration::from_secs(5),
            format!("empty wf long-poll exceeded deadline bound: {elapsed_wf:?}"),
        );

        // 2. Wake-on-arrival latency: held long-poll wakes promptly when work is started.
        let app_poll = app.clone();
        let tok_poll = w1_tok.clone();
        let poll_handle = tokio::spawn(async move {
            let started = Instant::now();
            let res = http(
                &app_poll,
                "POST",
                "/api/worker/workflow-tasks/poll",
                json!({
                    "worker_id": "lp-w1",
                    "task_queue": "sim",
                    "timeout_seconds": 5,
                    "registration_token": tok_poll,
                }),
            )
            .await;
            (started.elapsed(), res)
        });

        let wake_delay_ms = 30 + (rng.usize(60) as u64);
        tokio::time::sleep(Duration::from_millis(wake_delay_ms)).await;
        let wake_wf = format!("lp-wake-{seed:x}");
        let (start_st, start_body) = http(
            &app,
            "POST",
            "/api/workflows",
            json!({
                "workflow_id": wake_wf,
                "workflow_type": "sim-wf",
                "task_queue": "sim",
                "input": envelope(Payload::String("wake".into())),
            }),
        )
        .await;
        log.check(
            start_st == StatusCode::CREATED || start_st == StatusCode::OK,
            format!("start {wake_wf} failed: {start_st} {start_body}"),
        );

        let (wake_elapsed, (wake_st, wake_body)) = poll_handle.await.expect("wake poll task");
        log.record(format!("woken wf long-poll returned {wake_st} in {wake_elapsed:?}"));
        log.check(
            wake_st == StatusCode::OK && wake_body["task"]["workflow_id"].as_str() == Some(wake_wf.as_str()),
            format!("woken long-poll missed workflow {wake_wf}: {wake_st} {wake_body}"),
        );
        log.check(
            wake_elapsed < Duration::from_secs(3),
            format!("woken long-poll stalled near 5s timeout: {wake_elapsed:?}"),
        );

        // Complete the woken workflow cleanly.
        let task_id = wake_body["task"]["task_id"].as_str().unwrap();
        let wf_attempt = wake_body["task"]["workflow_task_attempt"].clone();
        let (done_st, done_body) = http(
            &app,
            "POST",
            &format!("/api/worker/workflow-tasks/{task_id}/complete"),
            json!({
                "lease_owner": "lp-w1",
                "workflow_task_attempt": wf_attempt,
                "registration_token": w1_tok,
                "commands": [{"type": "complete_workflow", "result": envelope(Payload::String("woken-ok".into()))}],
            }),
        )
        .await;
        log.check(done_st == StatusCode::OK, format!("complete woken wf failed: {done_st} {done_body}"));

        // 3. Mid-poll client cancellation interleaving:
        //    Spawn a held long-poll, start a workflow, abruptly abort the client
        //    future (simulating TCP drop mid-poll), then advance simulated clock
        //    + run maintenance sweep and assert a healthy worker claims and
        //    completes the workflow without any wedged task.
        let app_cancel = app.clone();
        let tok_cancel = w1_tok.clone();
        let cancel_handle = tokio::spawn(async move {
            let _ = http(
                &app_cancel,
                "POST",
                "/api/worker/workflow-tasks/poll",
                json!({
                    "worker_id": "lp-w1",
                    "task_queue": "sim",
                    "timeout_seconds": 5,
                    "registration_token": tok_cancel,
                }),
            )
            .await;
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let cancel_wf = format!("lp-cancel-{seed:x}");
        let (cs_st, cs_body) = http(
            &app,
            "POST",
            "/api/workflows",
            json!({
                "workflow_id": cancel_wf,
                "workflow_type": "sim-wf",
                "task_queue": "sim",
                "input": envelope(Payload::String("cancel-race".into())),
            }),
        )
        .await;
        log.check(
            cs_st == StatusCode::CREATED || cs_st == StatusCode::OK,
            format!("start {cancel_wf} failed: {cs_st} {cs_body}"),
        );
        let cancel_run_id = cs_body["run_id"].as_str().unwrap().to_owned();

        // Abort the in-flight poll future after a seeded sub-millisecond/ms jitter.
        let abort_jitter_ms = rng.usize(15) as u64;
        if abort_jitter_ms > 0 {
            tokio::time::sleep(Duration::from_millis(abort_jitter_ms)).await;
        }
        cancel_handle.abort();
        let _ = cancel_handle.await;
        log.record(format!("aborted held long-poll after {abort_jitter_ms}ms jitter"));

        // Advance simulated clock past lease expiry + run maintenance sweep so
        // whether the aborted poll lost the race or leased-before-disconnect,
        // w2 MUST recover and complete the workflow.
        simulation::advance_clock_ms(90_000);
        log.clock_advanced_secs += 90;
        let mut w2_tok = register_worker(&app, "lp-w2")
            .await
            .expect("refresh lp-w2 registration after clock jump");
        let _ = runtime.simulation_maintenance_tick().await;

        let mut completed = false;
        for _ in 0..10 {
            let (p_st, p_body) = http(
                &app,
                "POST",
                "/api/worker/workflow-tasks/poll",
                json!({
                    "worker_id": "lp-w2",
                    "task_queue": "sim",
                    "timeout_seconds": 0,
                    "registration_token": w2_tok,
                }),
            )
            .await;
            if p_st == StatusCode::OK && p_body["task"].is_object() {
                let tid = p_body["task"]["task_id"].as_str().unwrap();
                let wf_attempt = p_body["task"]["workflow_task_attempt"].clone();
                let (fin_st, _) = http(
                    &app,
                    "POST",
                    &format!("/api/worker/workflow-tasks/{tid}/complete"),
                    json!({
                        "lease_owner": "lp-w2",
                        "workflow_task_attempt": wf_attempt,
                        "registration_token": w2_tok,
                        "commands": [{"type": "complete_workflow", "result": envelope(Payload::String("recovered".into()))}],
                    }),
                )
                .await;
                if fin_st == StatusCode::OK {
                    completed = true;
                    break;
                }
            }
            simulation::advance_clock_ms(45_000);
            w2_tok = register_worker(&app, "lp-w2")
                .await
                .expect("refresh lp-w2 registration");
            let _ = runtime.simulation_maintenance_tick().await;
        }

        let (_, desc) = http(
            &app,
            "GET",
            &format!("/api/workflows/{cancel_wf}/runs/{cancel_run_id}"),
            Value::Null,
        )
        .await;
        log.check(
            completed && desc["status"].as_str() == Some("completed"),
            format!("cancelled long-poll wedged workflow {cancel_wf}: status={desc}"),
        );

        runtime.close().await;
    }
}
