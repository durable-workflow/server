//! Server #2037: an imported run that waits, or has waited, on a condition
//! goes on here. A PHP worker gets its history without the condition hashes
//! that Workflow recorded; the stored history and the export keep them. The
//! bundles are unmodified exports of Workflow 2.52.0. Each test runs on the
//! selected execution backend.
use super::workflow_import_open_runs::{accept, approve, complete, finish_after_updates, moved_to_now, next, pay, refuses, run_activity};
use super::*;

const HASH: &str = "condition_definition_fingerprint";

macro_rules! exports {
    ($($name:literal),+ $(,)?) => {
        fn export(name: &str) -> Value {
            moved_to_now(match name {
                $($name => include_str!(concat!("../Fixtures/Execution/embedded-2.52.0/", $name, ".json")),)+
                _ => panic!("no export named {name}"),
            })
        }
    };
}
exports!("condition", "condition-after-activity", "condition-at-once", "condition-due", "condition-keys-released",
    "condition-then-signal", "condition-timed-out", "condition-timeout", "parallel-conditions", "validated-update");

struct Lab {
    database: TestDatabase,
    runtime: Runtime,
    app: Router,
    document: Value,
    name: String,
    token: Value,
}

impl Lab {
    async fn import(name: &str) -> Self {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let document = export(name);
        accept(&app, name, &document).await;
        let mut lab = Self { database, runtime, app, document, name: name.into(), token: Value::Null };
        lab.token = lab.worker("worker", "php").await;
        lab
    }

    async fn worker(&self, id: &str, runtime: &str) -> Value {
        let kind = self.document["workflow"]["workflow_type"].as_str().unwrap();
        let handler = |name: &str| json!({"name":name,"parameters":[]});
        let contract = json!({"signals":["approve"],"queries":["isReleased"],"query_contracts":[handler("isReleased")],
            "updates":["release"],"update_contracts":[handler("release")],"update_validators":[]});
        let body = json!({"worker_id":id,"task_queue":"orders","runtime":runtime,"supported_workflow_types":[kind],
            "supported_activity_types":["orders.reserve-inventory","orders.capture-payment"],
            "workflow_command_contracts":{kind:contract},
            "capabilities":["activity_delivery_release_v1","query_tasks","workflow_updates","update_validation_tasks","condition_wait_resolution_clock"]});
        let (status, reply) = request_protocol(&self.app, "POST", "/api/worker/register", body, "1.20").await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        reply["registration_token"].clone()
    }

    async fn close(self) {
        drop(self.app);
        self.runtime.close().await;
        self.database.remove().await;
    }

    async fn update(&self) {
        // One export's handler takes the name of the caller.
        let by = if self.name == "validated-update" { vec![Payload::String("ada".into())] } else { vec![] };
        let (status, reply) = request(&self.app, "POST", &format!("/api/workflows/{}/update/release", self.name),
            json!({"input":envelope(Payload::Array(by)),"wait_for":"accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    }

    async fn task(&self) -> Value {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let task = next(&self.app, "workflow", &self.token).await;
            if !task.is_null() {
                return task;
            }
            assert!(tokio::time::Instant::now() < deadline, "{} has no workflow task", self.name);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    async fn answer(&self, task: &Value, commands: Value) {
        let (status, reply) = finish_task(&self.app, task, commands).await;
        assert_eq!(status, StatusCode::OK, "{}: {reply}", self.name);
    }

    /// Completes the update that woke the run.
    async fn apply_update(&self) {
        let task = self.task().await;
        hashes(&task["history_events"], 0);
        self.answer(&task, json!([{"type":"complete_update","update_id":task["workflow_update_id"],
            "result":envelope(Payload::Boolean(true))}])).await;
    }

    async fn stored(&self) -> Value {
        run_history(&self.app, &self.document["workflow"]["instance_id"], &self.document["workflow"]["run_id"]).await
    }

    async fn describe(&self) -> Value {
        let (status, run) = request(&self.app, "GET", &format!("/api/workflows/{}", self.name), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{run}");
        run
    }
}

/// The number of events that carry a hash Workflow recorded.
fn hashes(events: &Value, expected: usize) {
    let found = events.as_array().unwrap().iter()
        .filter(|event| event["payload"][HASH].as_str().is_some_and(|hash| hash.starts_with("sha256:"))).count();
    assert_eq!(found, expected, "{events}");
}

fn exported(document: &Value) -> usize {
    document["history_events"].as_array().unwrap().iter().filter(|event| event["payload"][HASH].is_string()).count()
}

#[tokio::test]
async fn an_imported_condition_wait_goes_on_after_an_update() {
    for name in ["condition", "condition-timeout", "validated-update", "condition-keys-released", "condition-after-activity"] {
        let lab = Lab::import(name).await;
        lab.update().await;
        lab.apply_update().await;
        // The update's own task leaves the wait open; the next one, when
        // there is one, evaluates the condition again.
        let task = lab.task().await;
        hashes(&task["history_events"], 0);
        lab.answer(&task, pay()).await;
        let activity = next(&lab.app, "activity", &lab.token).await;
        run_activity(&lab.app, name, &activity, &lab.token).await;
        let task = lab.task().await;
        lab.answer(&task, complete()).await;
        assert_eq!(lab.describe().await["status"], "completed");
        lab.close().await;
    }
}

#[tokio::test]
async fn an_imported_condition_wait_times_out_when_it_was_due() {
    // Its 45 seconds began in the source application, 46 seconds ago.
    let lab = Lab::import("condition-due").await;
    let task = lab.task().await;
    hashes(&task["history_events"], 0);
    let events = task["history_events"].as_array().unwrap();
    let ended = events.last().unwrap();
    assert_eq!([&ended["event_type"], &ended["payload"]["timer_kind"], &ended["payload"]["condition_key"]],
        [&json!("TimerFired"), &json!("condition_timeout"), &json!("a")], "{ended}");
    lab.answer(&task, complete()).await;
    assert_eq!(lab.describe().await["status"], "completed");
    lab.close().await;
}

#[tokio::test]
async fn an_imported_run_that_had_waited_on_a_condition_goes_on() {
    let lab = Lab::import("condition-then-signal").await;
    approve(&lab.app, "condition-then-signal").await;
    let task = lab.task().await;
    hashes(&task["history_events"], 0);
    lab.answer(&task, complete()).await;
    assert_eq!(lab.describe().await["status"], "completed");
    lab.close().await;
}

/// What ends the wait arrives while the update's own task waits for a worker.
#[tokio::test]
async fn an_update_waiting_for_a_worker_does_not_hold_an_imported_run() {
    for name in ["condition-then-signal", "condition-due"] {
        let lab = Lab::import(name).await;
        lab.update().await;
        if name == "condition-then-signal" {
            approve(&lab.app, name).await;
        }
        finish_after_updates(&lab.app, name, &lab.token).await;
        assert_eq!(lab.describe().await["status"], "completed", "{name}");
        lab.close().await;
    }
}

#[tokio::test]
async fn only_a_php_workers_copy_leaves_the_hash_out() {
    let lab = Lab::import("condition").await;
    let expected = exported(&lab.document);
    assert!(expected > 0);
    assert_eq!(lab.describe().await["relaxed_replay_checks"], json!([HASH]));
    hashes(&lab.stored().await, expected);
    let export = |lab: &Lab| {
        let run = lab.document["workflow"]["run_id"].as_str().unwrap().to_owned();
        let app = lab.app.clone();
        async move {
            let (status, bundle) = request(&app, "GET", &format!("/api/workflows/condition/runs/{run}/history/export"), Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{bundle}");
            bundle["history_events"].clone()
        }
    };
    hashes(&export(&lab).await, expected);

    // The poll, and the history pages of the same task.
    lab.update().await;
    let task = lab.task().await;
    hashes(&task["history_events"], 0);
    let page = |task: Value, owner: Value| {
        let app = lab.app.clone();
        async move {
            let (status, page) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/history", task["task_id"].as_str().unwrap()),
                json!({"lease_owner":owner,"workflow_task_attempt":task["workflow_task_attempt"],"next_history_page_token":"MA=="}), "1.20").await;
            assert_eq!(status, StatusCode::OK, "{page}");
            page["history_events"].clone()
        }
    };
    hashes(&page(task.clone(), task["lease_owner"].clone()).await, 0);
    lab.answer(&task, json!([{"type":"complete_update","update_id":task["workflow_update_id"],
        "result":envelope(Payload::Boolean(true))}])).await;

    // A query.
    let app = lab.app.clone();
    let query = tokio::spawn(async move {
        request(&app, "POST", "/api/workflows/condition/query/isReleased", json!({"input":envelope(Payload::Array(vec![]))})).await
    });
    let (status, reply) = request_protocol(&lab.app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id":"worker","task_queue":"orders","timeout_seconds":5}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    hashes(&reply["task"]["history_events"], 0);
    query.abort();

    // Nothing stored has changed, and an own wait keeps its hash.
    let after = lab.stored().await;
    let first = after.as_array().unwrap().iter().find(|event| event["event_type"] == "ConditionWaitOpened").unwrap();
    assert!(first["payload"][HASH].is_string(), "{first}");
    let task = lab.task().await;
    lab.answer(&task, json!([{"type":"open_condition_wait","condition_key":"own","condition_wait_occurrence_id":"php:condition-wait:1",
        HASH:"dwphp2:sha256:own"}])).await;
    lab.update().await;
    let task = lab.task().await;
    let own: Vec<_> = task["history_events"].as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "ConditionWaitOpened").map(|event| event["payload"][HASH].clone()).collect();
    assert_eq!(own, [Value::Null, json!("dwphp2:sha256:own")], "{task}");
    lab.close().await;
}

#[tokio::test]
async fn a_worker_in_another_language_gets_the_hash() {
    let mut lab = Lab::import("condition").await;
    let (status, reply) = request(&lab.app, "DELETE", "/api/workers/worker", Value::Null).await;
    assert!(status.is_success(), "{reply}");
    lab.token = lab.worker("worker", "python").await;
    lab.update().await;
    let task = lab.task().await;
    hashes(&task["history_events"], exported(&lab.document));
    lab.close().await;
}

#[tokio::test]
async fn a_run_started_here_has_no_relaxed_checks() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let imported = export("condition-then-signal");
    accept(&app, "condition-then-signal", &imported).await;
    register(&app, "native", json!(["echo"]), json!([])).await;
    start(&app, "native-run").await;
    let (_, run) = request(&app, "GET", "/api/workflows/native-run", Value::Null).await;
    assert!(run.get("relaxed_replay_checks").is_none(), "{run}");
    let (_, run) = request(&app, "GET", "/api/workflows/condition-then-signal", Value::Null).await;
    assert_eq!(run["relaxed_replay_checks"], json!([HASH]), "{run}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn condition_waits_a_worker_cannot_replay_are_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    refuses(&app, &export("condition-at-once"), "open_run.condition_repeated", "two condition waits in a row").await;
    refuses(&app, &export("parallel-conditions"), "open_run.group_member", "a group with members other than").await;
    // The first of these timed out, which ends it: a new wait is a new call.
    accept(&app, "condition-timed-out", &export("condition-timed-out")).await;
    drop(app);
    runtime.close().await;
    database.remove().await;
}
