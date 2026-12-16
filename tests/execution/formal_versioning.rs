//! Server #1840: replays the Lean model's staged-patch scenarios
//! (`formal/vectors/versioning-v1.json`). The model proves that a change is
//! activated only while every live worker declares it, that a run records the
//! new code path only when the change was active at the claim and is active
//! and ready at the write, and that a run's task is delivered only to a worker
//! that can replay every staged change the run recorded. Each scenario holds
//! the Server to the model's outcome at every step.
use super::*;

const QUEUE: &str = "formal-versioning";
const WORKFLOW: &str = "formal-versioning-run";
const PROTOCOL: &str = "1.24";
const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";

#[derive(serde::Deserialize)]
struct Vectors {
    fixture_schema: String,
    scenarios: Vec<Scenario>,
}

#[derive(serde::Deserialize)]
struct Scenario {
    id: String,
    steps: Vec<Value>,
}

struct Replay<'a> {
    app: Router,
    database: &'a TestDatabase,
    scenario: &'a Scenario,
    /// The last workflow task the Server delivered.
    task: Option<Value>,
}

fn text<'a>(step: &'a Value, field: &str) -> &'a str {
    step[field].as_str().unwrap()
}

impl Replay<'_> {
    async fn register(&self, step: &Value) -> &'static str {
        let body = json!({"worker_id":text(step, "worker"),"task_queue":QUEUE,"runtime":"python",
            "supported_workflow_types":["echo"],"supported_activity_types":[],
            "capability_manifest":{
                "local_activities":{"supported":false,"minimum_protocol_version":"1.18"},
                "worker_sessions":{"supported":false,"minimum_protocol_version":"1.18"},
                "sticky_execution":{"supported":false,"minimum_protocol_version":"1.18"},
                "workflow_task_turns":{"supported":true,"minimum_protocol_version":"1.24"},
                "staged_workflow_patches":{"supported":true,"minimum_protocol_version":"1.24"},
            },
            "supported_patch_ids":step["patch_ids"]});
        let (status, answer) = request_protocol(&self.app, "POST", "/api/worker/register", body, "1.20").await;
        assert!(status.is_success(), "scenario {}: {step}: {status} {answer}", self.scenario.id);
        "ok"
    }

    async fn retire(&self, step: &Value) -> &'static str {
        self.database.execute(sqlx::AssertSqlSafe(format!(
            "UPDATE workflow_worker_registrations SET last_heartbeat_at={LONG_AGO} WHERE worker_id='{}'",
            text(step, "worker")))).await;
        "ok"
    }

    async fn rollout(&self, step: &Value) -> &'static str {
        let path = match text(step, "op") {
            "stage" => format!("/api/task-queues/{QUEUE}/staged-workflow-patches"),
            _ => format!("/api/task-queues/{QUEUE}/staged-workflow-patches/activate"),
        };
        let (status, answer) = request(&self.app, "POST", &path, json!({"change_id":text(step, "change_id")})).await;
        match (status, answer["outcome"].as_str(), answer["reason"].as_str()) {
            (StatusCode::OK, Some("staged" | "activated"), _) => "ok",
            (StatusCode::OK, Some("already_staged"), _) => "already_staged",
            (StatusCode::OK, Some("already_active"), _) => "already_active",
            (StatusCode::NOT_FOUND, _, Some("staged_workflow_patch_not_found")) => "not_staged",
            (StatusCode::CONFLICT, _, Some("staged_workflow_patch_unready")) => "unready",
            _ => panic!("scenario {}: {step}: {status} {answer}", self.scenario.id),
        }
    }

    async fn poll(&mut self, step: &Value) -> &'static str {
        let (status, answer) = request_protocol(&self.app, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":text(step, "worker"),"task_queue":QUEUE,"timeout_seconds":0}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "scenario {}: {answer}", self.scenario.id);
        if answer["task"].is_object() {
            self.task = Some(answer["task"].clone());
            "delivered"
        } else {
            "none"
        }
    }

    /// Completes the last delivered task as `worker`, and on success signals
    /// the run so that it has a next task.
    async fn complete(&self, step: &Value) -> &'static str {
        let task = self.task.as_ref().expect("a delivered task");
        let mut commands = Vec::new();
        if text(step, "op") == "record" {
            commands.push(json!({"type":"record_version_marker","change_id":text(step, "change_id"),
                "version":step["version"],"min_supported":-1,"max_supported":1}));
        }
        commands.push(json!({"type":"open_signal_wait","signal_name":"finish"}));
        let mut body = completion(task, json!(commands));
        body["lease_owner"] = json!(text(step, "worker"));
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let (status, answer) = request_protocol(&self.app, "POST", &path, body, PROTOCOL).await;
        let class = match (status, answer["reason"].as_str()) {
            (StatusCode::OK, _) if answer["recorded"] != false => "ok",
            (StatusCode::CONFLICT, Some("staged_workflow_patch_already_recorded")) => "already_recorded",
            (StatusCode::CONFLICT, Some("staged_workflow_patch_unready")) => "unready",
            (StatusCode::CONFLICT, Some("staged_workflow_patch_marker_mismatch")) => "marker_mismatch",
            (StatusCode::CONFLICT, Some("lease_owner_mismatch" | "task_not_leased")) => "not_holder",
            _ => panic!("scenario {}: {step}: {status} {answer}", self.scenario.id),
        };
        if class == "ok" {
            let (status, answer) = request(&self.app, "POST", &format!("/api/workflows/{WORKFLOW}/signal/finish"),
                json!({"input":envelope(Payload::Array(vec![]))})).await;
            assert!(status.is_success(), "scenario {}: wake: {answer}", self.scenario.id);
        }
        class
    }

    async fn run(&mut self) {
        for (index, step) in self.scenario.steps.iter().enumerate() {
            let actual = match text(step, "op") {
                "register" => self.register(step).await,
                "retire" => self.retire(step).await,
                "stage" | "activate" => self.rollout(step).await,
                "poll" => self.poll(step).await,
                "record" | "finish" => self.complete(step).await,
                other => panic!("unknown operation {other}"),
            };
            // The Server answers an empty poll the same way whether the run's
            // task is held or withheld from a worker that cannot replay it.
            let expected = match text(step, "expect") {
                "no_task" | "not_replayable" => "none",
                "unstaged_marker" => "ok",
                other => other,
            };
            assert_eq!(actual, expected, "scenario {} step {index} {step}", self.scenario.id);
        }
    }
}

#[tokio::test]
async fn the_server_follows_the_staged_patch_model_in_every_scenario() {
    let vectors: Vectors = serde_json::from_str(include_str!("../../formal/vectors/versioning-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-versioning/v1");
    assert!(!vectors.scenarios.is_empty());
    for scenario in &vectors.scenarios {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap().with_workflow_turn_negotiation();
        let app = router(runtime.clone());
        let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":WORKFLOW,
            "workflow_type":"echo","task_queue":QUEUE,"input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let mut replay = Replay { app, database: &database, scenario, task: None };
        replay.run().await;
        drop(replay);
        runtime.close().await;
        database.remove().await;
    }
}
