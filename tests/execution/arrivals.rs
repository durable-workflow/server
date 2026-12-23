//! Server #2166: a workflow task holds everything that arrived before it was
//! handed out, in the order in which it arrived. The worker below knows only
//! the history of its claim.
use super::*;

const PROTOCOL: &str = "1.20";

/// Without `updates` the worker names no signals either: every signal is
/// accepted, and only an open wait takes it.
async fn worker(app: &Router, name: &str, updates: Value) {
    let update_contracts: Vec<_> = updates.as_array().unwrap().iter().map(|name| json!({"name": name, "parameters": []})).collect();
    let contracts = if updates == json!([]) { json!({}) } else {
        json!({"echo": {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}],
            "updates": updates, "update_contracts": update_contracts, "update_validators": []}})
    };
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": name, "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "workflow_updates"], "workflow_command_contracts": contracts}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

struct Lab {
    database: TestDatabase,
    runtime: Runtime,
    app: Router,
    run: Value,
}

impl Lab {
    /// A run whose first task has recorded `commands`.
    async fn new(commands: Value) -> Lab {
        Lab::with(json!(["set", "refuse", "throw"]), commands).await
    }

    async fn with(updates: Value, commands: Value) -> Lab {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        worker(&app, "w", updates).await;
        let run = start(&app, "arrivals").await;
        let lab = Lab { database, runtime, app, run };
        let first = lab.claim("w").await;
        lab.completes(&first, commands).await;
        lab
    }

    async fn poll(&self, worker: &str, kind: &str) -> Value {
        let (status, body) = request_protocol(&self.app, "POST", &format!("/api/worker/{kind}-tasks/poll"),
            json!({"worker_id": worker, "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["task"].clone()
    }

    async fn claim(&self, worker: &str) -> Value {
        let task = self.poll(worker, "workflow").await;
        assert!(task.is_object(), "no workflow task: {}", self.history().await);
        task
    }

    async fn call(&self, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
        let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        request_protocol(&self.app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
    }

    async fn completes(&self, task: &Value, commands: Value) -> Value {
        let (status, body) = self.call(task, "complete", json!({"commands": commands})).await;
        assert_eq!(status, StatusCode::OK, "{commands}: {body}");
        body
    }

    async fn waits(&self, task: &Value) -> (StatusCode, Value) {
        self.call(task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await
    }

    async fn signal(&self, name: &str) {
        let (status, body) = request(&self.app, "POST", &format!("/api/workflows/arrivals/signal/{name}"),
            json!({"input": envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    async fn update(&self, name: &str) -> Value {
        let (status, body) = request(&self.app, "POST", &format!("/api/workflows/arrivals/update/{name}"),
            json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        body["update_id"].clone()
    }

    async fn answer(&self, update: &Value) -> Value {
        request(&self.app, "GET", &format!("/api/workflows/arrivals/updates/{}", update.as_str().unwrap()), json!({})).await.1
    }

    async fn history(&self) -> Value {
        run_history(&self.app, &self.run["workflow_id"], &self.run["run_id"]).await
    }

    async fn open_tasks(&self) -> i64 {
        super::task_retry::rows(&self.database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow' AND status IN ('ready','leased')").await
    }

    async fn close(self) {
        self.runtime.close().await;
        self.database.remove().await;
    }
}

fn condition(limit: Option<i64>) -> Value {
    let mut wait = json!({"type": "open_condition_wait", "condition_key": "paid"});
    if let Some(limit) = limit {
        wait["timeout_seconds"] = json!(limit);
    }
    json!([wait])
}

fn activity() -> Value {
    json!([{"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![]))}])
}

fn answered(update: &Value) -> Value {
    json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::String("done".into()))})
}

fn completes_run() -> Value {
    json!({"type": "complete_workflow", "result": envelope(Payload::Null)})
}

/// What a step, a signal or an update left in the history, in its order.
fn seen(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().filter_map(|event| {
        let payload = &event["payload"];
        Some(match event["event_type"].as_str().unwrap() {
            "SignalApplied" => format!("signal {}", payload["signal_name"].as_str().unwrap()),
            "UpdateApplied" => format!("update {}", payload["update_name"].as_str().unwrap()),
            kind @ ("ActivityCompleted" | "TimerFired" | "ChildRunCompleted" | "UpdateCompleted" | "ConditionWaitSatisfied") => kind.to_owned(),
            _ => return None,
        })
    }).collect()
}

// The order from the issue: a step ends, and the customer cancels before a
// worker is free. One task has to show both.
#[tokio::test]
async fn one_task_holds_everything_that_arrived_before_it() {
    let lab = Lab::new(activity()).await;
    lab.signal("go").await;
    let step = lab.poll("w", "activity").await;
    redrive::complete_activity(&lab.app, &step).await;
    let first = lab.update("set").await;
    lab.signal("go").await;
    let second = lab.update("set").await;
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["ActivityCompleted", "signal go", "update set", "signal go", "update set"], "{task}");
    // The history says it all; the task names none of them.
    for field in ["workflow_signal_id", "workflow_update_id", "signal_name", "signal_wait_id", "signal_arguments", "resume_source_id"] {
        assert!(task[field].is_null(), "{field}: {task}");
    }
    // Each names the workflow's next step, and the signal's arguments stay where they were recorded.
    for event in task["history_events"].as_array().unwrap() {
        match event["event_type"].as_str().unwrap() {
            "UpdateApplied" => assert_eq!(event["payload"]["sequence"], 2, "{event}"),
            "SignalApplied" => assert!(event["payload"].get("value").is_none(), "{event}"),
            _ => {}
        }
    }
    let done = lab.completes(&task, json!([answered(&first), answered(&second), completes_run()])).await;
    assert_eq!(done["run_status"], "completed", "{done}");
    assert!(lab.poll("w", "workflow").await.is_null());
    lab.close().await;
}

// The same after a timer and after a child workflow.
#[tokio::test]
async fn a_timer_or_a_child_and_what_came_after_it_share_a_task() {
    let timer = json!([{"type": "start_timer", "delay_seconds": 0}]);
    let child = json!([{"type": "start_child_workflow", "workflow_type": "echo", "arguments": envelope(Payload::Array(vec![]))}]);
    for (step, ended) in [(timer, "TimerFired"), (child, "ChildRunCompleted")] {
        let lab = Lab::new(step).await;
        if ended == "ChildRunCompleted" {
            let child = lab.claim("w").await;
            assert_ne!(child["run_id"], lab.run["run_id"], "{child}");
            lab.completes(&child, json!([completes_run()])).await;
        }
        lab.signal("go").await;
        let update = lab.update("set").await;
        let task = lab.claim("w").await;
        assert_eq!(seen(&task["history_events"]), [ended, "signal go", "update set"], "{task}");
        lab.completes(&task, json!([answered(&update), completes_run()])).await;
        assert_eq!(lab.open_tasks().await, 0);
        lab.close().await;
    }
}

#[tokio::test]
async fn each_caller_gets_its_own_answer_and_the_workflow_goes_on() {
    let lab = Lab::new(condition(None)).await;
    let refused = lab.update("refuse").await;
    let set = lab.update("set").await;
    lab.signal("go").await;
    let thrown = lab.update("throw").await;
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["update refuse", "update set", "signal go", "update throw"]);
    // A completion that forgets one isn't recorded, and the task stays with its worker.
    for commands in [json!([answered(&set)]), json!([answered(&set), completes_run()]), activity()] {
        let (status, body) = lab.call(&task, "complete", json!({"commands": commands})).await;
        assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("update_not_answered")), "{body}");
    }
    let (status, body) = lab.waits(&task).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("update_not_answered")), "{body}");
    let (status, body) = lab.call(&task, "complete", json!({"commands": [answered(&set), answered(&set)]})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("invalid_commands")), "{body}");
    let failed = |update: &Value, message: &str| json!({"type": "fail_update", "update_id": update, "message": message});
    lab.completes(&task, json!([failed(&refused, "not today"), answered(&set), failed(&thrown, "boom"),
        {"type": "resolve_condition_wait", "sequence": 1}, activity()[0]])).await;
    for (update, status, message) in [(&refused, "failed", "not today"), (&set, "completed", ""), (&thrown, "failed", "boom")] {
        let answer = lab.answer(update).await;
        assert_eq!(answer["update_status"], status, "{answer}");
        assert!(answer.to_string().contains(message), "{answer}");
    }
    let step = lab.poll("w", "activity").await;
    assert!(step.is_object(), "the workflow goes on: {}", lab.history().await);
    lab.close().await;
}

// The activity runs for a long time. No workflow task is open, so the update
// gets its own at once.
#[tokio::test]
async fn an_update_doesnt_wait_for_a_long_step() {
    let lab = Lab::new(activity()).await;
    let step = lab.poll("w", "activity").await;
    let update = lab.update("set").await;
    let task = lab.claim("w").await;
    lab.completes(&task, json!([answered(&update)])).await;
    assert_eq!(lab.answer(&update).await["update_status"], "completed");
    redrive::complete_activity(&lab.app, &step).await;
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["update set", "UpdateCompleted", "ActivityCompleted"]);
    lab.completes(&task, json!([completes_run()])).await;
    lab.close().await;
}

#[tokio::test]
async fn a_worker_that_dies_in_the_middle_applies_nothing_twice_and_loses_no_answer() {
    let lab = Lab::new(condition(None)).await;
    lab.signal("go").await;
    let update = lab.update("set").await;
    let lost = lab.claim("w").await;
    // While the task was with the dead worker, another signal arrived.
    lab.signal("go").await;
    worker(&lab.app, "next", json!(["set", "refuse", "throw"])).await;
    worker(&lab.app, "without", json!([])).await;
    lab.database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE status='leased'").await;
    assert!(lab.poll("without", "workflow").await.is_null(), "only a worker with the handler can answer");
    let task = lab.claim("next").await;
    assert_eq!((&task["task_id"], &task["workflow_task_attempt"]), (&lost["task_id"], &json!(2)));
    assert_eq!(seen(&task["history_events"]), ["signal go", "update set", "signal go"]);
    let (status, late) = lab.call(&lost, "complete", json!({"commands": [answered(&update)]})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{late}");
    assert_eq!(lab.answer(&update).await["update_status"], "accepted");
    lab.completes(&task, json!([answered(&update), completes_run()])).await;
    assert_eq!(lab.answer(&update).await["update_status"], "completed");
    assert_eq!(seen(&lab.history().await), ["signal go", "update set", "signal go", "UpdateCompleted"]);
    lab.close().await;
}

// A worker reports that the workflow code failed. The task is tried again
// with what it has applied.
#[tokio::test]
async fn a_failed_task_is_tried_again_with_what_it_applied() {
    let lab = Lab::new(condition(None)).await;
    let update = lab.update("set").await;
    let task = lab.claim("w").await;
    let (status, body) = lab.call(&task, "fail", json!({"failure": {"message": "a bug"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    lab.database.execute("UPDATE workflow_tasks SET available_at='2000-01-01 00:00:00' WHERE status='ready'").await;
    let again = lab.claim("w").await;
    assert_eq!((&again["task_id"], seen(&again["history_events"])), (&task["task_id"], vec!["update set".to_owned()]));
    lab.completes(&again, json!([answered(&update), completes_run()])).await;
    lab.close().await;
}

// Server #2109: what arrived after the limit can't end the wait while an
// earlier message still can.
#[tokio::test]
async fn a_message_after_the_time_limit_waits_for_the_next_task() {
    for early_is_enough in [true, false] {
        let lab = Lab::new(condition(Some(3600))).await;
        lab.signal("go").await;
        let limit = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        lab.database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_run_timers SET fire_at='{limit}' WHERE status='pending'"))).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let late = lab.update("set").await;
        let task = lab.claim("w").await;
        assert_eq!(seen(&task["history_events"]), ["signal go"], "{early_is_enough}");
        // The time limit isn't decided while the worker has the task.
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert_eq!(seen(&lab.history().await), ["signal go"]);
        let end = if early_is_enough {
            lab.completes(&task, json!([{"type": "resolve_condition_wait", "sequence": 1}, activity()[0]])).await;
            "ConditionWaitSatisfied"
        } else {
            let (status, body) = lab.waits(&task).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            "TimerFired"
        };
        let task = lab.claim("w").await;
        assert_eq!(seen(&task["history_events"]), ["signal go", end, "update set"]);
        lab.completes(&task, json!([answered(&late), completes_run()])).await;
        lab.close().await;
    }
}

// A worker without the handler still runs the workflow. The update and what
// came after it wait for one that has it.
#[tokio::test]
async fn an_update_waits_for_a_worker_that_has_its_handler() {
    let lab = Lab::new(activity()).await;
    worker(&lab.app, "without", json!([])).await;
    let step = lab.poll("w", "activity").await;
    lab.signal("go").await;
    let update = lab.update("set").await;
    lab.signal("go").await;
    redrive::complete_activity(&lab.app, &step).await;
    let task = lab.claim("without").await;
    assert_eq!(seen(&task["history_events"]), ["ActivityCompleted", "signal go"]);
    lab.completes(&task, condition(None)).await;
    // Neither can it loop on what it can't apply.
    while let task @ Value::Object(_) = lab.poll("without", "workflow").await {
        assert_eq!(seen(&task["history_events"]), ["ActivityCompleted", "signal go"]);
        assert_eq!(lab.waits(&task).await.0, StatusCode::OK);
    }
    assert_eq!(lab.open_tasks().await, 1);
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["ActivityCompleted", "signal go", "update set", "signal go"]);
    lab.completes(&task, json!([answered(&update), completes_run()])).await;
    lab.close().await;
}

// A signal that nothing takes waits for a wait of its name, however many
// tasks run before.
#[tokio::test]
async fn a_signal_that_nothing_takes_stays_until_its_wait_opens() {
    let lab = Lab::with(json!([]), activity()).await;
    lab.signal("approve").await;
    assert_eq!(lab.open_tasks().await, 0);
    let step = lab.poll("w", "activity").await;
    redrive::complete_activity(&lab.app, &step).await;
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["ActivityCompleted"]);
    lab.completes(&task, json!([{"type": "open_signal_wait", "signal_name": "approve"}])).await;
    let task = lab.claim("w").await;
    assert_eq!(seen(&task["history_events"]), ["ActivityCompleted", "signal approve"]);
    let applied = task["history_events"].as_array().unwrap().iter().find(|event| event["event_type"] == "SignalApplied").unwrap();
    assert_eq!(applied["payload"]["sequence"], 2, "{applied}");
    lab.completes(&task, json!([completes_run()])).await;
    lab.close().await;
}

// Two signals of one name, two waits: each takes one, in one task.
#[tokio::test]
async fn each_open_wait_takes_its_own_signal() {
    let lab = Lab::with(json!([]), json!([{"type": "open_signal_wait", "signal_name": "approve"}, {"type": "open_signal_wait", "signal_name": "approve"}])).await;
    lab.signal("approve").await;
    lab.signal("approve").await;
    lab.signal("approve").await;
    let task = lab.claim("w").await;
    let mut taken: Vec<i64> = task["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalApplied")
        .map(|event| event["payload"]["sequence"].as_i64().unwrap()).collect();
    taken.sort();
    assert_eq!(taken, [1, 2], "{task}");
    lab.completes(&task, json!([completes_run()])).await;
    lab.close().await;
}

// A run's cancellation is no reason to leave a caller without an answer.
#[tokio::test]
async fn an_applied_update_is_answered_after_the_runs_cancellation() {
    let lab = Lab::new(condition(None)).await;
    let update = lab.update("set").await;
    let task = lab.claim("w").await;
    let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/request-cancellation", json!({"cleanup_timeout_seconds": 60})).await;
    assert!(status.is_success(), "{body}");
    lab.completes(&task, json!([answered(&update)])).await;
    assert_eq!(lab.answer(&update).await["update_status"], "completed");
    let task = lab.claim("w").await;
    assert!(task["cancellation_request"].is_object(), "{task}");
    lab.close().await;
}

// Upgrade the Server first, then the workers: until its worker is replaced, a
// run waits. The old worker gets no workflow task any more, and what it still
// sends for one it already had is refused.
#[tokio::test]
async fn a_worker_of_the_previous_release_gets_no_workflow_task() {
    let lab = Lab::new(condition(None)).await;
    lab.signal("go").await;
    let task = lab.claim("w").await;
    lab.database.execute("UPDATE workflow_worker_registrations SET sdk_version='durable-workflow-php/3.69.1' WHERE worker_id='w'").await;
    let (status, body) = lab.call(&task, "complete", json!({"commands": [completes_run()]})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("stale_worker_registration")), "{body}");
    let update = lab.update("set").await;
    let (status, body) = request_protocol(&lab.app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "w", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("worker_not_registered")), "{body}");
    // Its replacement finds everything that arrived.
    worker(&lab.app, "new", json!(["set", "refuse", "throw"])).await;
    lab.database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE status='leased'").await;
    let task = lab.claim("new").await;
    assert_eq!(seen(&task["history_events"]), ["signal go", "update set"], "{task}");
    lab.completes(&task, json!([answered(&update), completes_run()])).await;
    lab.close().await;
}

/// Adds a ready workflow task to the run. The Server gives a run one open
/// task, so a second one is written by hand, as an earlier release could leave it.
async fn add_task(lab: &Lab, id: &str, kind: &str) {
    lab.database.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,payload,queue,available_at,namespace,created_at,updated_at,priority,fairness_key,fairness_weight) \
         SELECT '01ZZZZZZZZZZZZZZZZZZZZZZZ{id}',id,'workflow','ready','{{\"resume_source_kind\":\"{kind}\"}}',queue,created_at,namespace,created_at,updated_at,priority,fairness_key,fairness_weight \
         FROM workflow_runs WHERE id='{}'", lab.run["run_id"].as_str().unwrap()))).await;
}

const UPDATES: [&str; 3] = ["set", "refuse", "throw"];

/// A run with an open activity, whose workflow task worker `w` has. Worker
/// `other` could take any task of it.
async fn held(made_by: &str) -> (Lab, Value) {
    let lab = Lab::new(activity()).await;
    worker(&lab.app, "other", json!(UPDATES)).await;
    lab.signal("go").await;
    let held = lab.claim("w").await;
    lab.database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE workflow_tasks SET payload='{{\"resume_source_kind\":\"{made_by}\"}}' WHERE id='{}'", held["task_id"].as_str().unwrap()))).await;
    (lab, held)
}

fn timer() -> Value {
    json!([{"type": "start_timer", "delay_seconds": 600}])
}

// While one worker has a run, no other gets a workflow task of it, whatever
// made the two tasks. A run's activities don't wait for its workflow task.
#[tokio::test]
async fn a_run_that_a_worker_has_gives_no_other_workflow_task() {
    let kinds = ["workflow_signal", "workflow_update", "timer", "activity_execution", "child_workflow_run", "cancellation_request"];
    let pairs = kinds.map(|waiting| ("workflow_signal", waiting)).into_iter()
        .chain([("workflow_update", "workflow_signal"), ("workflow_update", "timer"), ("workflow_update", "workflow_update")]);
    for (made_by, waiting) in pairs {
        let (lab, task) = held(made_by).await;
        add_task(&lab, "Z", waiting).await;
        for name in ["other", "w"] {
            assert_eq!(lab.poll(name, "workflow").await, Value::Null, "{made_by} held, {waiting} for {name}");
        }
        assert!(lab.poll("other", "activity").await.is_object(), "{waiting}: the activity runs beside the workflow task");
        lab.completes(&task, timer()).await;
        assert_eq!(lab.claim("other").await["task_id"], "01ZZZZZZZZZZZZZZZZZZZZZZZZ", "{made_by} held, {waiting}");
        assert_eq!(lab.poll("w", "workflow").await, Value::Null, "{made_by} held, {waiting}");
        lab.close().await;
    }
}

#[tokio::test]
async fn two_workers_that_poll_at_once_get_one_workflow_task_of_a_run() {
    for _ in 0..5 {
        let (lab, task) = held("workflow_signal").await;
        add_task(&lab, "Y", "timer").await;
        add_task(&lab, "Z", "workflow_update").await;
        lab.completes(&task, timer()).await;
        let (first, second) = tokio::join!(lab.poll("w", "workflow"), lab.poll("other", "workflow"));
        assert!(first.is_object() != second.is_object(), "{first}\n{second}");
        lab.close().await;
    }
}

#[tokio::test]
async fn a_run_changes_its_worker_with_its_lease() {
    // The lease ends: another worker gets one task, and the late answer counts for nothing.
    let (lab, late) = held("workflow_signal").await;
    add_task(&lab, "Z", "timer").await;
    lab.database.execute(sqlx::AssertSqlSafe(format!(
        "UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE id='{}'", late["task_id"].as_str().unwrap()))).await;
    lab.claim("other").await;
    for name in ["w", "other"] {
        assert_eq!(lab.poll(name, "workflow").await, Value::Null, "{name}");
    }
    let (status, body) = lab.call(&late, "complete", json!({"commands": timer()})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    lab.close().await;

    // The worker starts again under its own id: its task is free for the other.
    let (lab, _) = held("workflow_signal").await;
    add_task(&lab, "Z", "timer").await;
    worker(&lab.app, "w", json!(UPDATES)).await;
    lab.claim("other").await;
    assert_eq!(lab.poll("w", "workflow").await, Value::Null);
    lab.close().await;
}

#[tokio::test]
async fn a_completion_brings_one_workflow_task_of_a_run() {
    let (lab, task) = held("workflow_signal").await;
    for (id, kind) in [("X", "workflow_signal"), ("Y", "workflow_update"), ("Z", "timer")] {
        add_task(&lab, id, kind).await;
    }
    let (status, body) = lab.call(&task, "complete", json!({"commands": timer(), "workflow_poll":
        {"worker_id": "w", "task_queue": "test", "poll_request_id": "next", "timeout_seconds": 0}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["workflow_poll"]["answer"]["task"].is_object(), "{body}");
    for name in ["other", "w"] {
        assert_eq!(lab.poll(name, "workflow").await, Value::Null, "{name}");
    }
    lab.close().await;
}
