//! sdk-rust#728: a workflow starts a wait, goes on, and opens a cancellation
//! scope or starts a local activity. The checkpoint before that opens the wait.
use super::*;

struct Opened {
    app: Router,
    runtime: Runtime,
    database: TestDatabase,
    run: Value,
    task: Value,
    scope: Value,
}

async fn register(app: &Router, worker: &str) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":worker,"task_queue":"test","runtime":"rust",
        "supported_workflow_types":["echo"],"supported_activity_types":["act"],
        "capabilities":["cooperative_cancellation","prepared_local_activities"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router, worker: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":2}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

async fn call(app: &Router, task: &Value, route: &str, fields: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in fields.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, "1.20").await
}

fn first(prefix: &Value) -> Value {
    json!({"checkpoint_id":"before-scope","start_sequence":1,"commands":prefix})
}

/// The run's first task records `prefix` and opens a scope behind it.
async fn opened(prefix: Value) -> Opened {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "first").await;
    let run = start(&app, "waits").await;
    let task = claim(&app, "first").await;
    let (status, body) = call(&app, &task, "cancellation-scopes/checkpoint", first(&prefix)).await;
    assert_eq!((status, &body["next_sequence"]), (StatusCode::OK, &json!(prefix.as_array().unwrap().len() + 1)), "{body}");
    // The same request again opens no second wait.
    let (status, again) = call(&app, &task, "cancellation-scopes/checkpoint", first(&prefix)).await;
    assert_eq!((status, &again["duplicate"]), (StatusCode::OK, &json!(true)), "{again}");
    let (status, scope) = call(&app, &task, "cancellation-scopes/open", json!({"sequence":prefix.as_array().unwrap().len() + 1})).await;
    assert_eq!((status, &scope["opened"]), (StatusCode::OK, &json!(true)), "{scope}");
    Opened { app, runtime, database, run, task, scope: scope["scope_id"].clone() }
}

impl Opened {
    async fn close(self) {
        drop(self.app);
        self.runtime.close().await;
        self.database.remove().await;
    }

    async fn history(&self) -> Vec<Value> {
        run_history(&self.app, &self.run["workflow_id"], &self.run["run_id"]).await.as_array().unwrap().clone()
    }

    async fn of(&self, kind: &str) -> Vec<Value> {
        self.history().await.into_iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
    }

    async fn signal(&self) {
        let (status, body) = request(&self.app, "POST", "/api/workflows/waits/signal/go", json!({"input":envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }

    /// Reports that the workflow only waits. A completion needs a command.
    async fn stand_still(&self, task: &Value) -> (StatusCode, Value) {
        let (status, body) = call(&self.app, task, "fail",
            json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
        (status, body["outcome"].clone())
    }

    async fn finish(&self, task: &Value, mut commands: Value) {
        commands.as_array_mut().unwrap().push(json!({"type":"complete_workflow","result":envelope(Payload::Null)}));
        let (status, body) = finish_task(&self.app, task, commands).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
    }
}

fn signal_wait() -> Value {
    json!([{"type":"open_signal_wait","signal_name":"go"}])
}

fn condition(limit: Value) -> Value {
    json!([{"type":"open_condition_wait","condition_key":"ready","timeout_seconds":limit}])
}

fn in_scope(scope: &Value) -> Value {
    json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![])),"cancellation_scope_id":scope}])
}

#[tokio::test]
async fn a_scope_opens_behind_an_open_signal_wait() {
    let run = opened(signal_wait()).await;
    assert_eq!(run.stand_still(&run.task).await, (StatusCode::OK, json!("waiting_for_history")));
    assert!(claim(&run.app, "first").await.is_null(), "nothing has happened yet");
    let kinds: Vec<_> = run.history().await.iter().map(|event| event["event_type"].clone()).collect();
    assert!(kinds.ends_with(&[json!("SignalWaitOpened"), json!("CancellationScopeOpened")]), "{kinds:?}");
    run.signal().await;
    let next = claim(&run.app, "first").await;
    assert_eq!(applied_wait(&next), run.of("SignalWaitOpened").await[0]["signal_wait_id"], "{next}");
    run.finish(&next, json!([])).await;
    run.close().await;
}

#[tokio::test]
async fn a_scope_opens_behind_an_open_condition_wait() {
    let run = opened(condition(json!(600))).await;
    assert_eq!(run.stand_still(&run.task).await, (StatusCode::OK, json!("waiting_for_history")));
    run.signal().await;
    let next = claim(&run.app, "first").await;
    run.finish(&next, json!([{"type":"resolve_condition_wait","sequence":1}])).await;
    assert_eq!(run.of("ConditionWaitSatisfied").await[0]["sequence"], 1);
    // The time limit ends with the wait.
    assert_eq!(run.of("TimerCancelled").await.len(), 1);
    run.close().await;
}

/// The condition can become true in the task that opened it: the completion ends the wait.
#[tokio::test]
async fn the_completion_ends_a_condition_that_the_checkpoint_opened() {
    let run = opened(condition(json!(600))).await;
    run.finish(&run.task, json!([{"type":"resolve_condition_wait","sequence":1}])).await;
    let history = run.history().await;
    let at = |kind: &str| history.iter().position(|event| event["event_type"] == kind).unwrap_or_else(|| panic!("{kind} {history:?}"));
    assert!(at("ConditionWaitOpened") < at("CancellationScopeOpened") && at("CancellationScopeOpened") < at("ConditionWaitSatisfied"));
    run.close().await;
}

/// The stream itself goes with the completion, as before.
#[tokio::test]
async fn a_scope_opens_behind_a_wait_for_a_message_of_a_stream() {
    let run = opened(condition(Value::Null)).await;
    let mut body = completion(&run.task, in_scope(&run.scope));
    body["message_stream_waits"] = json!([{"stream_name":"orders","after_position":0}]);
    let (status, body) = request_protocol(&run.app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", run.task["task_id"].as_str().unwrap()),
        body, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&run.app, "POST", "/api/workflows/waits/message-streams/orders/messages", json!({"message_id":"m1","input":[1]})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let next = claim(&run.app, "first").await;
    assert!(!applied_signal(&next).is_null(), "{next}");
    run.finish(&next, json!([{"type":"resolve_condition_wait","sequence":1}])).await;
    run.close().await;
}

/// What a wait gets between the checkpoint and the completion wakes the run.
#[tokio::test]
async fn a_signal_during_the_task_reaches_the_wait_of_its_checkpoint() {
    for prefix in [signal_wait(), condition(json!(600))] {
        let run = opened(prefix.clone()).await;
        run.signal().await;
        let (status, body) = finish_task(&run.app, &run.task, in_scope(&run.scope)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let next = claim(&run.app, "first").await;
        assert_eq!(applied(&next).len(), 1, "{prefix} {next}");
        assert_eq!(run.stand_still(&next).await, (StatusCode::OK, json!("waiting_for_history")));
        assert_eq!(run.of("SignalApplied").await.len(), 1);
        run.close().await;
    }
}

/// A signal from before the wait goes to it at once.
#[tokio::test]
async fn a_wait_in_a_checkpoint_takes_a_signal_that_came_before() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "first").await;
    let run = start(&app, "waits").await;
    let task = claim(&app, "first").await;
    let run = Opened { app, runtime, database, run, task, scope: Value::Null };
    run.signal().await;
    let (status, body) = call(&run.app, &run.task, "cancellation-scopes/checkpoint", first(&signal_wait())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&run.app, &run.task, "cancellation-scopes/open", json!({"sequence":2})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(run.stand_still(&run.task).await, (StatusCode::OK, json!("waiting_for_history")));
    let next = claim(&run.app, "first").await;
    assert_eq!(applied_wait(&next), run.of("SignalWaitOpened").await[0]["signal_wait_id"], "{next}");
    run.finish(&next, json!([])).await;
    run.close().await;
}

#[tokio::test]
async fn the_time_limit_of_a_wait_starts_with_the_checkpoint() {
    for prefix in [json!([{"type":"open_signal_wait","signal_name":"go","timeout_seconds":1}]), condition(json!(1))] {
        let run = opened(prefix.clone()).await;
        assert_eq!(run.of("TimerScheduled").await.len(), 1, "{prefix}");
        // It ends while the task still runs. The run hears of it afterwards.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert_eq!(run.stand_still(&run.task).await, (StatusCode::OK, json!("waiting_for_history")));
        let next = claim(&run.app, "first").await;
        assert!(next["task_id"].is_string(), "the end of the time limit wakes the run: {prefix}");
        assert_eq!(run.of("TimerFired").await.len(), 1, "{prefix}");
        run.finish(&next, json!([])).await;
        run.close().await;
    }
}

/// The wait and the scope stay when the worker is lost, and the next one goes on behind them.
#[tokio::test]
async fn a_lost_worker_leaves_the_wait_of_its_checkpoint() {
    let run = opened(signal_wait()).await;
    run.database.execute("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00' WHERE status='leased'").await;
    register(&run.app, "second").await;
    let again = claim(&run.app, "second").await;
    let kinds: Vec<_> = again["history_events"].as_array().unwrap().iter().map(|event| event["event_type"].clone()).collect();
    assert!(kinds.ends_with(&[json!("SignalWaitOpened"), json!("CancellationScopeOpened")]), "{kinds:?}");
    assert_eq!(run.stand_still(&run.task).await.0, StatusCode::CONFLICT);
    assert_eq!(run.stand_still(&again).await, (StatusCode::OK, json!("waiting_for_history")));
    run.signal().await;
    let next = claim(&run.app, "second").await;
    assert_eq!(applied_wait(&next), run.of("SignalWaitOpened").await[0]["signal_wait_id"], "{next}");
    run.finish(&next, json!([])).await;
    run.close().await;
}

/// Until the workflow has a requested cancellation, a checkpoint starts nothing new.
#[tokio::test]
async fn a_checkpoint_opens_no_wait_after_a_cancellation_request() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "first").await;
    let run = start(&app, "waits").await;
    let task = claim(&app, "first").await;
    let run = Opened { app, runtime, database, run, task, scope: Value::Null };
    let (status, body) = request(&run.app, "POST", "/api/workflows/waits/cancel", json!({"cleanup_timeout_seconds":60})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let (status, body) = call(&run.app, &run.task, "cancellation-scopes/checkpoint", first(&signal_wait())).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_requested")), "{body}");
    assert!(run.of("SignalWaitOpened").await.is_empty());
    run.close().await;
}

/// A local activity behind an open wait has the same checkpoint before it.
#[tokio::test]
async fn a_local_activity_starts_behind_an_open_wait() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register(&app, "first").await;
    let run = start(&app, "waits").await;
    let task = claim(&app, "first").await;
    let run = Opened { app, runtime, database, run, task, scope: Value::Null };
    let (status, body) = call(&run.app, &run.task, "local-activities/checkpoint", first(&signal_wait())).await;
    assert_eq!((status, &body["next_sequence"]), (StatusCode::OK, &json!(2)), "{body}");
    let (status, prepared) = prepared_local_activities::prepare(&run.app, &run.task, 2, "callback",
        prepared_local_activities::descriptor(json!({"start_to_close_timeout":60}))).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, body) = prepared_local_activities::operate(&run.app, &run.task, &prepared["activity_attempt_id"], "outcome",
        json!({"report":{"outcome":"completed","result":envelope(Payload::Null)}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    run.signal().await;
    assert_eq!(run.stand_still(&run.task).await, (StatusCode::OK, json!("waiting_for_history")));
    let next = claim(&run.app, "first").await;
    assert_eq!(applied_wait(&next), run.of("SignalWaitOpened").await[0]["signal_wait_id"], "{next}");
    run.finish(&next, json!([])).await;
    run.close().await;
}
