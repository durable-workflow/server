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
        "capabilities": ["cooperative_cancellation", "workflow_updates", "prepared_local_activities"], "workflow_command_contracts": contracts}), PROTOCOL).await;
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
        let (lab, first) = Lab::first(updates).await;
        lab.completes(&first, commands).await;
        lab
    }

    /// A run with its first task.
    async fn first(updates: Value) -> (Lab, Value) {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        worker(&app, "w", updates).await;
        let run = start(&app, "arrivals").await;
        let lab = Lab { database, runtime, app, run };
        let first = lab.claim("w").await;
        (lab, first)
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
    let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 60})).await;
    assert!(status.is_success(), "{body}");
    lab.completes(&task, json!([answered(&update)])).await;
    assert_eq!(lab.answer(&update).await["update_status"], "completed");
    let task = lab.claim("w").await;
    assert!(task["cancellation_request"].is_object(), "{task}");
    lab.close().await;
}

// A message arrives while the worker has the run's cancellation, which then
// waits for a child to stop. That can take the whole cleanup, so the message
// gets a task of its own. That task's cancellation waits for the same child,
// and a message that is already applied asks for no third one.
#[tokio::test]
async fn a_message_gets_its_task_while_the_cancellation_waits_for_a_child() {
    for kind in ["signal", "update"] {
        let lab = Lab::new(json!([{"type": "start_child_workflow", "workflow_type": "child", "queue": "elsewhere",
            "arguments": envelope(Payload::Array(vec![])), "cancellation_policy": "wait_cancellation_completed"}])).await;
        let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let at_child = json!({"request_id": body["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "child"});
        let task = lab.claim("w").await;
        match kind {
            "signal" => lab.signal("go").await,
            _ => drop(lab.update("set").await),
        }
        for (task, applied) in [(Some(task), 0), (None, 1)] {
            let task = match task {
                Some(task) => task,
                None => lab.claim("w").await,
            };
            assert_eq!(seen(&task["history_events"]).len(), applied, "{kind}: {task}");
            let (status, answer) = lab.call(&task, "deliver-cancellation", at_child.clone()).await;
            assert_eq!((status, &answer["reason"]), (StatusCode::OK, &json!("cancellation_waiting_for_child")), "{kind}: {answer}");
        }
        let third = lab.poll("w", "workflow").await;
        assert!(third.is_null(), "{kind}: {third}");
        lab.close().await;
    }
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
        "INSERT INTO workflow_tasks(id,workflow_run_id,task_type,status,payload,queue,available_at,namespace,created_at,updated_at,priority,fairness_key,fairness_weight,type) \
         SELECT '01ZZZZZZZZZZZZZZZZZZZZZZZ{id}',id,'workflow','ready','{{\"resume_source_kind\":\"{kind}\"}}',queue,created_at,namespace,created_at,updated_at,priority,fairness_key,fairness_weight,workflow_type \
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

/// What ends a signal wait without its signal.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ends {
    /// The run's cancellation.
    Run,
    /// The run's cancellation, with the wait in a scope and the next one in a shield.
    RunInScope,
    /// The same with a shield that records no scope, as in PHP, Python and Rust.
    RunInScopeAndShield,
    /// The run's cancellation, at a race of two signals.
    RunAtRace,
    Scope,
    /// The scope's cancellation, at a race of two signals in it.
    ScopeAtRace,
    /// The other member of its race.
    Race,
}

/// `ends` closes the open wait. `before` signals arrive when it is requested,
/// `during` ones while the worker holds the task for it, and `after` ones when
/// the wait is closed. Then the workflow waits for them one after the other.
/// Returns, for each new wait, the signal that it got, as its place among the
/// received ones.
async fn signals_after(ends: Ends, declared: bool, before: usize, during: usize, after: usize) -> Vec<Option<usize>> {
    let (lab, first) = Lab::first(if declared { json!(["set"]) } else { json!([]) }).await;
    let mut wait = json!({"type": "open_signal_wait", "signal_name": "go"});
    let mut at = json!({"sequence": 1, "call_kind": "signal"});
    let scoped = matches!(ends, Ends::Scope | Ends::ScopeAtRace | Ends::RunInScope | Ends::RunInScopeAndShield);
    if scoped {
        let (status, body) = lab.call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        wait["cancellation_scope_id"] = body["scope_id"].clone();
        at["scope_id"] = body["scope_id"].clone();
        at["sequence"] = json!(2);
    }
    match ends {
        Ends::Run | Ends::RunInScope | Ends::RunInScopeAndShield | Ends::RunAtRace => {
            let commands = if ends == Ends::RunAtRace {
                at = json!({"sequence": 1, "call_kind": "parallel", "sequence_span": 2});
                let other = json!({"type": "open_signal_wait", "signal_name": "other"});
                selections::selection_pair(1, "signal", [(other, "other", "signal"), (wait.clone(), "go", "signal")])
            } else {
                json!([wait])
            };
            lab.completes(&first, commands).await;
            let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            at["request_id"] = body["cancellation_request"]["request_id"].clone();
        }
        Ends::ScopeAtRace => {
            at["call_kind"] = json!("parallel");
            at["sequence_span"] = json!(2);
            let mut other = wait.clone();
            other["signal_name"] = json!("other");
            let mut commands = selections::selection_pair(2, "signal", [(other, "other", "signal"), (wait.clone(), "go", "signal")]);
            commands.as_array_mut().unwrap().push(json!({"type": "request_scope_cancellation", "scope_id": at["scope_id"], "reason": "enough"}));
            // One signal is there before the wait opens and its scope is cancelled.
            for _ in 0..before.min(1) {
                lab.signal("go").await;
            }
            lab.completes(&first, commands).await;
        }
        Ends::Scope => {
            lab.completes(&first, json!([wait, {"type": "request_scope_cancellation", "scope_id": at["scope_id"], "reason": "enough"}])).await;
        }
        Ends::Race => {
            register(&lab.app, "c", json!(["part"]), json!([])).await;
            let child = json!({"type": "start_child_workflow", "workflow_type": "part", "payload_codec": "avro", "arguments": envelope(Payload::Array(vec![]))});
            lab.completes(&first, selections::selection_pair(1, "mixed", [(child, "child", "child"), (wait.clone(), "go", "signal")])).await;
            lab.update("set").await;
        }
    }
    for _ in usize::from(ends == Ends::ScopeAtRace && before > 0)..before {
        lab.signal("go").await;
    }
    let task = lab.claim("w").await;
    for _ in 0..during {
        lab.signal("go").await;
    }
    if scoped {
        let history = lab.history().await;
        let requested = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").expect("the scope is cancelled");
        at["request_id"] = requested["payload"]["request_id"].clone();
    }
    match ends {
        Ends::Run | Ends::RunAtRace => {
            let (status, answer) = lab.call(&task, "deliver-cancellation", at).await;
            assert_eq!((status, &answer["delivered"]), (StatusCode::OK, &json!(true)), "{answer}");
        }
        Ends::Scope | Ends::ScopeAtRace | Ends::RunInScope | Ends::RunInScopeAndShield => {
            for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
                let (status, answer) = lab.call(&task, route, at.clone()).await;
                assert_eq!(status, StatusCode::OK, "{route}: {answer}");
            }
        }
        Ends::Race => {
            let child = lab.claim("c").await;
            lab.completes(&child, json!([completes_run()])).await;
        }
    }
    wait.as_object_mut().unwrap().remove("cancellation_scope_id");
    if ends == Ends::RunInScope {
        let (status, body) = lab.call(&task, "cancellation-scopes/open", json!({"sequence": 3, "parent_scope_id": "root", "shield_parent": true})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        wait["cancellation_scope_id"] = body["scope_id"].clone();
    }
    for _ in 0..after {
        lab.signal("go").await;
    }
    let mut commands: Vec<_> = applied_updates(&task).iter().map(answered).collect();
    commands.push(wait.clone());
    lab.completes(&task, json!(commands)).await;
    let all = before + during + after;
    let mut got = Vec::new();
    while got.len() < all {
        let task = lab.poll("w", "workflow").await;
        let history = lab.history().await;
        let of = |kind: &str| history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect::<Vec<_>>();
        let (received, applied) = (of("SignalReceived"), of("SignalApplied"));
        let place = |signal: &Value| received.iter().position(|receipt| receipt["signal_id"] == signal["signal_id"]);
        let open = of("SignalWaitOpened").pop().unwrap()["signal_wait_id"].clone();
        got.push(applied.iter().find(|signal| signal["signal_wait_id"] == open).and_then(place));
        if !task.is_object() {
            break;
        }
        if declared {
            // The workflow has the others without an open wait. The member that
            // lost its race can still take one.
            got.extend(applied.iter().filter(|signal| signal["signal_wait_id"] != open).map(place));
            break;
        }
        if got.len() < all {
            lab.completes(&task, json!([wait])).await;
        }
    }
    lab.close().await;
    got
}

// A signal reserves the wait that is open when it arrives. If something else
// ends that wait, the signal goes to the next one, before any later signal.
#[tokio::test]
async fn a_signal_goes_to_the_next_wait_when_its_own_ends_without_it() {
    for ends in [Ends::Run, Ends::RunInScope, Ends::RunInScopeAndShield, Ends::RunAtRace, Ends::Scope, Ends::ScopeAtRace, Ends::Race] {
        for declared in [false, true] {
            if ends == Ends::Race && !declared {
                // The update that brings the task needs a contract, and then every signal is declared.
                continue;
            }
            for (before, during, after) in [(0, 1, 0), (0, 0, 1), (0, 1, 1), (0, 2, 1), (1, 0, 0), (1, 1, 1), (2, 0, 1)] {
                if ends == Ends::Race && before > 0 {
                    // Then the signal wins.
                    continue;
                }
                let expected: Vec<_> = (0..before + during + after).map(Some).collect();
                assert_eq!(signals_after(ends, declared, before, during, after).await, expected,
                    "{ends:?}, declared: {declared}, {before} before, {during} during, {after} after");
            }
        }
    }
}

const STREAM: &str = "__durable_workflow_message_stream";

impl Lab {
    /// Appends messages to the run's stream, in this order.
    async fn append(&self, messages: std::ops::Range<usize>) {
        for number in messages {
            let (status, body) = request(&self.app, "POST", "/api/workflows/arrivals/message-streams/inbox/messages",
                json!({"message_id": number.to_string(), "input": envelope(Payload::Array(vec![]))})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        }
    }

    /// The workflow reads the stream until every signal is applied. Returns the
    /// signals' places among the received ones, in the order of application.
    async fn reads_all(&self) -> Vec<Option<usize>> {
        let of = |history: &Value, kind: &str| -> Vec<Value> {
            history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
        };
        loop {
            let task = self.poll("w", "workflow").await;
            let (_, run) = request(&self.app, "GET", "/api/workflows/arrivals", Value::Null).await;
            let history = run_history(&self.app, &run["workflow_id"], &run["run_id"]).await;
            let (received, applied) = (of(&history, "SignalReceived"), of(&history, "SignalApplied"));
            if applied.len() == received.len() || !task.is_object() {
                return applied.iter().map(|signal| received.iter().position(|receipt| receipt["signal_id"] == signal["signal_id"])).collect();
            }
            let waits = of(&history, "SignalWaitOpened").iter()
                .any(|wait| applied.iter().all(|signal| signal["signal_wait_id"] != wait["signal_wait_id"]) && wait["cancellation_scope_id"].is_null() && wait["sequence"] != 1);
            let mut commands: Vec<_> = applied_updates(&task).iter().map(answered).collect();
            if !waits {
                commands.push(json!({"type": "open_signal_wait", "signal_name": STREAM}));
            }
            if commands.is_empty() { self.waits(&task).await; } else { self.completes(&task, json!(commands)).await; }
        }
    }
}

// The Server applies the messages of a stream in the order of their position.
// Message 1 is unread when a cancellation ends the wait that would have taken
// it, and message 2 follows. `behind`: an update that the worker has no handler
// for keeps message 1 from a task that would have applied it.
#[tokio::test]
async fn messages_of_a_stream_are_applied_in_their_order() {
    for (scoped, kind, behind) in [(false, "signal", false), (true, "signal", false), (false, "condition", false), (true, "condition", false), (true, "condition", true)] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        worker(&lab.app, "plain", json!([])).await;
        let mut wait = if kind == "signal" { json!({"type": "open_signal_wait", "signal_name": STREAM}) } else { condition(None)[0].clone() };
        let mut at = json!({"sequence": 1, "call_kind": kind});
        let mut commands = Vec::new();
        if scoped {
            let (status, body) = lab.call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            wait["cancellation_scope_id"] = body["scope_id"].clone();
            at["scope_id"] = body["scope_id"].clone();
            at["sequence"] = json!(2);
            commands.push(json!({"type": "request_scope_cancellation", "scope_id": body["scope_id"], "reason": "enough"}));
        }
        commands.insert(0, wait);
        if behind {
            lab.update("set").await;
            lab.append(1..2).await;
        }
        lab.completes(&first, json!(commands)).await;
        if scoped {
            let history = lab.history().await;
            let requested = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap();
            at["request_id"] = requested["payload"]["request_id"].clone();
        } else {
            let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            at["request_id"] = body["cancellation_request"]["request_id"].clone();
        }
        if !behind {
            lab.append(1..2).await;
        }
        let task = lab.claim(if behind { "plain" } else { "w" }).await;
        lab.append(2..3).await;
        for route in if scoped { ["cancellation-scopes/prepare", "cancellation-scopes/deliver"].as_slice() } else { ["deliver-cancellation"].as_slice() } {
            let (status, answer) = lab.call(&task, route, at.clone()).await;
            assert_eq!(status, StatusCode::OK, "{route}: {answer}");
        }
        lab.completes(&task, json!([{"type": "open_signal_wait", "signal_name": STREAM}])).await;
        assert_eq!(lab.reads_all().await, [Some(0), Some(1)], "scoped: {scoped}, {kind}, behind: {behind}: {}", lab.history().await);
        lab.close().await;
    }
}

// A run that continues as new takes its unread messages along, before one that
// arrives later.
#[tokio::test]
async fn unread_messages_keep_their_order_when_the_run_continues_as_new() {
    let lab = Lab::with(json!([]), json!([{"type": "open_signal_wait", "signal_name": STREAM}])).await;
    lab.append(1..3).await;
    let task = lab.claim("w").await;
    lab.append(3..4).await;
    // They move with the stream, so the worker can't name their signals.
    let signals = signal_ids(&task["history_events"], "SignalApplied");
    assert!(!signals.is_empty(), "{task}");
    let (status, body) = lab.call(&task, "complete", json!({"commands": continues(signals)})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_unread_signals")), "{body}");
    let (status, body) = lab.call(&task, "complete", json!({"commands": [{"type": "continue_as_new", "arguments": envelope(Payload::Array(vec![]))}],
        "message_stream_cursors": [{"stream_name": "inbox", "through_position": 1}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    lab.append(4..5).await;
    // The stream's position, then messages 2, 3 and 4.
    assert_eq!(lab.reads_all().await, [Some(0), Some(1), Some(2), Some(3)]);
    let (_, run) = request(&lab.app, "GET", "/api/workflows/arrivals", Value::Null).await;
    let history = run_history(&lab.app, &run["workflow_id"], &run["run_id"]).await;
    let rows: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalReceived").map(|event| event["payload"].to_string()).collect();
    assert_eq!(rows.len(), 4, "{rows:?}");
    lab.close().await;
}

// One statement moves 500 signals. They keep their order across two of them, and so does an update behind them.
#[tokio::test]
async fn many_signals_and_an_update_move_to_the_next_run_in_their_order() {
    let (lab, task) = Lab::first(json!(["set"])).await;
    lab.completes(&task, condition(None)).await;
    for _ in 0..501 {
        lab.signal("go").await;
    }
    let mut task = lab.claim("w").await;
    for _ in 0..2 {
        lab.waits(&task).await;
        task = lab.claim("w").await;
    }
    lab.update("set").await;
    let arrived = Value::Array(close_inventory::full_history(&lab.app, "arrivals", &lab.run["run_id"]).await);
    let unread = signal_ids(&arrived, "SignalApplied");
    lab.completes(&task, continues(unread)).await;
    let (_, run) = request(&lab.app, "GET", "/api/workflows/arrivals", Value::Null).await;
    assert_ne!(run["run_id"], lab.run["run_id"]);
    let moved = Value::Array(close_inventory::full_history(&lab.app, "arrivals", &run["run_id"]).await);
    let messages = |history: &Value| history.as_array().unwrap().iter().filter(|event| matches!(event["event_type"].as_str(), Some("SignalReceived" | "UpdateAccepted")))
        .map(|event| event["payload"]["workflow_command_id"].clone()).collect::<Vec<_>>();
    assert_eq!((messages(&moved).len(), messages(&moved)), (502, messages(&arrived)));
    let sequences: Vec<_> = moved.as_array().unwrap().iter().map(|event| event["sequence"].as_i64().unwrap()).collect();
    assert_eq!(sequences, (1..=sequences.len() as i64).collect::<Vec<_>>());
    // They count for the next run's size, which tells a workflow when to continue as new.
    let (next, now) = (lab.claim("w").await, close_inventory::full_history(&lab.app, "arrivals", &run["run_id"]).await);
    assert!(now.len() > 502);
    assert_eq!(next["total_history_events"], now.len(), "{next}");
    lab.close().await;
}

/// The signals of a history, by the event that names them.
fn signal_ids(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"]["signal_id"].clone()).collect()
}

fn continues(unread: impl Into<Value>) -> Value {
    json!([{"type": "continue_as_new", "arguments": envelope(Payload::Array(vec![])), "unread_signals": unread.into()}])
}

// A task gives the worker each signal that the workflow declares, or that comes
// while a condition is open. If the workflow hasn't taken it before it continues
// as new, the next run gets it, and the one after that too (Server #2429).
#[tokio::test]
async fn a_signal_that_the_workflow_has_not_taken_moves_to_the_next_run() {
    for declared in [true, false] {
        let updates = if declared { json!(["set"]) } else { json!([]) };
        let (lab, task) = Lab::first(updates).await;
        let app = &lab.app;
        lab.completes(&task, if declared { activity() } else { condition(None) }).await;
        let named = json!({"input": envelope(Payload::Array(vec![])), "request_id": "once"});
        let (status, accepted) = request(app, "POST", "/api/workflows/arrivals/signal/go", named.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        lab.signal("go").await;
        lab.signal("go").await;
        if declared {
            redrive::complete_activity(app, &lab.poll("w", "activity").await).await;
        }
        let mut task = lab.claim("w").await;
        let mut arrived = signal_ids(&task["history_events"], "SignalReceived");
        assert_eq!((arrived.len(), &signal_ids(&task["history_events"], "SignalApplied")), (3, &arrived), "{task}");
        // The workflow takes the second one.
        arrived.remove(1);
        let unread = vec![arrived[1].clone(), arrived[0].clone()];
        if !declared {
            // Nothing takes the last one: no condition is open any more.
            lab.completes(&task, json!([{"type": "resolve_condition_wait", "sequence": 1}, activity()[0]])).await;
            lab.signal("go").await;
            redrive::complete_activity(app, &lab.poll("w", "activity").await).await;
            task = lab.claim("w").await;
            arrived.push(signal_ids(&task["history_events"], "SignalReceived").pop().unwrap());
            assert_eq!(signal_ids(&task["history_events"], "SignalApplied").len(), 3, "{task}");
        }
        lab.completes(&task, continues(unread)).await;

        let next = lab.claim("w").await;
        assert_ne!(next["run_id"], task["run_id"]);
        assert_eq!(signal_ids(&next["history_events"], "SignalReceived"), arrived, "{next}");
        // A worker may also name one that no task has applied. It moves anyway.
        lab.completes(&next, continues(arrived.clone())).await;

        let mut last = lab.claim("w").await;
        assert_eq!(signal_ids(&last["history_events"], "SignalReceived"), arrived, "{last}");
        let (status, again) = request(app, "POST", "/api/workflows/arrivals/signal/go", named).await;
        assert_eq!((status, &again["command_id"]), (StatusCode::ACCEPTED, &accepted["command_id"]), "{again}");
        if !declared {
            lab.completes(&last, json!([{"type": "open_signal_wait", "signal_name": "go"}])).await;
            last = lab.claim("w").await;
            assert_eq!(signal_ids(&last["history_events"], "SignalApplied"), arrived[..1], "{last}");
            // A wait has taken it, so it can't be unread.
            let (status, refused) = lab.call(&last, "complete", json!({"commands": continues(arrived[..1].to_vec())})).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_unread_signals")), "{refused}");
        }
        assert_eq!(signal_ids(&last["history_events"], "SignalReceived"), arrived, "the repeated request adds nothing");
        // The runs that gave them on can be exported, although the record of the signals has moved.
        for run in [&lab.run["run_id"], &next["run_id"]] {
            let (status, bundle) = request(app, "GET", &format!("/api/workflows/arrivals/runs/{}/history/export", run.as_str().unwrap()), Value::Null).await;
            assert_eq!((status, &bundle["history_complete"]), (StatusCode::OK, &json!(true)), "{bundle}");
        }
        lab.close().await;
    }
}

#[tokio::test]
async fn only_signals_of_the_run_can_be_unread() {
    let lab = Lab::with(json!(["set"]), condition(None)).await;
    lab.signal("go").await;
    let task = lab.claim("w").await;
    let signal = signal_ids(&task["history_events"], "SignalApplied").remove(0);
    for wrong in [json!([signal, "another"]), json!([task["run_id"]])] {
        let (status, refused) = lab.call(&task, "complete", json!({"commands": continues(wrong.clone())})).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_unread_signals")), "{wrong}: {refused}");
    }
    // Nothing of them is recorded, and the same task goes on.
    lab.completes(&task, continues(json!([signal, signal]))).await;
    let next = lab.claim("w").await;
    assert_eq!(signal_ids(&next["history_events"], "SignalReceived"), [signal], "{next}");
    lab.close().await;

    // After a requested cancellation there's no next run to move them to.
    let lab = Lab::with(json!(["set"]), condition(None)).await;
    lab.signal("go").await;
    let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 60})).await;
    assert!(status.is_success(), "{body}");
    let task = lab.claim("w").await;
    let unread = signal_ids(&task["history_events"], "SignalApplied");
    assert_eq!(unread.len(), 1, "{task}");
    let (status, body) = lab.call(&task, "deliver-cancellation", json!({"request_id": task["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "condition"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    lab.completes(&task, continues(unread)).await;
    let (_, run) = request(&lab.app, "GET", "/api/workflows/arrivals", Value::Null).await;
    assert_eq!((&run["run_id"], &run["status"]), (&lab.run["run_id"], &json!("cancelled")), "{run}");
    lab.close().await;
}

// A handler still gets its signal from the request of a cancellation on, before
// the delivery and during the cleanup, and a query sees it. How the workflow
// waits makes no difference. If it waits for that very signal, the handler gets
// it behind the delivery.
#[tokio::test]
async fn a_cancelled_run_still_gives_its_handlers_their_signals() {
    let commands = |wait: &str| match wait {
        "condition" => condition(None),
        "timer" => json!([{"type": "start_timer", "delay_seconds": 600}]),
        _ => json!([{"type": "open_signal_wait", "signal_name": "go"}]),
    };
    for runtime in ["php", "python", "typescript"] {
        for wait in ["condition", "timer", "signal"] {
            let database = TestDatabase::new().await;
            let opened = database.open().await.unwrap();
            let app = router(opened.clone());
            let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "w", "task_queue": "test", "runtime": runtime,
                "supported_workflow_types": ["echo"], "supported_activity_types": ["act"], "capabilities": ["cooperative_cancellation", "query_tasks"],
                "workflow_command_contracts": {"echo": {"signals": ["go"], "signal_contracts": [{"name": "go", "parameters": []}],
                    "queries": ["state"], "query_contracts": [{"name": "state", "parameters": []}]}}}), PROTOCOL).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let run = start(&app, "arrivals").await;
            let lab = Lab { database, runtime: opened, app, run };
            let first = lab.claim("w").await;
            lab.completes(&first, commands(wait)).await;
            let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let applied = |history: &Value| history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalApplied").count();

            lab.signal("go").await;
            let task = lab.claim("w").await;
            assert_eq!(applied(&task["history_events"]), usize::from(wait != "signal"), "{runtime}, {wait}: {task}");
            let (status, answer) = lab.call(&task, "deliver-cancellation",
                json!({"request_id": body["cancellation_request"]["request_id"], "sequence": 1, "call_kind": wait})).await;
            assert_eq!((status, &answer["delivered"]), (StatusCode::OK, &json!(true)), "{answer}");
            lab.completes(&task, activity()).await;
            if wait == "signal" {
                let task = lab.claim("w").await;
                assert_eq!(applied(&task["history_events"]), 1, "{runtime}: {task}");
                assert_eq!(lab.waits(&task).await.0, StatusCode::OK);
            }
            lab.signal("go").await;
            let task = lab.claim("w").await;
            assert_eq!(applied(&task["history_events"]), 2, "{runtime}, {wait}, during the cleanup: {task}");
            assert_eq!(lab.waits(&task).await.0, StatusCode::OK);

            let app = lab.app.clone();
            let asked = tokio::spawn(async move {
                request(&app, "POST", "/api/workflows/arrivals/query/state", json!({"input": envelope(Payload::Array(vec![]))})).await
            });
            let mut query = Value::Null;
            for _ in 0..200 {
                query = lab.poll("w", "query").await;
                if query.is_object() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert_eq!(applied(&query["history_events"]), 2, "{runtime}, {wait}: {query}");
            asked.abort();
            lab.close().await;
        }
    }
}

// A shield can stand around a wait without a trace in history. The worker that
// gets the request then says that the workflow waits on, and from there on the
// wait takes its signals. A worker that had its task before the request proves
// nothing by finishing it.
#[tokio::test]
async fn a_shielded_wait_goes_on_taking_signals_after_the_request() {
    for (before, unaware) in [(0, false), (1, false), (0, true), (1, true)] {
        let lab = Lab::with(json!(["set"]), json!([{"type": "open_signal_wait", "signal_name": "go"}])).await;
        let applied = |history: &Value| history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalApplied").count();
        let earlier = if unaware {
            lab.update("set").await;
            Some(lab.claim("w").await)
        } else {
            None
        };
        let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        for _ in 0..before {
            lab.signal("go").await;
        }
        if let Some(task) = earlier {
            lab.completes(&task, json!(applied_updates(&task).iter().map(answered).collect::<Vec<_>>())).await;
        }
        let task = lab.claim("w").await;
        assert_eq!(applied(&task["history_events"]), 0, "{before}, {unaware}: {task}");
        assert_eq!(lab.waits(&task).await.0, StatusCode::OK);
        for _ in before..1 {
            lab.signal("go").await;
        }
        let task = lab.claim("w").await;
        let history = task["history_events"].as_array().unwrap();
        let of = |kind: &str| history.iter().find(|event| event["event_type"] == kind).map(|event| event["payload"]["signal_wait_id"].clone());
        assert_eq!(of("SignalApplied"), of("SignalWaitOpened"), "{before}, {unaware}: {history:?}");
        lab.close().await;
    }
}

// The run is cancelled while one branch waits in a scope and another in a
// shield. The scope's branch gets the cancellation. The Server can't tell
// whether the other one waits for it, too, so its wait gets the signal.
#[tokio::test]
async fn a_shielded_wait_beside_a_cancelled_scope_gets_its_signal() {
    let (lab, first) = Lab::first(json!([])).await;
    let (status, body) = lab.call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let scope = body["scope_id"].clone();
    lab.completes(&first, json!([{"type": "start_timer", "delay_seconds": 600, "cancellation_scope_id": scope},
        {"type": "open_signal_wait", "signal_name": "go"}])).await;
    let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"cleanup_timeout_seconds": 300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let task = lab.claim("w").await;
    let history = lab.history().await;
    let requested = history.as_array().unwrap().iter().find(|event| event["event_type"] == "CancellationScopeRequested").unwrap();
    for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
        let (status, answer) = lab.call(&task, route, json!({"scope_id": scope, "request_id": requested["payload"]["request_id"], "sequence": 2, "call_kind": "timer"})).await;
        assert_eq!(status, StatusCode::OK, "{route}: {answer}");
    }
    assert_eq!(lab.waits(&task).await.0, StatusCode::OK);
    lab.signal("go").await;
    let task = lab.claim("w").await;
    let history = task["history_events"].as_array().unwrap();
    let of = |kind: &str| history.iter().find(|event| event["event_type"] == kind).map(|event| event["payload"]["signal_wait_id"].clone());
    assert_eq!(of("SignalApplied"), of("SignalWaitOpened"), "{history:?}");
    lab.close().await;
}

/// An update's handler cancels two scopes, and the workflow cancels another one itself. History says whose request is
/// whose, wherever the worker sends it.
#[tokio::test]
async fn a_scopes_request_names_the_update_whose_handler_asked() {
    for place in ["completion", "cancellation-scopes/checkpoint", "local-activities/checkpoint"] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        let mut scopes = Vec::new();
        for sequence in [1, 2, 3] {
            let (status, body) = lab.call(&first, "cancellation-scopes/open", json!({"sequence": sequence, "parent_scope_id": "root"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            scopes.push(body["scope_id"].clone());
        }
        lab.completes(&first, condition(None)).await;
        let update = lab.update("set").await;
        let task = lab.claim("w").await;
        let asks = |scope: usize, update: Value| json!({"type": "request_scope_cancellation", "scope_id": scopes[scope], "reason": "enough", "update_id": update});
        let answer = json!({"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)});
        let own = json!({"type": "request_scope_cancellation", "scope_id": scopes[2], "reason": "enough"});
        let send = |commands: Value, id: &'static str| {
            let (lab, task) = (&lab, &task);
            async move {
                match place {
                    "completion" => lab.call(task, "complete", json!({"commands": commands})).await,
                    _ => lab.call(task, place, json!({"checkpoint_id": id, "start_sequence": 5, "commands": commands})).await,
                }
            }
        };
        let before = lab.history().await;
        let (status, refused) = send(json!([asks(0, json!("01MB00000000000000000000XX")), answer]), "wrong").await;
        assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("scope_cancellation_update_not_open")), "{place}: {refused}");
        assert_eq!(lab.history().await, before, "{place}: a refusal records nothing");

        let (status, body) = send(json!([asks(0, update.clone()), asks(1, update.clone()), answer, own]), "right").await;
        assert_eq!(status, StatusCode::OK, "{place}: {body}");
        let history = lab.history().await;
        let asked: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ScopeCancellationRequested")
            .map(|event| (event["payload"]["scope_id"].clone(), event["payload"].get("update_id").cloned())).collect();
        assert_eq!(asked, [(scopes[0].clone(), Some(update.clone())), (scopes[1].clone(), Some(update.clone())), (scopes[2].clone(), None)], "{place}: {history}");

        // The update has its answer now, so nobody asks in its name any more.
        let next = if place == "completion" { lab.claim("w").await } else { task.clone() };
        let (status, refused) = lab.call(&next, "complete", json!({"commands": [asks(0, update.clone())]})).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("scope_cancellation_update_not_open")), "{place}: {refused}");
        lab.close().await;
    }
}

/// A run with an applied, unanswered update and no workflow task, as after an
/// import. The repair pass and an operator's repair give it one.
#[tokio::test]
async fn an_applied_update_without_a_task_gets_one_from_a_repair() {
    for route in ["/api/system/repair/pass", "/api/workflows/arrivals/repair"] {
        let lab = Lab::new(condition(None)).await;
        let update = lab.update("set").await;
        let lost = lab.claim("w").await;
        lab.database.execute("UPDATE workflow_tasks SET status='cancelled',lease_expires_at=NULL WHERE status='leased'").await;
        // The pass picks its runs by their summaries, and then looks at the run itself.
        lab.database.execute("UPDATE workflow_run_summaries SET liveness_state='repair_needed',next_task_id=NULL").await;
        assert_eq!(lab.open_tasks().await, 0, "{route}");
        let (status, body) = request(&lab.app, "POST", route, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        let task = lab.claim("w").await;
        assert_ne!(task["task_id"], lost["task_id"], "{route}");
        lab.completes(&task, json!([{"type": "complete_update", "update_id": update, "result": envelope(Payload::Null)}])).await;
        assert_eq!(lab.answer(&update).await["update_status"], "completed", "{route}");
        lab.close().await;
    }
}

/// A local activity gets a retry with a task of its own. The worker may end that task without asking for the attempt:
/// an update came with it whose handler cancels a scope, and that request goes with a completion. The run's next task
/// starts the attempt, and the retry's task can't start another one.
#[tokio::test]
async fn a_retry_goes_on_however_its_own_task_ended() {
    for end in ["scope", "completed", "failed", "waiting", "frozen"] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        let (status, scope) = lab.call(&first, "cancellation-scopes/open", json!({"sequence": 1, "parent_scope_id": "root"})).await;
        assert_eq!(status, StatusCode::OK, "{scope}");
        let (status, body) = lab.call(&first, "local-activities/checkpoint", json!({"checkpoint_id": "step", "start_sequence": 2, "commands": activity()})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let step = lab.poll("w", "activity").await;
        let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 3, "backoff_seconds": [0]}}));
        let asks = |task: &Value, attempt: &'static str| {
            let (lab, task, shape) = (&lab, task.clone(), shape.clone());
            async move { lab.call(&task, "local-activities/prepare", json!({"sequence": 3, "worker_attempt_id": attempt, "descriptor": shape})).await }
        };
        let (status, attempt) = asks(&first, "first").await;
        assert_eq!(status, StatusCode::OK, "{attempt}");
        let update = if matches!(end, "scope" | "completed") { lab.update("set").await } else { Value::Null };
        let outcome = |attempt: &Value| format!("local-activities/{}/outcome", attempt["activity_attempt_id"].as_str().unwrap());
        let (status, body) = lab.call(&first, &outcome(&attempt), json!({"report": {"outcome": "failed", "message": "boom", "exception_type": "Flaky"}})).await;
        assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{body}");

        let own = lab.claim("w").await;
        let history = own["history_events"].as_array().unwrap();
        let retry = history.iter().find(|event| event["event_type"] == "ActivityRetryScheduled").unwrap();
        assert_eq!(own["task_id"], retry["payload"]["retry_task_id"], "{end}");
        match end {
            "scope" => {
                lab.completes(&own, json!([{"type": "request_scope_cancellation", "scope_id": scope["scope_id"], "reason": "enough", "update_id": update}, answered(&update)])).await;
            }
            "completed" => {
                lab.completes(&own, json!([answered(&update)])).await;
                redrive::complete_activity(&lab.app, &step).await;
            }
            "failed" => {
                redrive::complete_activity(&lab.app, &step).await;
                let (status, body) = lab.call(&own, "fail", json!({"failure": {"message": "a bug"}})).await;
                assert_eq!((status, &body["next_task_id"]), (StatusCode::OK, &Value::Null), "{body}");
            }
            "waiting" => {
                assert_eq!(lab.waits(&own).await.0, StatusCode::OK);
                redrive::complete_activity(&lab.app, &step).await;
            }
            _ => lab.database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE status='leased' AND task_type='workflow'").await,
        }
        let next = lab.claim("w").await;
        assert_eq!(next["task_id"] == own["task_id"], end == "frozen", "{end}");
        let (status, body) = asks(&own, "late").await;
        assert_eq!(status, StatusCode::CONFLICT, "{end}, before the takeover: {body}");
        let (status, second) = asks(&next, "second").await;
        assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{end}: {second}");
        let (status, body) = asks(&own, "late").await;
        assert_eq!(status, StatusCode::CONFLICT, "{end}, after the takeover: {body}");
        let (status, body) = lab.call(&next, &outcome(&second), json!({"report": {"outcome": "completed", "result": envelope(Payload::Long(4))}})).await;
        assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityCompleted")), "{end}: {body}");
        let history = lab.history().await;
        let starts = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "ActivityStarted" && event["payload"]["sequence"] == 3).count();
        assert_eq!(starts, 2, "{end}: {history}");
        lab.close().await;
    }
}

/// A local activity waits for its next attempt. What happens meanwhile wakes
/// the workflow at once, and the attempt still starts once, when it is due
/// (server#2410).
#[tokio::test]
async fn a_pause_before_a_local_retry_holds_nothing_back() {
    for wake in ["timer", "activity", "child", "group", "signal", "update", "cancel", "nothing"] {
        for (later, during_attempt) in [(0, false), (1, false), (1, true)] {
            if wake == "cancel" && during_attempt {
                continue; // It ends the attempt, which gets no retry then.
            }
            let case = format!("{wake}, {}, during the {}", if later == 1 { "a later task" } else { "the first task" },
                if during_attempt { "attempt" } else { "pause" });
            let (lab, mut first) = Lab::first(json!(["set"])).await;
            if later == 1 {
                lab.completes(&first, activity()).await;
                redrive::complete_activity(&lab.app, &lab.poll("w", "activity").await).await;
                first = lab.claim("w").await;
            }
            let member = |index: i64| {
                let entry = json!({"parallel_group_id": format!("parallel-activities:{}:2", 1 + later), "parallel_group_kind": "activity",
                    "parallel_group_base_sequence": 1 + later, "parallel_group_size": 2, "parallel_group_index": index});
                let mut command = activity()[0].clone();
                command.as_object_mut().unwrap().extend(entry.as_object().unwrap().clone());
                command["parallel_group_path"] = json!([entry]);
                command
            };
            let (commands, size) = match wake {
                "timer" => (json!([{"type": "start_timer", "delay_seconds": 1}]), 1),
                "child" => (json!([{"type": "start_child_workflow", "workflow_type": "echo", "arguments": envelope(Payload::Array(vec![]))}]), 1),
                "group" => (json!([member(0), member(1)]), 2),
                _ => (activity(), 1),
            };
            let (status, body) = lab.call(&first, "local-activities/checkpoint",
                json!({"checkpoint_id": "step", "start_sequence": 1 + later, "commands": commands})).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            let step = match wake {
                "timer" => Value::Null,
                "child" => lab.claim("w").await,
                _ => lab.poll("w", "activity").await,
            };
            let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [4]}}));
            let asks = |task: &Value, attempt: &'static str| {
                let (lab, task, shape) = (&lab, task.clone(), shape.clone());
                async move { lab.call(&task, "local-activities/prepare", json!({"sequence": 1 + later + size, "worker_attempt_id": attempt, "descriptor": shape})).await }
            };
            let (status, attempt) = asks(&first, "first").await;
            assert_eq!(status, StatusCode::OK, "{case}: {attempt}");
            let happens = || async {
                match wake {
                    "timer" if during_attempt => tokio::time::sleep(std::time::Duration::from_millis(1500)).await,
                    "timer" | "nothing" => {}
                    "signal" => lab.signal("go").await,
                    "update" => return lab.update("set").await,
                    "cancel" => {
                        let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({})).await;
                        assert!(status.is_success(), "{case}: {body}");
                    }
                    "child" => {
                        lab.completes(&step, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
                    }
                    _ => redrive::complete_activity(&lab.app, &step).await,
                }
                Value::Null
            };
            let mut update = Value::Null;
            if during_attempt {
                update = happens().await;
            }
            let (status, body) = lab.call(&first, &format!("local-activities/{}/outcome", attempt["activity_attempt_id"].as_str().unwrap()),
                json!({"report": {"outcome": "failed", "message": "boom", "exception_type": "Flaky"}})).await;
            assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{case}: {body}");
            let paused = std::time::Instant::now();
            let next = || async {
                loop {
                    let task = lab.poll("w", "workflow").await;
                    if task.is_object() { return task }
                    assert!(paused.elapsed().as_secs() < 15, "{case}: no task: {}", lab.history().await);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            if !during_attempt {
                update = happens().await;
            }
            let mut task = next().await;
            if wake != "nothing" {
                assert!(paused.elapsed().as_secs() < 3, "{case}: only when the retry was due: {}", lab.history().await);
            }
            if wake == "cancel" {
                lab.close().await;
                continue;
            }
            if wake != "nothing" {
                let (status, early) = asks(&task, "second").await;
                assert_eq!((status, &early["reason"]), (StatusCode::CONFLICT, &json!("local_activity_retry_not_due")), "{case}: {early}");
                if wake == "update" {
                    lab.completes(&task, json!([answered(&update)])).await;
                } else {
                    assert_eq!(lab.waits(&task).await.0, StatusCode::OK, "{case}");
                }
                task = next().await;
            }
            assert!(paused.elapsed().as_secs() >= 3, "{case}: one early task is enough: {}", lab.history().await);
            let (status, second) = asks(&task, "second").await;
            assert_eq!((status, &second["attempt_number"]), (StatusCode::OK, &json!(2)), "{case}: {second}");
            assert_eq!(lab.open_tasks().await, 1, "{case}");
            lab.close().await;
        }
    }
}

/// A timer that runs out while the worker is busy with the run's first task
/// fires then, as in every later one.
#[tokio::test]
async fn a_timer_fires_during_the_first_task() {
    let (lab, first) = Lab::first(json!([])).await;
    let (status, body) = lab.call(&first, "local-activities/checkpoint",
        json!({"checkpoint_id": "step", "start_sequence": 1, "commands": [{"type": "start_timer", "delay_seconds": 1}]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, attempt) = lab.call(&first, "local-activities/prepare",
        json!({"sequence": 2, "worker_attempt_id": "first", "descriptor": prepared_local_activities::descriptor(json!({}))})).await;
    assert_eq!(status, StatusCode::OK, "{attempt}");
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let (status, body) = lab.call(&first, &format!("local-activities/{}/outcome", attempt["activity_attempt_id"].as_str().unwrap()),
        json!({"report": {"outcome": "completed", "result": envelope(Payload::Null)}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen(&lab.history().await), ["TimerFired", "ActivityCompleted"]);
    lab.close().await;
}

/// Another Server whose clock is a minute ahead made the ready task. It's the
/// run's next one all the same.
#[tokio::test]
async fn a_message_shares_the_task_of_a_faster_server() {
    let lab = Lab::with(json!(["set"]), activity()).await;
    lab.signal("go").await;
    lab.database.execute(sqlx::AssertSqlSafe(made_a_minute_ahead())).await;
    lab.update("set").await;
    assert_eq!(lab.open_tasks().await, 1, "{}", lab.history().await);
    lab.close().await;
}

/// A task that was made for a signal ends when another task applies the signal.
/// Otherwise the activity's end would share it, and it would be gone when the
/// worker waits again.
#[tokio::test]
async fn a_wake_up_counts_on_no_task_whose_message_is_applied() {
    let (lab, first) = Lab::first(json!(["set"])).await;
    let (status, body) = lab.call(&first, "local-activities/checkpoint",
        json!({"checkpoint_id": "step", "start_sequence": 1, "commands": activity()})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let step = lab.poll("w", "activity").await;
    let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [1]}}));
    let (status, attempt) = lab.call(&first, "local-activities/prepare",
        json!({"sequence": 2, "worker_attempt_id": "first", "descriptor": shape})).await;
    assert_eq!(status, StatusCode::OK, "{attempt}");
    let (status, retry) = lab.call(&first, &format!("local-activities/{}/outcome", attempt["activity_attempt_id"].as_str().unwrap()),
        json!({"report": {"outcome": "failed", "message": "boom", "exception_type": "Flaky"}})).await;
    assert_eq!(status, StatusCode::OK, "{retry}");
    lab.signal("go").await;
    lab.database.execute(sqlx::AssertSqlSafe(made_a_minute_ahead())).await;
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    let task = lab.claim("w").await;
    assert_eq!(task["task_id"], retry["created_task_ids"][0], "{task}");
    assert_eq!(lab.open_tasks().await, 1, "the signal is applied");
    redrive::complete_activity(&lab.app, &step).await;
    assert_eq!(lab.waits(&task).await.0, StatusCode::OK);
    assert!(seen(&lab.claim("w").await["history_events"]).contains(&"ActivityCompleted".to_owned()), "{}", lab.history().await);
    lab.close().await;
}

/// Not the retry's task, which is made for later.
fn made_a_minute_ahead() -> String {
    let ahead = (chrono::Utc::now() + chrono::Duration::seconds(60)).format("%Y-%m-%d %H:%M:%S%.6f");
    format!("UPDATE workflow_tasks SET available_at='{ahead}',ready_origin_at='{ahead}' WHERE status='ready' AND available_at<=created_at")
}

/// The last event that the worker got with its task.
fn given(task: &Value) -> i64 {
    task["history_events"].as_array().unwrap().last().unwrap()["sequence"].as_i64().unwrap()
}

/// `seen_through` of every message that the history shows as applied.
fn seen_through(history: &Value) -> Vec<i64> {
    history.as_array().unwrap().iter().filter(|event| matches!(event["event_type"].as_str(), Some("SignalApplied" | "UpdateApplied")))
        .map(|event| event["payload"]["seen_through"].as_i64().unwrap_or_else(|| panic!("no seen_through: {event}"))).collect()
}

/// An activity runs on, and the timer beside it is over.
fn activity_and_timer() -> Value {
    json!([activity()[0], {"type": "start_timer", "delay_seconds": 0}])
}

const WAITING: &str = "WorkflowTaskWaitingForHistory";

// `await timer; approved = false; await activity`, and an update sets
// `approved`. The task in the middle records nothing, so only its number says
// that the workflow had gone on from the timer before the update came.
#[tokio::test]
async fn a_message_says_what_the_workflow_knew_when_it_last_waited() {
    let (lab, first) = Lab::first(json!(["set"])).await;
    lab.completes(&first, activity_and_timer()).await;
    let second = lab.claim("w").await;
    assert_eq!(lab.waits(&second).await.0, StatusCode::OK);
    let update = lab.update("set").await;
    let third = lab.claim("w").await;
    assert_eq!(seen_through(&third["history_events"]), [given(&second)], "{third}");
    lab.completes(&third, json!([answered(&update)])).await;
    // An answer alone leaves the run waiting, too.
    lab.signal("go").await;
    let fourth = lab.claim("w").await;
    assert_eq!(seen_through(&fourth["history_events"]), [given(&second), given(&third)], "{fourth}");
    lab.close().await;
}

// Each of these ends a try of the task, or records something in its middle,
// while the workflow doesn't wait. What it knew before still counts.
#[tokio::test]
async fn a_task_that_didnt_leave_the_run_waiting_changes_no_number() {
    for what in ["failed", "expired after a checkpoint", "held back"] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        lab.completes(&first, activity_and_timer()).await;
        let second = lab.claim("w").await;
        match what {
            "failed" => {
                let (status, body) = lab.call(&second, "fail", json!({"failure": {"message": "a bug"}})).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            "held back" => {
                lab.signal("go").await;
                let held = lab.completes(&second, json!([completes_run()])).await;
                assert_eq!(held["run_status"], "waiting", "{held}");
            }
            _ => {
                let marker = json!({"type": "record_version_marker", "change_id": "c", "version": 1, "min_supported": 1, "max_supported": 1});
                let (status, body) = lab.call(&second, "cancellation-scopes/checkpoint",
                    json!({"checkpoint_id": "one", "start_sequence": 3, "commands": [marker]})).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                lab.database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE status='leased'").await;
            }
        }
        lab.update("set").await;
        lab.database.execute("UPDATE workflow_tasks SET available_at='2000-01-01 00:00:00' WHERE status='ready' AND task_type='workflow'").await;
        let third = lab.claim("w").await;
        let applied = seen_through(&third["history_events"]);
        assert!(!applied.is_empty() && applied.iter().all(|through| *through == given(&first)), "{what}: {applied:?} {third}");
        lab.close().await;
    }
}

#[tokio::test]
async fn a_message_in_the_first_task_says_0() {
    let (lab, first) = Lab::first(json!(["set"])).await;
    lab.signal("go").await;
    lab.completes(&first, json!([completes_run()])).await;
    assert_eq!(seen_through(&lab.claim("w").await["history_events"]), [0]);
    lab.close().await;
}

// A worker that reads history again in the middle of its task knows more than
// it was handed out with.
#[tokio::test]
async fn a_worker_says_how_far_it_read() {
    for route in ["fail", "complete"] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        lab.completes(&first, activity_and_timer()).await;
        let second = lab.claim("w").await;
        redrive::complete_activity(&lab.app, &lab.poll("w", "activity").await).await;
        let last = lab.history().await.as_array().unwrap().last().unwrap()["sequence"].as_i64().unwrap();
        assert!(last > given(&second));
        let end = async |through: i64| {
            let mut body = if route == "fail" { json!({"failure": {"type": WAITING, "message": "waiting"}}) } else { json!({"commands": condition(None)}) };
            body["history_through"] = json!(through);
            lab.call(&second, route, body).await
        };
        for wrong in [given(&second) - 1, last + 1] {
            let (status, body) = end(wrong).await;
            assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_history_through")), "{route} {wrong}: {body}");
        }
        let (status, body) = end(last).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
        lab.signal("go").await;
        assert_eq!(seen_through(&lab.claim("w").await["history_events"]), [last], "{route}");
        lab.close().await;
    }
}

// The Server ends the task itself while the cancellation waits for the
// activity to stop, and the retry of a local activity is a task of its own.
#[tokio::test]
async fn a_task_that_the_server_ends_counts() {
    let lab = Lab::with(json!(["set"]), json!([{"type": "schedule_activity", "activity_type": "act", "arguments": envelope(Payload::Array(vec![])),
        "cancellation_policy": "wait_cancellation_completed"}])).await;
    let step = lab.poll("w", "activity").await;
    assert!(step.is_object());
    let (status, body) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"reason": "stop", "cleanup_timeout_seconds": 60})).await;
    assert!(status.is_success(), "{body}");
    let second = lab.claim("w").await;
    let (status, body) = lab.call(&second, "deliver-cancellation", json!({"request_id": body["cancellation_request"]["request_id"],
        "sequence": 1, "call_kind": "activity", "history_through": given(&second)})).await;
    assert_eq!(body["reason"], "cancellation_waiting_for_activity", "{status} {body}");
    let through: i64 = super::task_retry::rows(&lab.database, "SELECT seen_through FROM workflow_runs").await;
    assert_eq!(through, given(&second));
    lab.close().await;

    let (lab, first) = Lab::first(json!(["set"])).await;
    let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [0]}}));
    let (_, prepared) = prepared_local_activities::prepare(&lab.app, &first, 1, "one", shape).await;
    // Since then, the worker has read the two records of the activity's start.
    let report = async |through: i64| prepared_local_activities::operate(&lab.app, &first, &prepared["activity_attempt_id"], "outcome",
        json!({"report": {"outcome": "failed", "message": "no"}, "history_through": through})).await;
    let (status, body) = report(given(&first) + 3).await;
    assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("invalid_history_through")), "{body}");
    let (_, retried) = report(given(&first) + 2).await;
    assert_eq!(retried["event_type"], "ActivityRetryScheduled", "{retried} {prepared}");
    lab.signal("go").await;
    assert_eq!(seen_through(&lab.claim("w").await["history_events"]), [given(&first) + 2]);
    lab.close().await;

    // The same when the next worker recovers the attempt of a lost one, and has
    // read the signal's arrival since its claim.
    let (lab, first) = Lab::first(json!(["set"])).await;
    let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [0]}}));
    let (_, prepared) = prepared_local_activities::prepare(&lab.app, &first, 1, "one", shape.clone()).await;
    prepared_local_activities::lose(&lab.database, &first, &prepared["activity_attempt_id"]).await;
    let next = lab.claim("w").await;
    lab.signal("go").await;
    let (status, body) = lab.call(&next, "local-activities/recover",
        json!({"sequence": 1, "descriptor": shape, "history_through": given(&next) + 1})).await;
    assert_eq!((status, &body["event_type"]), (StatusCode::OK, &json!("ActivityRetryScheduled")), "{body}");
    assert_eq!(seen_through(&lab.claim("w").await["history_events"]), [given(&next) + 1]);
    lab.close().await;
}

// A workflow that waits for its signals by name declares none. Two came, and
// one task takes only one of them.
#[tokio::test]
async fn a_signal_that_no_task_took_goes_to_the_next_run() {
    for ends in [json!({"type": "continue_as_new"}), completes_run()] {
        let lab = Lab::with(json!([]), json!([{"type": "open_signal_wait", "signal_name": "x"}])).await;
        lab.signal("x").await;
        lab.signal("x").await;
        let task = lab.claim("w").await;
        assert_eq!(seen(&task["history_events"]), ["signal x"], "{task}");
        lab.completes(&task, json!([ends])).await;
        let history = lab.history().await;
        let rejected: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalRejected").collect();
        if ends["type"] == "continue_as_new" {
            assert!(rejected.is_empty(), "{history}");
            let next = lab.claim("w").await;
            assert_ne!(next["run_id"], lab.run["run_id"]);
            lab.completes(&next, json!([{"type": "open_signal_wait", "signal_name": "x"}])).await;
            assert_eq!(seen(&lab.claim("w").await["history_events"]), ["signal x"]);
        } else {
            assert_eq!(rejected.len(), 1, "{history}");
            assert!(rejected[0].to_string().contains("run_closed_before_signal_applied"), "{history}");
        }
        lab.close().await;
    }
}

// The worker can't make the end of its run smaller, so what the Server writes
// for the messages that are left doesn't count towards a completion's limit.
#[tokio::test]
async fn a_run_ends_with_more_signals_than_one_completion_may_write_events() {
    let limited = |lab: &Lab| router(lab.runtime.clone().with_structural_limits(durable_workflow_server::runtime::StructuralLimits {
        history_events: Some(2), ..Default::default()
    }));
    for ends in [json!({"type": "continue_as_new"}), completes_run(), json!({"type": "fail_workflow", "message": "no"})] {
        let mut lab = Lab::with(json!([]), json!([{"type": "open_signal_wait", "signal_name": "x"}])).await;
        for _ in 0..5 {
            lab.signal("x").await;
        }
        let task = lab.claim("w").await;
        assert_eq!(seen(&task["history_events"]), ["signal x"], "{task}");
        lab.app = limited(&lab);
        lab.completes(&task, json!([ends])).await;
        if ends["type"] == "continue_as_new" {
            let next = lab.claim("w").await;
            assert_eq!(signal_ids(&next["history_events"], "SignalReceived").len(), 4, "{next}");
        } else {
            let history = lab.history().await;
            assert_eq!(history.as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalRejected").count(), 4, "{history}");
        }
        lab.close().await;
    }
    // The same for signals that the worker has and the workflow didn't take.
    let mut lab = Lab::with(json!([]), condition(None)).await;
    for _ in 0..5 {
        lab.signal("x").await;
    }
    let task = lab.claim("w").await;
    let unread = signal_ids(&task["history_events"], "SignalApplied");
    lab.app = limited(&lab);
    lab.completes(&task, continues(unread.clone())).await;
    assert_eq!(signal_ids(&lab.claim("w").await["history_events"], "SignalReceived"), unread);
    lab.close().await;
}

// The time limit passes while the worker still has the task that opened the
// wait. Its completion ends the wait itself, so the next task is there at once.
// The same goes for a timer without a delay.
#[tokio::test]
async fn a_completion_ends_the_timers_that_are_due() {
    for checkpoint in [false, true] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        let commands = if checkpoint {
            let (status, body) = lab.call(&first, "cancellation-scopes/checkpoint",
                json!({"checkpoint_id": "one", "start_sequence": 1, "commands": condition(Some(600))})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            lab.database.execute("UPDATE workflow_run_timers SET fire_at='2000-01-01 00:00:00'").await;
            activity()
        } else {
            activity_and_timer()
        };
        let completed = lab.completes(&first, commands.clone()).await;
        let history = lab.history().await;
        assert_eq!(seen(&history), ["TimerFired"], "{checkpoint}: {completed} {history}");
        let again = lab.completes(&first, commands).await;
        assert_eq!(again["reason"], "already_completed", "{again}");
        assert_eq!(lab.history().await, history, "{checkpoint}");
        assert_eq!(seen(&lab.claim("w").await["history_events"]), ["TimerFired"], "{checkpoint}");
        lab.close().await;
    }
}

// The answer to each request that ends a task can get lost. The worker sends it
// again, at once or after the next task, and neither the history nor what the
// workflow knew changes.
#[tokio::test]
async fn a_repeated_end_of_a_task_changes_nothing() {
    for end in ["complete", "fail", "deliver-cancellation", "outcome"] {
        let (lab, first) = Lab::first(json!(["set"])).await;
        let state = async || (lab.history().await, super::task_retry::rows(&lab.database, "SELECT seen_through FROM workflow_runs").await);
        let (task, body, attempt) = match end {
            "complete" => (first, json!({"commands": condition(None)}), Value::Null),
            "fail" => {
                lab.completes(&first, activity_and_timer()).await;
                (lab.claim("w").await, json!({"failure": {"type": WAITING, "message": "waiting"}}), Value::Null)
            }
            "deliver-cancellation" => {
                let mut step = activity();
                step[0]["cancellation_policy"] = json!("wait_cancellation_completed");
                lab.completes(&first, step).await;
                assert!(lab.poll("w", "activity").await.is_object());
                let (_, asked) = request(&lab.app, "POST", "/api/workflows/arrivals/cancel", json!({"reason": "stop", "cleanup_timeout_seconds": 60})).await;
                (lab.claim("w").await, json!({"request_id": asked["cancellation_request"]["request_id"], "sequence": 1, "call_kind": "activity"}), Value::Null)
            }
            _ => {
                let shape = prepared_local_activities::descriptor(json!({"retry_policy": {"max_attempts": 2, "backoff_seconds": [0]}}));
                let (_, prepared) = prepared_local_activities::prepare(&lab.app, &first, 1, "one", shape).await;
                (first, json!({"report": {"outcome": "failed", "message": "no"}}), prepared["activity_attempt_id"].clone())
            }
        };
        let send = async || {
            let (status, answer) = if attempt.is_null() { lab.call(&task, end, body.clone()).await } else {
                prepared_local_activities::operate(&lab.app, &task, &attempt, end, body.clone()).await
            };
            assert!(!status.is_server_error(), "{end}: {status} {answer}");
            (status, answer)
        };
        send().await;
        let ended: (Value, i64) = state().await;
        assert_eq!(ended.1, given(&task), "{end}: {}", ended.0);
        send().await;
        assert_eq!(state().await, ended, "{end}, sent again at once");
        if end != "deliver-cancellation" {
            lab.signal("go").await;
            let next = lab.claim("w").await;
            assert_eq!(lab.waits(&next).await.0, StatusCode::OK);
            let later: (Value, i64) = state().await;
            assert!(later.1 > ended.1, "{end}: {} {}", later.1, ended.1);
            send().await;
            assert_eq!(state().await, later, "{end}, sent again after the next task");
        }
        lab.close().await;
    }
}
