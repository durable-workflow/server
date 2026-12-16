//! Randomized model-based property tests against the live HTTP Server and
//! database (Server #1850).
//!
//! Drives the real Server with randomized sequences of operations derived from
//! the Lean `Lease` and `Receipts` models (`formal/DurableWorkflow/`),
//! comparing every step's outcome against the reference state machine and
//! checking direct SQL invariants (contiguous history sequences, at-most-once
//! settlement, zero leaked open tasks on closed runs, unique keyed receipts).
//!
//! Deterministic by default; set `DW_PROP_SEED` or `DW_PROP_CASES` to explore
//! other seeds or run deeper local soak checks.

use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

const PROTOCOL: &str = "1.20";
const LEASE_TOKEN: &str = "lease_registration_token";
const DELIVERY: &str = "activity_delivery_release_v1";
const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";
const DEFAULT_SEED: u64 = 0x5EED_1850_ABCD_0001;

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { DEFAULT_SEED } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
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

fn seed(suite_tag: u64) -> u64 {
    std::env::var("DW_PROP_SEED")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SEED)
        ^ suite_tag
}

fn cases(default: usize) -> usize {
    std::env::var("DW_PROP_CASES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

/// Asserts that `workflow_history_events` for `run_id` has strictly contiguous
/// sequences `1..=N` with no gaps or duplicates.
async fn assert_contiguous_history(app: &Router, workflow_id: &str, run_id: &str, context: &str) {
    let history = run_history(app, &json!(workflow_id), &json!(run_id)).await;
    let events = history.as_array().expect("history array");
    assert!(!events.is_empty(), "{context}: empty history for {run_id}");
    for (idx, event) in events.iter().enumerate() {
        let expected = (idx + 1) as i64;
        assert_eq!(
            event["sequence"].as_i64(),
            Some(expected),
            "{context}: non-contiguous history sequence at index {idx}: {history}"
        );
    }
}

// ============================================================================
// Part 1: Randomized Lease + Run-Close Model-Based Property Test
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskKind {
    Workflow,
    Activity,
}

impl TaskKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Workflow => "workflow",
            Self::Activity => "activity",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunState {
    Open,
    Cancelled,
    CooperativelyCancelled,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelLease {
    owner: String,
    attempt: u64,
    expired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskStatus {
    Ready,
    Provisional(ModelLease),
    Leased(ModelLease),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaseAct {
    Admit,
    Release,
    Heartbeat,
    Complete,
    FailRetry,
    FailFinal,
}

#[derive(Clone, Debug)]
enum LeaseOp {
    Register(String),
    Poll(String),
    Act {
        act: LeaseAct,
        owner: String,
        reg_worker: String,
        reg_num: u64,
        attempt: u64,
    },
    ExpireAndMaybeRepair,
    CancelDirect,
    CancelCooperatively,
    Terminate,
}

struct LeaseModel {
    kind: TaskKind,
    abandon: bool,
    admission: bool,
    /// Mirrors `activity_executions.status == 'running'` vs `'pending'`:
    /// provisional delivery (`activity_delivery_release_v1`) only applies while
    /// the run is open and the activity execution is still `'pending'`
    /// (`store.rs` `delivery` gate).
    activity_started: bool,
    run: RunState,
    attempt: u64,
    status: TaskStatus,
    next_token: u64,
    workers: HashMap<String, u64>,
    reg_tokens: HashMap<(String, u64), u64>,
    reg_counts: HashMap<String, u64>,
    settled: HashSet<u64>,
}

impl LeaseModel {
    fn new(kind: TaskKind, abandon: bool, admission: bool) -> Self {
        Self {
            kind,
            abandon,
            admission,
            activity_started: false,
            run: RunState::Open,
            attempt: 0,
            status: TaskStatus::Ready,
            next_token: 1,
            workers: HashMap::new(),
            reg_tokens: HashMap::new(),
            reg_counts: HashMap::new(),
            settled: HashSet::new(),
        }
    }

    fn run_allows(&self, run: RunState) -> bool {
        run == RunState::Open
            || (run == RunState::CooperativelyCancelled
                && self.kind == TaskKind::Activity
                && self.abandon)
    }

    fn claimable(&self) -> bool {
        match &self.status {
            TaskStatus::Ready => true,
            TaskStatus::Leased(l) => self.kind == TaskKind::Workflow && l.expired,
            _ => false,
        }
    }

    fn authorize(&self, owner: &str, token: u64, attempt: u64, lease: &ModelLease) -> bool {
        self.run_allows(self.run)
            && !lease.expired
            && lease.owner == owner
            && lease.attempt == attempt
            && self.workers.get(owner).copied() == Some(token)
    }

    fn step(&mut self, op: &LeaseOp) -> (&'static str, Option<(u64, bool)>) {
        match op {
            LeaseOp::Register(w) => {
                let tok = self.next_token;
                self.next_token += 1;
                self.workers.insert(w.clone(), tok);
                let count = self.reg_counts.entry(w.clone()).or_default();
                *count += 1;
                self.reg_tokens.insert((w.clone(), *count), tok);
                let held_by_w = match &self.status {
                    TaskStatus::Provisional(l) | TaskStatus::Leased(l) => l.owner == *w,
                    _ => false,
                };
                if held_by_w {
                    self.status = TaskStatus::Ready;
                }
                ("registered", None)
            }
            LeaseOp::Poll(w) => {
                if !self.workers.contains_key(w) || !self.run_allows(self.run) || !self.claimable()
                {
                    return ("refused", None);
                }
                self.attempt += 1;
                let lease = ModelLease {
                    owner: w.clone(),
                    attempt: self.attempt,
                    expired: false,
                };
                let provisional = self.admission
                    && self.kind == TaskKind::Activity
                    && self.run == RunState::Open
                    && !self.activity_started;
                self.status = if provisional {
                    TaskStatus::Provisional(lease)
                } else {
                    if self.kind == TaskKind::Activity {
                        self.activity_started = true;
                    }
                    TaskStatus::Leased(lease)
                };
                ("delivered", Some((self.attempt, provisional)))
            }
            LeaseOp::Act {
                act,
                owner,
                reg_worker,
                reg_num,
                attempt,
            } => {
                let token = self
                    .reg_tokens
                    .get(&(reg_worker.clone(), *reg_num))
                    .copied()
                    .unwrap_or(0);
                match act {
                    LeaseAct::Admit => match &self.status {
                        // `activity_deliveries::delivery_activity` requires an active (open) run.
                        TaskStatus::Provisional(l)
                            if self.run == RunState::Open
                                && self.authorize(owner, token, *attempt, l) =>
                        {
                            self.activity_started = true;
                            self.status = TaskStatus::Leased(ModelLease {
                                owner: l.owner.clone(),
                                attempt: l.attempt,
                                expired: false,
                            });
                            ("accepted", None)
                        }
                        _ => ("refused", None),
                    },
                    LeaseAct::Release => match &self.status {
                        TaskStatus::Provisional(l)
                            if self.run == RunState::Open
                                && self.authorize(owner, token, *attempt, l) =>
                        {
                            self.status = TaskStatus::Ready;
                            ("accepted", None)
                        }
                        _ => ("refused", None),
                    },
                    LeaseAct::Heartbeat => match &self.status {
                        TaskStatus::Leased(l) if self.authorize(owner, token, *attempt, l) => {
                            self.status = TaskStatus::Leased(ModelLease {
                                owner: l.owner.clone(),
                                attempt: l.attempt,
                                expired: false,
                            });
                            ("accepted", None)
                        }
                        _ => ("refused", None),
                    },
                    LeaseAct::Complete => match &self.status {
                        TaskStatus::Leased(l) if self.authorize(owner, token, *attempt, l) => {
                            assert!(
                                self.settled.insert(*attempt),
                                "model invariant violated: duplicate settlement of attempt {attempt}"
                            );
                            self.status = TaskStatus::Closed;
                            if self.kind == TaskKind::Workflow {
                                // `complete_workflow` closes the workflow run.
                                self.run = RunState::Closed;
                            }
                            ("accepted", None)
                        }
                        _ => ("refused", None),
                    },
                    LeaseAct::FailRetry | LeaseAct::FailFinal => match &self.status {
                        TaskStatus::Leased(l) if self.authorize(owner, token, *attempt, l) => {
                            assert!(
                                self.settled.insert(*attempt),
                                "model invariant violated: duplicate settlement of attempt {attempt}"
                            );
                            self.status = if *act == LeaseAct::FailRetry {
                                self.activity_started = false;
                                TaskStatus::Ready
                            } else {
                                TaskStatus::Closed
                            };
                            ("accepted", None)
                        }
                        _ => ("refused", None),
                    },
                }
            }
            LeaseOp::ExpireAndMaybeRepair => {
                if let TaskStatus::Leased(l) = &mut self.status {
                    l.expired = true;
                    if self.kind == TaskKind::Activity {
                        // In the harness we expire and wait for repair so the
                        // activity transitions cleanly back to pending/ready.
                        self.activity_started = false;
                        self.status = TaskStatus::Ready;
                    }
                }
                ("accepted", None)
            }
            LeaseOp::CancelDirect => {
                if self.run != RunState::Open {
                    return ("refused", None);
                }
                self.run = RunState::Cancelled;
                if !self.run_allows(self.run) {
                    self.status = TaskStatus::Closed;
                }
                ("accepted", None)
            }
            LeaseOp::CancelCooperatively => {
                if self.run != RunState::Open {
                    return ("refused", None);
                }
                self.run = RunState::CooperativelyCancelled;
                if !self.run_allows(self.run) {
                    self.status = TaskStatus::Closed;
                }
                ("accepted", None)
            }
            LeaseOp::Terminate => {
                if self.run != RunState::Open {
                    return ("refused", None);
                }
                self.run = RunState::Closed;
                if !self.run_allows(self.run) {
                    self.status = TaskStatus::Closed;
                }
                ("accepted", None)
            }
        }
    }
}

fn generate_lease_trace(rng: &mut Rng, kind: TaskKind, abandon: bool, admission: bool) -> Vec<LeaseOp> {
    let workers = ["a", "b"];
    let mut ops = Vec::new();
    // Always register at least one worker so the trace does meaningful work.
    ops.push(LeaseOp::Register("a".into()));
    if rng.bool() {
        ops.push(LeaseOp::Register("b".into()));
    }

    let mut sim = LeaseModel::new(kind, abandon, admission);
    for op in &ops {
        sim.step(op);
    }

    let steps = 10 + rng.usize(10);
    for _ in 0..steps {
        let registered: Vec<String> = sim.workers.keys().cloned().collect();
        let all_regs: Vec<(String, u64)> = sim.reg_tokens.keys().cloned().collect();

        let pick = rng.usize(100);
        let op = if pick < 12 {
            // Register or re-register (rotates token and releases held task).
            LeaseOp::Register(workers[rng.usize(workers.len())].into())
        } else if pick < 32 {
            let w = workers[rng.usize(workers.len())].into();
            LeaseOp::Poll(w)
        } else if pick < 80 && sim.attempt > 0 && !all_regs.is_empty() {
            // Choose a claim — sometimes the legitimate current holder, sometimes
            // a stale token, wrong owner, wrong attempt, or wrong state.
            let (owner, (reg_worker, reg_num), attempt) =
                match (&sim.status, rng.usize(3) != 0) {
                    (TaskStatus::Leased(l) | TaskStatus::Provisional(l), true) => {
                        let reg_num = sim.reg_counts[&l.owner];
                        (l.owner.clone(), (l.owner.clone(), reg_num), l.attempt)
                    }
                    _ => {
                        let owner = registered[rng.usize(registered.len())].clone();
                        let reg = all_regs[rng.usize(all_regs.len())].clone();
                        let att = if kind == TaskKind::Workflow && rng.usize(4) == 0 {
                            sim.attempt + 1
                        } else {
                            1 + rng.usize(sim.attempt as usize) as u64
                        };
                        (owner, reg, att)
                    }
                };
            let act = match kind {
                TaskKind::Workflow => match rng.usize(3) {
                    0 => LeaseAct::Heartbeat,
                    1 => LeaseAct::Complete,
                    _ => {
                        // Only send fail_retry from non-holders on workflow tasks
                        // (workflow fail retry has server-side backoff).
                        let is_valid_holder = matches!(
                            &sim.status,
                            TaskStatus::Leased(l) if sim.authorize(&owner, sim.reg_tokens.get(&(reg_worker.clone(), reg_num)).copied().unwrap_or(0), attempt, l)
                        );
                        if is_valid_holder {
                            LeaseAct::Heartbeat
                        } else {
                            LeaseAct::FailRetry
                        }
                    }
                },
                TaskKind::Activity => match rng.usize(6) {
                    0 => LeaseAct::Admit,
                    1 => LeaseAct::Release,
                    2 => LeaseAct::Heartbeat,
                    3 => LeaseAct::Complete,
                    4 => LeaseAct::FailRetry,
                    _ => LeaseAct::FailFinal,
                },
            };
            LeaseOp::Act {
                act,
                owner,
                reg_worker,
                reg_num,
                attempt,
            }
        } else if pick < 88 && matches!(sim.status, TaskStatus::Leased(_)) && sim.run_allows(sim.run) {
            LeaseOp::ExpireAndMaybeRepair
        } else if pick < 93 {
            LeaseOp::CancelDirect
        } else if pick < 97 && abandon && kind == TaskKind::Activity && sim.run == RunState::Open {
            LeaseOp::CancelCooperatively
        } else {
            LeaseOp::Terminate
        };

        sim.step(&op);
        ops.push(op);
    }
    ops
}

/// Drives randomized lease + run-close traces against the real HTTP Server and
/// asserts step-by-step agreement with the Lean model plus SQL invariants.
#[tokio::test]
async fn random_lease_traces_match_the_model_and_invariants() {
    let s = seed(0x1001);
    let mut rng = Rng::new(s);
    let total = cases(12);

    for case in 0..total {
        let kind = if case % 3 == 0 {
            TaskKind::Workflow
        } else {
            TaskKind::Activity
        };
        let abandon = kind == TaskKind::Activity && (case % 2 == 1);
        let admission = kind == TaskKind::Activity && rng.bool();
        let trace = generate_lease_trace(&mut rng, kind, abandon, admission);

        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let workflow_id = format!("prop-lease-{case}");

        let started = start(&app, &workflow_id).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        if kind == TaskKind::Activity {
            if abandon {
                let (status, body) = request_protocol(
                    &app,
                    "POST",
                    "/api/worker/register",
                    json!({"worker_id":"setup","task_queue":"test","runtime":"php",
                        "supported_workflow_types":["echo"],"supported_activity_types":[],
                        "capabilities":["cooperative_cancellation"]}),
                    PROTOCOL,
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "seed={s} case={case}: {body}");
            } else {
                register(&app, "setup", json!(["echo"]), json!([])).await;
            }
            let wf_task = if abandon {
                let (status, body) = request_protocol(
                    &app,
                    "POST",
                    "/api/worker/workflow-tasks/poll",
                    json!({"worker_id":"setup","task_queue":"test","timeout_seconds":0}),
                    PROTOCOL,
                )
                .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                body["task"].clone()
            } else {
                poll(&app, "setup", "workflow").await
            };
            let mut cmd = json!({"type":"schedule_activity","activity_type":"act",
                "arguments":envelope(Payload::Array(vec![])),
                "retry_policy":{"max_attempts":50,"backoff_seconds":[0]}});
            if abandon {
                cmd["cancellation_policy"] = json!("abandon");
                cmd["start_to_close_timeout"] = json!(300);
                cmd["schedule_to_close_timeout"] = json!(600);
            }
            let (status, body) = if abandon {
                request_protocol(
                    &app,
                    "POST",
                    &format!(
                        "/api/worker/workflow-tasks/{}/complete",
                        wf_task["task_id"].as_str().unwrap()
                    ),
                    completion(&wf_task, json!([cmd])),
                    PROTOCOL,
                )
                .await
            } else {
                finish_task(&app, &wf_task, json!([cmd])).await
            };
            assert_eq!(status, StatusCode::OK, "seed={s} case={case}: {body}");
        }

        let mut model = LeaseModel::new(kind, abandon, admission);
        let mut tokens: HashMap<(String, u64), String> = HashMap::new();
        let mut regs: HashMap<String, u64> = HashMap::new();
        let mut deliveries: HashMap<u64, Value> = HashMap::new();
        let mut polls = 0_u64;
        let mut server_settled_attempts: HashSet<u64> = HashSet::new();

        for (step_idx, op) in trace.iter().enumerate() {
            let (expected_class, expected_attempt) = model.step(op);
            let ctx = format!("seed={s} case={case} kind={kind:?} abandon={abandon} admission={admission} step={step_idx} op={op:?}");

            let actual_class = match op {
                LeaseOp::Register(worker) => {
                    let mut capabilities = vec![json!(LEASE_TOKEN)];
                    if admission {
                        capabilities.push(json!(DELIVERY));
                    }
                    let (status, body) = request_protocol(
                        &app,
                        "POST",
                        "/api/worker/register",
                        json!({"worker_id":worker,"task_queue":"test","runtime":"rust",
                            "supported_workflow_types":["echo"],"supported_activity_types":["act"],
                            "capabilities":capabilities}),
                        PROTOCOL,
                    )
                    .await;
                    assert!(status.is_success(), "{ctx}: register failed: {body}");
                    let count = regs.entry(worker.clone()).or_default();
                    *count += 1;
                    let token = body["registration_token"].as_str().unwrap().to_owned();
                    tokens.insert((worker.clone(), *count), token);
                    "registered"
                }
                LeaseOp::Poll(worker) => {
                    polls += 1;
                    let count = regs.get(worker).copied().unwrap_or_default();
                    let tok = tokens
                        .get(&(worker.clone(), count))
                        .map_or(Value::Null, |t| json!(t));
                    let (status, body) = request_protocol(
                        &app,
                        "POST",
                        &format!("/api/worker/{}-tasks/poll", kind.as_str()),
                        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":0,
                            "poll_request_id":format!("prop-{case}-{polls}"),
                            "registration_token":tok}),
                        PROTOCOL,
                    )
                    .await;
                    if status == StatusCode::CONFLICT {
                        "refused"
                    } else {
                        assert_eq!(status, StatusCode::OK, "{ctx}: poll status {body}");
                        if body["task"].is_object() {
                            let task = body["task"].clone();
                            let (exp_att, exp_provisional) = expected_attempt.expect(&ctx);
                            if kind == TaskKind::Workflow {
                                assert_eq!(task["workflow_task_attempt"], json!(exp_att), "{ctx}: {task}");
                            }
                            if kind == TaskKind::Activity {
                                assert_eq!(
                                    task["admission_required"] == true,
                                    exp_provisional,
                                    "{ctx}: {task}"
                                );
                            }
                            deliveries.insert(exp_att, task);
                            "delivered"
                        } else {
                            "refused"
                        }
                    }
                }
                LeaseOp::Act {
                    act,
                    owner,
                    reg_worker,
                    reg_num,
                    attempt,
                } => {
                    let token = tokens[&(reg_worker.clone(), *reg_num)].clone();
                    let delivery = deliveries
                        .get(attempt)
                        .or_else(|| deliveries.values().next())
                        .expect(&ctx);
                    let task_id = delivery["task_id"].as_str().unwrap();
                    let mut body = json!({"lease_owner":owner,"registration_token":token});
                    if kind == TaskKind::Workflow {
                        body["workflow_task_attempt"] = json!(attempt);
                    } else {
                        body["activity_attempt_id"] = delivery["activity_attempt_id"].clone();
                    }
                    let route = match act {
                        LeaseAct::Admit => "admit",
                        LeaseAct::Release => "release",
                        LeaseAct::Heartbeat => "heartbeat",
                        LeaseAct::Complete => {
                            if kind == TaskKind::Workflow {
                                body["commands"] = json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]);
                            } else {
                                body["result"] = envelope(Payload::Null);
                            }
                            "complete"
                        }
                        LeaseAct::FailRetry => {
                            body["failure"] = json!({"type":"RuntimeException","message":"prop fail","non_retryable":false});
                            "fail"
                        }
                        LeaseAct::FailFinal => {
                            body["failure"] = json!({"type":"RuntimeException","message":"prop fail","non_retryable":true});
                            "fail"
                        }
                    };
                    let (status, answer) = request_protocol(
                        &app,
                        "POST",
                        &format!("/api/worker/{}-tasks/{task_id}/{route}", kind.as_str()),
                        body,
                        PROTOCOL,
                    )
                    .await;
                    let recorded = match (kind, route) {
                        (TaskKind::Workflow, "heartbeat") => answer["renewed"] == true,
                        (TaskKind::Activity, "heartbeat") => answer["heartbeat_recorded"] == true,
                        _ => answer["recorded"] != false,
                    };
                    if status.is_success() && recorded {
                        if matches!(act, LeaseAct::Complete | LeaseAct::FailRetry | LeaseAct::FailFinal) {
                            assert!(
                                server_settled_attempts.insert(*attempt),
                                "{ctx}: Server settled attempt {attempt} twice! answer={answer}"
                            );
                        }
                        "accepted"
                    } else {
                        "refused"
                    }
                }
                LeaseOp::ExpireAndMaybeRepair => {
                    database
                        .execute(sqlx::AssertSqlSafe(format!(
                            "UPDATE workflow_tasks SET lease_expires_at={LONG_AGO} WHERE status='leased'"
                        )))
                        .await;
                    if kind == TaskKind::Activity {
                        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
                        loop {
                            let ready = task_retry::rows(
                                &database,
                                "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='activity' AND status='ready'",
                            )
                            .await;
                            if ready > 0 {
                                break;
                            }
                            assert!(
                                tokio::time::Instant::now() < deadline,
                                "{ctx}: activity not repaired within 10s"
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                    }
                    "accepted"
                }
                LeaseOp::CancelDirect => {
                    let (status, _) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{workflow_id}/cancel"),
                        json!({"reason":"prop direct cancel"}),
                    )
                    .await;
                    if status.is_success() { "accepted" } else { "refused" }
                }
                LeaseOp::CancelCooperatively => {
                    let (status, requested) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{workflow_id}/request-cancellation"),
                        json!({"reason":"prop coop cancel","cleanup_timeout_seconds":60}),
                    )
                    .await;
                    assert_eq!(status, StatusCode::ACCEPTED, "{ctx}: {requested}");
                    let req_id = requested["cancellation_request"]["request_id"].clone();
                    let (status, polled) = request_protocol(
                        &app,
                        "POST",
                        "/api/worker/workflow-tasks/poll",
                        json!({"worker_id":"setup","task_queue":"test","timeout_seconds":0}),
                        PROTOCOL,
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {polled}");
                    let resumed = polled["task"].clone();
                    let (status, delivered) = request_protocol(
                        &app,
                        "POST",
                        &format!(
                            "/api/worker/workflow-tasks/{}/deliver-cancellation",
                            resumed["task_id"].as_str().unwrap()
                        ),
                        json!({"lease_owner":resumed["lease_owner"],
                            "workflow_task_attempt":resumed["workflow_task_attempt"],
                            "request_id":req_id,"sequence":1,"call_kind":"activity"}),
                        PROTOCOL,
                    )
                    .await;
                    assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{ctx}: {delivered}");
                    let (status, closed) = finish_task(
                        &app,
                        &resumed,
                        json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{ctx}: {closed}");
                    "accepted"
                }
                LeaseOp::Terminate => {
                    let (status, _) = request(
                        &app,
                        "POST",
                        &format!("/api/workflows/{workflow_id}/terminate"),
                        json!({"reason":"prop terminate"}),
                    )
                    .await;
                    if status.is_success() { "accepted" } else { "refused" }
                }
            };

            assert_eq!(
                actual_class, expected_class,
                "{ctx}: Server answered {actual_class}, model expected {expected_class}\ntrace={trace:?}"
            );
        }

        // Direct SQL & history invariants after every randomized trace.
        assert_contiguous_history(&app, &workflow_id, &run_id, &format!("seed={s} case={case}")).await;
        if matches!(model.run, RunState::Closed | RunState::Cancelled) {
            let open_tasks = task_retry::rows(
                &database,
                "SELECT COUNT(*) FROM workflow_tasks WHERE status IN ('ready','leased')",
            )
            .await;
            assert_eq!(
                open_tasks, 0,
                "seed={s} case={case}: closed/cancelled run leaked {open_tasks} open tasks"
            );
        }

        runtime.close().await;
        database.remove().await;
    }
}

// ============================================================================
// Part 2: Randomized Keyed Command Receipt Model-Based Property Test
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReceiptIntent {
    name: String,
    arg: i64,
    target_run: Option<usize>,
}

#[derive(Clone, Debug)]
enum ReceiptOp {
    Signal {
        key: Option<String>,
        intent: ReceiptIntent,
    },
    Close,
    ContinueAsNew,
}

struct ReceiptModel {
    run: usize,
    running: bool,
    next_cmd: u64,
    receipts: HashMap<String, (ReceiptIntent, u64)>,
}

impl ReceiptModel {
    fn new() -> Self {
        Self {
            run: 0,
            running: true,
            next_cmd: 0,
            receipts: HashMap::new(),
        }
    }

    fn step(&mut self, op: &ReceiptOp) -> (&'static str, Option<u64>) {
        match op {
            ReceiptOp::Signal { key, intent } => {
                if let Some(k) = key {
                    if let Some((orig, cmd)) = self.receipts.get(k) {
                        return if orig == intent {
                            ("retained", Some(*cmd))
                        } else {
                            ("conflict", Some(*cmd))
                        };
                    }
                }
                if intent.target_run.is_some_and(|target| target != self.run) {
                    return ("historical_run", None);
                }
                let cmd = self.next_cmd;
                self.next_cmd += 1;
                if !self.running {
                    return ("rejected", Some(cmd));
                }
                if let Some(k) = key {
                    self.receipts.insert(k.clone(), (intent.clone(), cmd));
                }
                ("accepted", Some(cmd))
            }
            ReceiptOp::Close => {
                self.running = false;
                ("done", None)
            }
            ReceiptOp::ContinueAsNew => {
                if self.running {
                    self.run += 1;
                    ("done", None)
                } else {
                    ("refused", None)
                }
            }
        }
    }
}

/// Drives randomized keyed/unkeyed signal traces across `continue_as_new` and
/// `close` against the real Server and asserts exact receipt & command-id
/// agreement with the Lean `Receipts` model.
#[tokio::test]
async fn random_receipt_traces_match_the_model_and_invariants() {
    let s = seed(0x2002);
    let mut rng = Rng::new(s);
    let total = cases(8);
    let keys = ["k0", "k1", "k2", "k3"];
    let names = ["note", "other"];

    for case in 0..total {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let workflow_id = format!("prop-receipts-{case}");
        let started = start(&app, &workflow_id).await;
        let mut runs = vec![started["run_id"].as_str().unwrap().to_owned()];

        let mut model = ReceiptModel::new();
        let mut cmd_ids: BTreeMap<u64, String> = BTreeMap::new();
        let mut trace = Vec::new();

        let steps = 14 + rng.usize(8);
        for step_idx in 0..steps {
            let pick = rng.usize(100);
            let op = if pick < 78 || !model.running {
                let key = if rng.usize(5) == 0 {
                    None
                } else {
                    Some(keys[rng.usize(keys.len())].to_owned())
                };
                let target_run = if rng.usize(3) == 0 {
                    Some(rng.usize(runs.len()))
                } else {
                    None
                };
                ReceiptOp::Signal {
                    key,
                    intent: ReceiptIntent {
                        name: names[rng.usize(names.len())].to_owned(),
                        arg: rng.usize(3) as i64,
                        target_run,
                    },
                }
            } else if pick < 90 && runs.len() < 3 {
                ReceiptOp::ContinueAsNew
            } else {
                ReceiptOp::Close
            };
            trace.push(op.clone());

            let (expected_class, expected_cmd) = model.step(&op);
            let ctx = format!("seed={s} case={case} step={step_idx} op={op:?}");

            match op {
                ReceiptOp::Close | ReceiptOp::ContinueAsNew => {
                    register(&app, "prop-receipts-worker", json!(["echo"]), json!([])).await;
                    let cmd_json = match op {
                        ReceiptOp::Close => {
                            json!({"type":"complete_workflow","result":envelope(Payload::Null)})
                        }
                        ReceiptOp::ContinueAsNew => json!({"type":"continue_as_new"}),
                        _ => unreachable!(),
                    };
                    let current = runs.last().unwrap().clone();
                    let mut moved = false;
                    for _ in 0..16 {
                        let task = poll(&app, "prop-receipts-worker", "workflow").await;
                        assert!(task.is_object(), "{ctx}: no workflow task");
                        let (status, body) = finish_task(&app, &task, json!([cmd_json.clone()])).await;
                        assert_eq!(status, StatusCode::OK, "{ctx}: {body}");
                        let (_, desc) =
                            request(&app, "GET", &format!("/api/workflows/{workflow_id}"), Value::Null)
                                .await;
                        if desc["run_id"] != current.as_str() || desc["status"] != "running" {
                            if desc["run_id"] != current.as_str() {
                                runs.push(desc["run_id"].as_str().unwrap().to_owned());
                            }
                            moved = true;
                            break;
                        }
                    }
                    assert!(moved, "{ctx}: run did not advance");
                    assert_eq!(expected_class, "done");
                }
                ReceiptOp::Signal { key, intent } => {
                    let mut body = json!({"input":envelope(Payload::Array(vec![Payload::Long(intent.arg)]))});
                    if let Some(k) = &key {
                        body["request_id"] = json!(k);
                    }
                    let path = match intent.target_run {
                        Some(r) => format!(
                            "/api/workflows/{workflow_id}/runs/{}/signal/{}",
                            runs[r], intent.name
                        ),
                        None => format!("/api/workflows/{workflow_id}/signal/{}", intent.name),
                    };
                    let (status, answer) = request(&app, "POST", &path, body).await;
                    let command = answer["command_id"]
                        .as_str()
                        .or(answer["retained_command_id"].as_str())
                        .map(str::to_owned);
                    let actual_class = if status.is_success() && answer["retained"] == true {
                        "retained"
                    } else if status.is_success() && answer["outcome"] == "signal_received" {
                        "accepted"
                    } else if status == StatusCode::CONFLICT
                        && answer["reason"] == "request_id_conflict"
                    {
                        "conflict"
                    } else if status == StatusCode::CONFLICT
                        && answer["reason"] == "historical_run_command_rejected"
                    {
                        "historical_run"
                    } else if answer["outcome"] == "rejected_not_active" {
                        "rejected"
                    } else {
                        "unexpected"
                    };
                    assert_eq!(
                        actual_class, expected_class,
                        "{ctx}: Server answered {actual_class} ({status}): {answer}\ntrace={trace:?}"
                    );
                    if let Some(model_cmd) = expected_cmd {
                        let actual_cmd = command.unwrap_or_else(|| panic!("{ctx}: missing command_id: {answer}"));
                        match cmd_ids.get(&model_cmd) {
                            Some(known) => assert_eq!(known, &actual_cmd, "{ctx}: command id drift"),
                            None => {
                                assert!(
                                    matches!(actual_class, "accepted" | "rejected"),
                                    "{ctx}: unknown command {actual_cmd} on {actual_class}"
                                );
                                assert!(
                                    !cmd_ids.values().any(|k| k == &actual_cmd),
                                    "{ctx}: reused command id {actual_cmd}"
                                );
                                cmd_ids.insert(model_cmd, actual_cmd);
                            }
                        }
                    }
                }
            }
        }

        for run_id in &runs {
            assert_contiguous_history(&app, &workflow_id, run_id, &format!("seed={s} case={case}")).await;
        }
        let duplicate_keys = task_retry::rows(
            &database,
            "SELECT COUNT(*) FROM (SELECT workflow_instance_id, command_type, request_id FROM workflow_commands WHERE request_id IS NOT NULL GROUP BY workflow_instance_id, command_type, request_id HAVING COUNT(*) > 1) dup",
        )
        .await;
        assert_eq!(
            duplicate_keys, 0,
            "seed={s} case={case}: duplicate reserved request_ids in workflow_commands"
        );

        runtime.close().await;
        database.remove().await;
    }
}
