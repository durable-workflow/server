//! Server #1840: replays the Lean model's keyed-command scenarios
//! (`formal/vectors/receipts-v1.json`) over the control-plane API. The model
//! proves that a key admits at most one command, that a retry with the same
//! intent returns that command and writes nothing, after the run closes or
//! continues as new too, and that another intent under the key is a
//! conflict. Each scenario holds the Server to the model's outcome at every
//! step, and to the model's command identities: a retained or conflicting
//! answer names the command the model says it does.
use super::*;
use std::collections::HashMap;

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

const WORKFLOW: &str = "formal-receipts";

struct Replay<'a> {
    app: Router,
    scenario: &'a Scenario,
    /// The instance's runs, first to current.
    runs: Vec<String>,
    /// The Server's command id for each model command.
    commands: HashMap<u64, String>,
}

impl Replay<'_> {
    fn fail(&self, index: usize, step: &Value, detail: String) -> ! {
        panic!("scenario {} step {index} {step}: {detail}", self.scenario.id)
    }

    /// The run's next workflow task, completed with `command`. A signal
    /// accepted while the task was leased gives the run another task, so
    /// this repeats until the run has moved on.
    async fn finish(&mut self, command: Value) {
        register(&self.app, "receipts-worker", json!(["echo"]), json!([])).await;
        let run = self.runs.last().unwrap().clone();
        for _ in 0..8 {
            let task = poll(&self.app, "receipts-worker", "workflow").await;
            assert!(task.is_object(), "scenario {}: no workflow task for {run}", self.scenario.id);
            let (status, body) = finish_task(&self.app, &task, json!([command.clone()])).await;
            assert_eq!(status, StatusCode::OK, "scenario {}: {body}", self.scenario.id);
            let (_, described) = request(&self.app, "GET", &format!("/api/workflows/{WORKFLOW}"), Value::Null).await;
            if described["run_id"] != run.as_str() || described["status"] != "running" {
                if described["run_id"] != run.as_str() {
                    self.runs.push(described["run_id"].as_str().unwrap().to_owned());
                }
                return;
            }
        }
        panic!("scenario {}: run {run} did not move on", self.scenario.id);
    }

    async fn signal(&self, step: &Value) -> (StatusCode, Value) {
        let arguments = step["arguments"].as_array().unwrap().iter().map(|value| Payload::Long(value.as_i64().unwrap())).collect();
        let mut body = json!({"input":envelope(Payload::Array(arguments))});
        if let Some(key) = step["key"].as_str() {
            body["request_id"] = json!(key);
        }
        let name = step["name"].as_str().unwrap();
        let path = match step["target_run"].as_u64() {
            Some(run) => format!("/api/workflows/{WORKFLOW}/runs/{}/signal/{name}", self.runs[run as usize]),
            None => format!("/api/workflows/{WORKFLOW}/signal/{name}"),
        };
        request(&self.app, "POST", &path, body).await
    }

    /// The answer's class and the command it names.
    fn classify(status: StatusCode, answer: &Value) -> (&'static str, Option<String>) {
        // A conflict names the command its key holds as `retained_command_id`.
        let command = answer["command_id"].as_str().or(answer["retained_command_id"].as_str()).map(str::to_owned);
        if status.is_success() && answer["retained"] == true {
            ("retained", command)
        } else if status.is_success() && answer["outcome"] == "signal_received" {
            ("accepted", command)
        } else if status == StatusCode::CONFLICT && answer["reason"] == "request_id_conflict" {
            ("conflict", command)
        } else if status == StatusCode::CONFLICT && answer["reason"] == "historical_run_command_rejected" {
            ("historical_run", None)
        } else if answer["outcome"] == "rejected_not_active" {
            ("rejected", command)
        } else {
            ("unexpected", None)
        }
    }

    async fn run(&mut self) {
        for (index, step) in self.scenario.steps.iter().enumerate() {
            let expected = step["expect"].as_str().unwrap();
            match step["op"].as_str().unwrap() {
                "close" => {
                    self.finish(json!({"type":"complete_workflow","result":envelope(Payload::Null)})).await;
                    assert_eq!(expected, "done");
                }
                "continue_as_new" => {
                    let before = self.runs.len();
                    self.finish(json!({"type":"continue_as_new"})).await;
                    assert_eq!(self.runs.len(), before + 1, "scenario {}: no new run", self.scenario.id);
                    assert_eq!(expected, "done");
                }
                "signal" => {
                    let (status, answer) = self.signal(step).await;
                    let (class, command) = Self::classify(status, &answer);
                    if class != expected {
                        self.fail(index, step, format!("the Server answered {class} ({status}): {answer}"));
                    }
                    if let Some(model) = step["command"].as_u64() {
                        let Some(command) = command else {
                            self.fail(index, step, format!("no command_id: {answer}"));
                        };
                        match self.commands.get(&model) {
                            Some(known) if *known != command => {
                                self.fail(index, step, format!("named {command}, the model's command {model} is {known}"));
                            }
                            Some(_) => {}
                            None if matches!(class, "accepted" | "rejected") => {
                                if self.commands.values().any(|known| *known == command) {
                                    self.fail(index, step, format!("a new command reused {command}"));
                                }
                                self.commands.insert(model, command);
                            }
                            None => self.fail(index, step, format!("names an unknown command {command}")),
                        }
                    }
                }
                other => self.fail(index, step, format!("unknown operation {other}")),
            }
        }
    }
}

#[tokio::test]
async fn the_server_follows_the_receipt_model_in_every_scenario() {
    let vectors: Vectors = serde_json::from_str(include_str!("../../formal/vectors/receipts-v1.json")).unwrap();
    assert_eq!(vectors.fixture_schema, "durable-workflow.formal-receipts/v1");
    assert!(!vectors.scenarios.is_empty());
    for scenario in &vectors.scenarios {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let started = start(&app, WORKFLOW).await;
        let mut replay = Replay {
            app,
            scenario,
            runs: vec![started["run_id"].as_str().unwrap().to_owned()],
            commands: HashMap::new(),
        };
        replay.run().await;
        drop(replay);
        runtime.close().await;
        database.remove().await;
    }
}
