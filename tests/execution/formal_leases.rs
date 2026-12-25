//! Server #1840: replays the Lean model's lease scenarios
//! (`formal/vectors/lease-v1.json`) over the worker HTTP API. The model proves
//! that only the current lease holder, with its current registration token and
//! the current attempt, settles or renews, and at most once; each scenario holds
//! the Server to the model's outcome at every step.
//!
//! A step's outcome is compared as a class: registered, delivered (with the
//! attempt), accepted, or refused. A refusal may be a 409 or a structured
//! answer that records nothing (`recorded: false` for a replayed outcome,
//! `heartbeat_recorded: false`, `renewed: false`).
//!
//! `cancel_run` cancels the scenario's run, whose cleanup time is over before
//! the workflow hears of it, and `terminate_run` terminates it. An `abandon` scenario schedules its activity with the
//! abandon cancellation policy (Server #971). A `single_attempt` scenario
//! schedules it without a retry policy (Server #2033).
use super::*;
use std::collections::HashMap;

const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";
const LEASE_TOKEN: &str = "lease_registration_token";
const DELIVERY: &str = "activity_delivery_release_v1";
const PROTOCOL: &str = "1.20";

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize)]
struct Scenario {
    id: String,
    kind: String,
    steps: Vec<Value>,
    #[serde(default)]
    abandon: bool,
    /// The activity has no retry policy, so its first attempt is its only one.
    #[serde(default)]
    single_attempt: bool,
}

struct Replay<'a> {
    app: Router,
    database: &'a TestDatabase,
    scenario: &'a Scenario,
    /// Whether the scenario's workers negotiate provisional activity delivery.
    admission: bool,
    /// The token each worker's `n`-th registration returned.
    tokens: HashMap<(String, u64), String>,
    registrations: HashMap<String, u64>,
    /// The task each model attempt was delivered as.
    deliveries: HashMap<u64, Value>,
    polls: u64,
}

impl Replay<'_> {
    fn fail(&self, index: usize, step: &Value, detail: String) -> ! {
        panic!("scenario {} step {index} {step}: {detail}", self.scenario.id)
    }

    async fn worker(&self, path: &str, body: Value) -> (StatusCode, Value) {
        request_protocol(&self.app, "POST", path, body, PROTOCOL).await
    }

    async fn register(&mut self, worker: &str) -> &'static str {
        let mut capabilities = vec![json!(LEASE_TOKEN)];
        if self.admission {
            capabilities.push(json!(DELIVERY));
        }
        let (status, body) = self.worker("/api/worker/register", json!({"worker_id":worker,"task_queue":"test",
            "runtime":"rust","supported_workflow_types":["echo"],"supported_activity_types":["act"],
            "capabilities":capabilities})).await;
        if !status.is_success() {
            return "refused";
        }
        let count = self.registrations.entry(worker.to_owned()).or_default();
        *count += 1;
        let token = body["registration_token"].as_str().expect("registration token").to_owned();
        self.tokens.insert((worker.to_owned(), *count), token);
        "registered"
    }

    fn current_token(&self, worker: &str) -> Value {
        let count = self.registrations.get(worker).copied().unwrap_or_default();
        self.tokens.get(&(worker.to_owned(), count)).map_or(Value::Null, |token| json!(token))
    }

    async fn poll(&mut self, worker: &str) -> Option<Value> {
        self.polls += 1;
        let (status, body) = self.worker(&format!("/api/worker/{}-tasks/poll", self.scenario.kind), json!({
            "worker_id":worker,"task_queue":"test","timeout_seconds":0,
            "poll_request_id":format!("formal-{}-{}", self.scenario.id, self.polls),
            "registration_token":self.current_token(worker)})).await;
        assert_eq!(status, StatusCode::OK, "scenario {}: poll: {body}", self.scenario.id);
        body["task"].as_object().map(|_| body["task"].clone())
    }

    /// The request body a claim sends: the delivery it names, the owner it
    /// claims and the token of the registration it presents.
    fn claim(&self, step: &Value, attempt: u64) -> (String, Value) {
        let owner = step["owner"].as_str().unwrap();
        let registration = (step["registration"][0].as_str().unwrap().to_owned(), step["registration"][1].as_u64().unwrap());
        let token = self.tokens.get(&registration).expect("registration in scenario").clone();
        // A workflow claim may name an attempt never delivered; it names the
        // delivered task with that attempt number.
        let delivery = self.deliveries.get(&attempt).or_else(|| self.deliveries.values().next()).expect("a delivery");
        let mut body = json!({"lease_owner":owner,"registration_token":token});
        if self.scenario.kind == "workflow" {
            body["workflow_task_attempt"] = json!(attempt);
        } else {
            body["activity_attempt_id"] = delivery["activity_attempt_id"].clone();
        }
        (delivery["task_id"].as_str().unwrap().to_owned(), body)
    }

    async fn act(&self, index: usize, step: &Value) -> (&'static str, Value) {
        let op = step["op"].as_str().unwrap();
        let attempt = step["attempt"].as_u64().unwrap();
        let (task_id, mut body) = self.claim(step, attempt);
        let route = match op {
            "fail" | "fail_retry" => "fail",
            "admit" | "release" | "heartbeat" | "complete" => op,
            other => self.fail(index, step, format!("unknown operation {other}")),
        };
        match (self.scenario.kind.as_str(), route) {
            ("workflow", "complete") => {
                body["commands"] = json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]);
            }
            ("activity", "complete") => body["result"] = envelope(Payload::Null),
            (_, "fail") => {
                body["failure"] = json!({"type":"RuntimeException","message":"formal lease scenario",
                    "non_retryable":op == "fail"});
            }
            _ => {}
        }
        let path = format!("/api/worker/{}-tasks/{task_id}/{route}", self.scenario.kind);
        let (status, answer) = if self.scenario.kind == "workflow" && attempt == 0 {
            published_schemas::refusing("workflow task attempt 0, below the minimum", self.worker(&path, body)).await
        } else {
            self.worker(&path, body).await
        };
        let recorded = match (self.scenario.kind.as_str(), route) {
            ("workflow", "heartbeat") => answer["renewed"] == true,
            ("activity", "heartbeat") => answer["heartbeat_recorded"] == true,
            // An idempotent replay of an earlier outcome answers 200 and
            // records nothing.
            _ => answer["recorded"] != false,
        };
        (if status.is_success() && recorded { "accepted" } else { "refused" }, json!({"status":status.as_u16(),"reason":answer["reason"],"recorded":answer["recorded"],
            "outcome":answer["outcome"],"can_continue":answer["can_continue"]}))
    }

    /// Requests cancellation, has the setup worker take the resumed workflow
    /// task, deliver the request to the scheduled activity and close the run
    /// cancelled, as a cooperative workflow does.
    async fn cancel_cooperatively(&self) {
        let (status, requested) = request(&self.app, "POST", "/api/workflows/formal-lease/cancel",
            json!({"reason":"formal lease scenario","cleanup_timeout_seconds":60})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
        let request_id = requested["cancellation_request"]["request_id"].clone();
        let (status, polled) = request_protocol(&self.app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"setup","task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{polled}");
        let resumed = polled["task"].clone();
        let (status, delivered) = request_protocol(&self.app, "POST",
            &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", resumed["task_id"].as_str().unwrap()),
            json!({"lease_owner":resumed["lease_owner"],"workflow_task_attempt":resumed["workflow_task_attempt"],
                "request_id":request_id,"sequence":1,"call_kind":"activity"}), PROTOCOL).await;
        assert_eq!((status, delivered["delivered"].clone()), (StatusCode::OK, json!(true)), "{delivered}");
        let (status, closed) = finish_task(&self.app, &resumed, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
        assert_eq!(status, StatusCode::OK, "{closed}");
    }

    async fn expire_leases(&self) {
        self.database
            .execute(sqlx::AssertSqlSafe(format!(
                "UPDATE workflow_tasks SET lease_expires_at={LONG_AGO} WHERE status='leased'"
            )))
            .await;
    }

    /// The Server's repair loop settles an expired activity lease; waits until
    /// it has.
    async fn repair(&self) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let leased = task_retry::rows(self.database,
                "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='activity' AND status='leased'").await;
            if leased == 0 {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "scenario {}: no repaired activity", self.scenario.id);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    async fn run(&mut self) {
        for (index, step) in self.scenario.steps.iter().enumerate() {
            let expected = step["expect"].as_str().unwrap();
            let mut answer = Value::Null;
            let actual = match step["op"].as_str().unwrap() {
                "register" => self.register(step["worker"].as_str().unwrap()).await,
                "poll" => {
                    let delivered = self.poll(step["worker"].as_str().unwrap()).await;
                    match (delivered, expected) {
                        (Some(task), "delivered") => {
                            let attempt = step["attempt"].as_u64().unwrap();
                            if self.scenario.kind == "workflow" && task["workflow_task_attempt"] != attempt {
                                self.fail(index, step, format!("delivered another attempt: {task}"));
                            }
                            if self.scenario.kind == "activity"
                                && (task["admission_required"] == true) != step["provisional"].as_bool().unwrap()
                            {
                                self.fail(index, step, format!("delivered with other admission: {task}"));
                            }
                            self.deliveries.insert(attempt, task);
                            "delivered"
                        }
                        (Some(task), _) => self.fail(index, step, format!("delivered {task}")),
                        (None, _) => "refused",
                    }
                }
                "expire_leases" => {
                    self.expire_leases().await;
                    "accepted"
                }
                "repair" => {
                    self.repair().await;
                    "accepted"
                }
                "cancel_run_cooperatively" => {
                    self.cancel_cooperatively().await;
                    "accepted"
                }
                "cancel_run" => {
                    cancel_without_cleanup(&self.app, self.database, "/api/workflows/formal-lease", "formal lease scenario").await;
                    "accepted"
                }
                "terminate_run" => {
                    let (status, body) = request(&self.app, "POST", "/api/workflows/formal-lease/terminate",
                        json!({"reason":"formal lease scenario"})).await;
                    answer = body;
                    if status.is_success() { "accepted" } else { "refused" }
                }
                _ => {
                    let (class, body) = self.act(index, step).await;
                    answer = body;
                    class
                }
            };
            if actual != expected {
                self.fail(index, step, format!("the Server answered {actual}, the model {expected}: {answer}"));
            }
        }
    }
}

/// Runs the scenario's setup: one run whose task the scenario drives. An
/// activity scenario's run schedules one activity first, retryable unless the
/// scenario allows a single attempt.
async fn setup(app: &Router, scenario: &Scenario) {
    let (kind, abandon) = (scenario.kind.as_str(), scenario.abandon);
    let cooperative = abandon || scenario.steps.iter().any(|step| step["op"] == "cancel_run_cooperatively");
    start(app, "formal-lease").await;
    if kind == "activity" {
        if cooperative {
            // An abandon policy and a delivered cancellation need a cooperative worker.
            let (status, body) = request_protocol(app, "POST", "/api/worker/register",
                json!({"worker_id":"setup","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
                    "supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), PROTOCOL).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        } else {
            register(app, "setup", json!(["echo"]), json!([])).await;
        }
        let task = if cooperative {
            // The claim itself must come from the cooperative worker on protocol 1.20.
            let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id":"setup","task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["task"].clone()
        } else {
            poll(app, "setup", "workflow").await
        };
        let mut command = json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))});
        if !scenario.single_attempt {
            command["retry_policy"] = json!({"max_attempts":10,"backoff_seconds":[0]});
        }
        if abandon {
            command["cancellation_policy"] = json!("abandon");
            command["start_to_close_timeout"] = json!(300);
            command["schedule_to_close_timeout"] = json!(600);
        }
        let (status, body) = if cooperative {
            request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
                completion(&task, json!([command])), PROTOCOL).await
        } else {
            finish_task(app, &task, json!([command])).await
        };
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn the_server_follows_the_lease_model_in_every_scenario() {
    let vectors: Vectors = serde_json::from_str(include_str!("../../formal/vectors/lease-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-lease/v1");
    assert!(!vectors.scenarios.is_empty());
    for scenario in &vectors.scenarios {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        setup(&app, scenario).await;
        let admission = scenario.steps.iter().any(|step| step["admission"] == true);
        let mut replay = Replay {
            app,
            database: &database,
            scenario,
            admission,
            tokens: HashMap::new(),
            registrations: HashMap::new(),
            deliveries: HashMap::new(),
            polls: 0,
        };
        replay.run().await;
        drop(replay);
        runtime.close().await;
        database.remove().await;
    }
}
