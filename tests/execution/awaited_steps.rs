//! Server #2215: a run's cancellation ends every step that the workflow
//! awaits, also if they aren't one group. TypeScript's `Promise.all` over plain
//! steps awaits them that way.
use super::*;

/// A run that was cancelled while it awaited `steps`, and its worker's claim.
struct Cancelled {
    app: Router,
    runtime: Runtime,
    database: TestDatabase,
    run: Value,
    task: Value,
    request_id: Value,
}

impl Cancelled {
    async fn close(self) {
        drop(self.app);
        self.runtime.close().await;
        self.database.remove().await;
    }

    async fn deliver(&self, boundary: Value) -> (StatusCode, Value) {
        deliver(&self.app, &self.task, &self.request_id, boundary).await
    }

    /// What history has behind the request, each with its step.
    async fn behind_request(&self) -> Vec<(String, Value)> {
        let history = run_history(&self.app, &self.run["workflow_id"], &self.run["run_id"]).await;
        history.as_array().unwrap().iter()
            .skip_while(|event| event["event_type"] != "CooperativeCancellationRequested").skip(1)
            .map(|event| (event["event_type"].as_str().unwrap().to_owned(), event["payload"]["sequence"].clone())).collect()
    }

    async fn delivery(&self) -> Value {
        let history = run_history(&self.app, &self.run["workflow_id"], &self.run["run_id"]).await;
        history.as_array().unwrap().iter().find(|event| event["event_type"] == "CooperativeCancellationDelivered")
            .unwrap_or_else(|| panic!("{history}"))["payload"].clone()
    }

    async fn complete(&self, commands: Value) -> (StatusCode, Value) {
        finish_task(&self.app, &self.task, commands).await
    }
}

async fn deliver(app: &Router, task: &Value, request_id: &Value, boundary: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"], "request_id": request_id});
    for (field, value) in boundary.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()), body, "1.20").await
}

/// A run that awaits `steps`.
struct Waiting {
    app: Router,
    runtime: Runtime,
    database: TestDatabase,
    run: Value,
}

async fn waiting(steps: Value) -> Waiting {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test",
        "runtime":"typescript","supported_workflow_types":["echo","child"],"supported_activity_types":["act"],
        "capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "awaited").await;
    let first = cooperative_poll(&app, "workflow").await;
    let (status, body) = finish_task(&app, &first, steps).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Waiting { app, runtime, database, run }
}

impl Waiting {
    async fn cancel(self) -> Cancelled {
        self.cancel_and(async || ()).await
    }

    /// Cancels the run, lets `after` happen and claims the workflow task.
    async fn cancel_and(self, after: impl AsyncFnOnce()) -> Cancelled {
        let Self { app, runtime, database, run } = self;
        let (status, body) = request(&app, "POST", "/api/workflows/awaited/cancel", json!({"reason":"stop","cleanup_timeout_seconds":60})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let request_id = body["cancellation_request"]["request_id"].clone();
        after().await;
        let task = cooperative_poll(&app, "workflow").await;
        assert_eq!(task["cancellation_request"]["request_id"], request_id, "{task}");
        Cancelled { app, runtime, database, run, task, request_id }
    }
}

fn activity() -> Value {
    json!({"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))})
}

fn activity_with(policy: &str) -> Value {
    let mut command = activity();
    command["cancellation_policy"] = json!(policy);
    command["start_to_close_timeout"] = json!(300);
    command["schedule_to_close_timeout"] = json!(600);
    command
}

fn timer() -> Value {
    json!({"type":"start_timer","delay_seconds":3600})
}

fn child() -> Value {
    let mut command = child_command(1);
    command["queue"] = json!("child-queue");
    command["cancellation_policy"] = json!("try_cancel");
    command["parent_close_policy"] = json!("request_cancellation");
    command
}

fn in_group(mut command: Value, base: i64, index: i64) -> Value {
    let group = json!({"parallel_group_id":format!("parallel-calls:{base}:2"),"parallel_group_kind":"mixed","parallel_group_base_sequence":base,
        "parallel_group_size":2,"parallel_group_index":index});
    for (field, value) in group.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([group]);
    command
}

async fn complete_activity(app: &Router, task: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],"result":envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn steps(events: &[(&str, i64)]) -> Vec<(String, Value)> {
    events.iter().map(|(kind, sequence)| ((*kind).to_owned(), json!(sequence))).collect()
}

#[tokio::test]
async fn every_awaited_step_ends_with_the_delivery() {
    let run = waiting(json!([activity(), timer(), child(), {"type":"open_signal_wait","signal_name":"go","timeout_seconds":600},
        {"type":"open_condition_wait","condition_key":"ready","timeout_seconds":600}, activity(), activity()])).await.cancel().await;
    let (status, body) = run.deliver(json!({"sequence":1,"call_kind":"activity","awaited":[1,2,3,4,5,6]})).await;
    assert_eq!((status, &body["delivered"], &body["sequence"]), (StatusCode::OK, &json!(true), &json!(1)), "{body}");
    // The seventh step isn't awaited, so it goes on.
    let mut events = run.behind_request().await;
    events.retain(|(kind, _)| !kind.starts_with("Child"));
    assert_eq!(events, steps(&[("ActivityCancelled", 1), ("TimerCancelled", 2), ("TimerCancelled", 4), ("TimerCancelled", 5),
        ("ActivityCancelled", 6), ("CooperativeCancellationDelivered", 1)]));
    assert!(run.behind_request().await.contains(&("ChildCancellationRequested".to_owned(), json!(3))), "{:?}", run.behind_request().await);
    assert_eq!(run.delivery().await["awaited"], json!([1, 2, 3, 4, 5, 6]));

    // The old waits are over: the signal goes to the wait that the cleanup opens.
    let (status, body) = run.complete(json!([{"type":"open_signal_wait","signal_name":"go"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&run.app, "POST", "/api/workflows/awaited/signal/go", json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let next = cooperative_poll(&run.app, "workflow").await;
    let waits: Vec<_> = next["history_events"].as_array().unwrap().iter().filter(|event| event["event_type"] == "SignalWaitOpened").collect();
    assert_eq!(waits.len(), 2, "{next}");
    assert_eq!(applied_wait(&next), waits[1]["payload"]["signal_wait_id"], "{next}");
    let (status, body) = finish_task(&run.app, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, closed) = request(&run.app, "GET", "/api/workflows/awaited", Value::Null).await;
    assert_eq!(closed["status"], "cancelled", "{closed}");
    run.close().await;
}

#[tokio::test]
async fn a_group_and_steps_that_stand_apart_end_together() {
    let run = waiting(json!([timer(), activity(), in_group(activity(), 3, 0), in_group(timer(), 3, 1), timer()])).await.cancel().await;
    let (status, body) = run.deliver(json!({"sequence":3,"call_kind":"parallel","sequence_span":2,"awaited":[1,3,4,5]})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    assert_eq!(run.behind_request().await, steps(&[("TimerCancelled", 1), ("ActivityCancelled", 3), ("TimerCancelled", 4), ("TimerCancelled", 5),
        ("CooperativeCancellationDelivered", 3)]));
    run.close().await;
}

#[tokio::test]
async fn the_step_of_a_delivery_that_was_not_sent_yet_is_not_awaited() {
    let run = waiting(json!([timer(), timer()])).await.cancel().await;
    let (status, body) = run.deliver(json!({"sequence":3,"call_kind":"activity","awaited":[1,2]})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    assert_eq!(run.behind_request().await, steps(&[("TimerCancelled", 1), ("TimerCancelled", 2), ("CooperativeCancellationDelivered", 3)]));
    run.close().await;
}

/// Each step by its own policy: the delivery waits for the first one to stop,
/// and leaves the second one alone.
#[tokio::test]
async fn awaited_steps_end_by_their_own_policies() {
    let mut independent = activity_with("abandon");
    independent["queue"] = json!("elsewhere");
    let run = waiting(json!([activity_with("wait_cancellation_completed"), independent, timer()])).await;
    let running = cooperative_poll(&run.app, "activity").await;
    assert_eq!(running["activity_type"], "act", "{running}");
    let run = run.cancel().await;
    let awaited = json!({"sequence":1,"call_kind":"activity","awaited":[1,2,3]});
    let (status, held) = run.deliver(awaited.clone()).await;
    assert_eq!((status, &held["delivered"], &held["reason"]), (StatusCode::OK, &json!(false), &json!("cancellation_waiting_for_activity")), "{held}");
    assert_eq!(run.behind_request().await, steps(&[("ActivityCancelled", 1), ("TimerCancelled", 3)]));
    assert!(cooperative_poll(&run.app, "workflow").await.is_null());

    let (status, ack) = request_protocol(&run.app, "POST", &format!("/api/worker/activity-tasks/{}/acknowledge-cancellation", running["task_id"].as_str().unwrap()),
        json!({"lease_owner":running["lease_owner"],"activity_attempt_id":running["activity_attempt_id"],"request_id":run.request_id}), "1.20").await;
    assert_eq!((status, &ack["acknowledged"]), (StatusCode::OK, &json!(true)), "{ack}");
    let next = cooperative_poll(&run.app, "workflow").await;
    let (status, body) = deliver(&run.app, &next, &run.request_id, awaited).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let events = run.behind_request().await;
    assert_eq!(events.iter().filter(|(kind, _)| kind == "TimerCancelled").count(), 1, "{events:?}");
    assert!(!events.contains(&("ActivityCancelled".to_owned(), json!(2))), "{events:?}");
    run.close().await;
}

#[tokio::test]
async fn an_awaited_step_can_end_between_the_request_and_the_delivery() {
    let run = waiting(json!([activity(), timer()])).await;
    let running = cooperative_poll(&run.app, "activity").await;
    let app = run.app.clone();
    let run = run.cancel_and(async || complete_activity(&app, &running).await).await;
    drop(app);
    let (status, body) = run.deliver(json!({"sequence":1,"call_kind":"activity","awaited":[1,2]})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    let events = run.behind_request().await;
    assert_eq!(events, steps(&[("ActivityCompleted", 1), ("TimerCancelled", 2), ("CooperativeCancellationDelivered", 1)]));
    run.close().await;
}

/// In a group, a member that had ended stays, while another one is open. A
/// plain step that had ended isn't awaited any more.
#[tokio::test]
async fn a_step_that_ended_before_the_request_is_only_awaited_in_its_group() {
    let ended = async |steps: Value| {
        let run = waiting(steps).await;
        let running = cooperative_poll(&run.app, "activity").await;
        complete_activity(&run.app, &running).await;
        run.cancel().await
    };
    let run = ended(json!([in_group(activity(), 1, 0), in_group(timer(), 1, 1), timer()])).await;
    let (status, body) = run.deliver(json!({"sequence":1,"call_kind":"parallel","sequence_span":2,"awaited":[1,2,3]})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    run.close().await;

    let run = ended(json!([activity(), timer(), timer()])).await;
    let (status, body) = run.deliver(json!({"sequence":2,"call_kind":"timer","awaited":[1,2,3]})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_not_eligible")), "{body}");
    let (status, body) = run.deliver(json!({"sequence":2,"call_kind":"timer","awaited":[2,3]})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
    run.close().await;
}

#[tokio::test]
async fn a_wrong_list_is_refused_and_records_nothing() {
    let run = waiting(json!([timer(), timer(), {"type":"record_side_effect","result":envelope(Payload::Null)}])).await.cancel().await;
    let long: Vec<i64> = (1..=10001).collect();
    for (awaited, status, reason) in [
        (json!([2, 1]), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!([1, 1]), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!([0, 1]), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!([]), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!(["1"]), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!(1), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!(long), StatusCode::UNPROCESSABLE_ENTITY, "invalid_cancellation_delivery"),
        (json!([2]), StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch"),
        // A side effect is no step that a workflow waits for.
        (json!([1, 3]), StatusCode::CONFLICT, "cancellation_delivery_shape_mismatch"),
        (json!([1, 4]), StatusCode::CONFLICT, "cancellation_delivery_sequence_mismatch"),
    ] {
        let deliver = run.deliver(json!({"sequence":1,"call_kind":"timer","awaited":awaited}));
        let refused = if status == StatusCode::CONFLICT { deliver.await } else { published_schemas::refusing("a list that isn't valid", deliver).await };
        assert_eq!((refused.0, &refused.1["reason"]), (status, &json!(reason)), "{}", refused.1);
    }
    assert_eq!(run.behind_request().await, []);
    run.close().await;
}

/// A cancellation scope has its own delivery.
#[tokio::test]
async fn a_step_of_a_scope_is_not_awaited_at_the_runs_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test",
        "runtime":"typescript","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    start(&app, "awaited").await;
    let first = cooperative_poll(&app, "workflow").await;
    let (status, opened) = request_protocol(&app, "POST", &format!("/api/worker/workflow-tasks/{}/cancellation-scopes/open", first["task_id"].as_str().unwrap()),
        json!({"lease_owner":first["lease_owner"],"workflow_task_attempt":first["workflow_task_attempt"],"sequence":1,"parent_scope_id":"root"}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    let mut scoped = timer();
    scoped["cancellation_scope_id"] = opened["scope_id"].clone();
    let (status, body) = finish_task(&app, &first, json!([timer(), scoped])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, accepted) = request(&app, "POST", "/api/workflows/awaited/cancel", json!({"cleanup_timeout_seconds":60})).await;
    let task = cooperative_poll(&app, "workflow").await;
    let request_id = &accepted["cancellation_request"]["request_id"];
    let (status, body) = deliver(&app, &task, request_id, json!({"sequence":2,"call_kind":"timer","awaited":[2,3]})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_requires_scope")), "{body}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_repeated_delivery_names_the_same_steps() {
    let run = waiting(json!([timer(), timer(), timer()])).await.cancel().await;
    let awaited = |steps: Value| json!({"sequence":1,"call_kind":"timer","awaited":steps});
    let first = run.deliver(awaited(json!([1, 2]))).await;
    assert_eq!((first.0, &first.1["delivered"]), (StatusCode::OK, &json!(true)), "{}", first.1);
    assert_eq!(run.deliver(awaited(json!([1, 2]))).await, first);
    for other in [awaited(json!([1, 2, 3])), awaited(json!([1])), json!({"sequence":1,"call_kind":"timer"})] {
        let (status, body) = run.deliver(other).await;
        assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_mismatch")), "{body}");
    }
    let (status, body) = run.complete(json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    run.close().await;
}

/// The SDKs before this field name one step, and history looks as before.
#[tokio::test]
async fn without_the_list_only_the_named_step_ends() {
    let run = waiting(json!([timer(), timer()])).await.cancel().await;
    let first = run.deliver(json!({"sequence":1,"call_kind":"timer"})).await;
    assert_eq!((first.0, &first.1["delivered"]), (StatusCode::OK, &json!(true)), "{}", first.1);
    assert_eq!(run.behind_request().await, steps(&[("TimerCancelled", 1), ("CooperativeCancellationDelivered", 1)]));
    assert_eq!(run.delivery().await.get("awaited"), None);
    let (status, body) = run.deliver(json!({"sequence":1,"call_kind":"timer","awaited":[1, 2]})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_mismatch")), "{body}");
    assert_eq!(run.deliver(json!({"sequence":1,"call_kind":"timer","awaited":null})).await, first);
    run.close().await;
}
