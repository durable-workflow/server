//! A local activity runs only after what stands before it is recorded, so that
//! nothing can end differently meanwhile and make it run again
//! (sdk-typescript#272). So a checkpoint takes every step that doesn't close the
//! run, and what such a step asks for afterwards comes when its task ends.
use super::scope_execution::{PROTOCOL, activity_poll, cancel, claim, claim_soon, complete, events_of, open_scope, requested, task_call, timer};
use super::service_call_cancellation::{billing_catalog, call_command};
use super::*;

const STEPS: [&str; 5] = ["scope", "selection", "signal", "service", "child"];

/// Member `index` of the race of two steps at `base`.
fn racer(base: i64, index: i64, key: &str, kind: &str, mut command: Value) -> Value {
    let member = json!({"parallel_group_id": format!("select-calls:{base}:2"), "parallel_group_kind": "mixed", "parallel_group_mode": "select",
        "parallel_group_base_sequence": base, "parallel_group_size": 2, "parallel_group_index": index, "selection_member_key": key,
        "selection_member_index": index, "selection_member_base_sequence": base + index, "selection_member_size": 1, "selection_member_kind": kind});
    command.as_object_mut().unwrap().extend(member.as_object().unwrap().clone());
    command["parallel_group_path"] = json!([member]);
    command
}

fn plain(command: &str, fields: Value) -> Value {
    let mut command = json!({"type": command});
    command.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
    command
}

fn no_arguments() -> Value {
    envelope(Payload::Array(vec![]))
}

async fn workers(app: &Router) {
    for (worker, queue, workflows) in [("scope-worker", "test", json!(["echo"])), ("child-worker", "kids", json!(["child"]))] {
        let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": worker, "task_queue": queue,
            "runtime": "php", "supported_workflow_types": workflows, "supported_activity_types": ["act"],
            "capabilities": ["cooperative_cancellation", "local_activities", "prepared_local_activities"]}), PROTOCOL).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
}

/// A run whose task goes on behind a race that a condition should win: a child
/// is the other member. Returns the run, the task and the step to checkpoint.
async fn racing(app: &Router, id: &str, step: &str) -> (Value, Value, Value) {
    let run = start(app, id).await;
    let task = claim(app, "scope-worker", "test").await;
    let scope = open_scope(app, &task, 1, "root").await;
    let quick = plain("schedule_activity", json!({"activity_type": "act", "queue": "test", "arguments": no_arguments()}));
    let limit = plain("start_timer", json!({"delay_seconds": 3600}));
    let (status, body) = complete(app, &task, json!([timer(&scope), racer(3, 0, "quick", "activity", quick), racer(3, 1, "limit", "timer", limit)])).await;
    assert_eq!(status, StatusCode::OK, "{id}: {body}");
    let quick = activity_poll(app).await;
    let (status, body) = request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", quick["task_id"].as_str().unwrap()),
        json!({"lease_owner": quick["lease_owner"], "activity_attempt_id": quick["activity_attempt_id"], "result": envelope(Payload::Null)}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{id}: {body}");
    let task = claim(app, "scope-worker", "test").await;
    let child = plain("start_child_workflow", json!({"workflow_type": "child", "queue": "kids", "arguments": no_arguments()}));
    let gone = plain("open_condition_wait", json!({"condition_key": "gone", "condition_definition_fingerprint": format!("sha256:{}", "a".repeat(64))}));
    let (status, body) = complete(app, &task, json!([racer(5, 0, "child", "child", child), racer(5, 1, "gone", "condition", gone)])).await;
    assert_eq!(status, StatusCode::OK, "{id}: {body}");
    let (status, body) = request(app, "POST", &format!("/api/workflows/{id}/signal/go"), json!([])).await;
    assert!(status.is_success(), "{id}: {body}");
    let task = claim(app, "scope-worker", "test").await;
    assert!(task.is_object(), "{id}: the signal gives a task");
    let history = run_history(app, &run["workflow_id"], &run["run_id"]).await;
    let limit = events_of(&history, "TimerScheduled").into_iter().find(|event| event["payload"]["sequence"] == 4).unwrap()["payload"].clone();
    let command = match step {
        "scope" => cancel(&scope),
        "selection" => json!({"type": "cancel_selection_operation", "selection_group_id": "select-calls:3:2", "member_key": "limit", "member_index": 1,
            "member_base_sequence": 4, "member_size": 1, "operation_kind": "timer", "operation_identity": limit["timer_id"]}),
        "signal" => plain("signal_external_workflow", json!({"workflow_id": "listener", "signal_name": "poke", "arguments": no_arguments()})),
        // A call that the workflow goes on behind as soon as it's accepted.
        "service" => {
            let mut call = call_command("plain", id);
            call["wait_for"] = json!("accepted");
            call
        }
        _ => plain("start_child_workflow", json!({"workflow_type": "child", "queue": "other", "arguments": no_arguments(), "await": "started"})),
    };
    (run, task, command)
}

/// The workflow that gets the signals.
async fn listener(app: &Router) {
    let (status, body) = request(app, "POST", "/api/workflows", json!({"workflow_id": "listener", "workflow_type": "echo", "task_queue": "elsewhere",
        "input": envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn end_child(app: &Router) {
    let child = claim(app, "child-worker", "kids").await;
    let (status, body) = complete(app, &child, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn charged() -> Value {
    json!({"type": "record_local_activity", "activity_type": "charge", "arguments": no_arguments(), "result": envelope(Payload::Null), "outcome": "completed",
        "attempts": [{"attempt_id": "charge-1", "attempt_number": 1, "outcome": "completed", "duration_ms": 5}]})
}

/// The event that shows that the step was carried out, and how often.
fn carried_out(history: &Value, step: &str) -> usize {
    let kind = match step {
        "scope" => "ScopeCancellationRequested",
        "selection" => "SelectionOperationCancelled",
        "signal" => "ExternalSignalRequested",
        "service" => "ServiceCallStarted",
        _ => return events_of(history, "ChildWorkflowScheduled").iter().filter(|event| event["payload"]["sequence"] == 7).count(),
    };
    events_of(history, kind).len()
}

#[tokio::test]
async fn a_local_activity_behind_a_recorded_step_runs_once() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    billing_catalog(&app).await;
    listener(&app).await;
    for step in STEPS {
        let id = format!("once-{step}");
        let (run, task, command) = racing(&app, &id, step).await;
        let prefix = json!({"checkpoint_id": "before", "start_sequence": 7, "commands": [command, {"type": "resolve_condition_wait", "sequence": 6}]});
        for duplicate in [false, true] {
            let (status, receipt) = task_call(&app, &task, "cancellation-scopes/checkpoint", prefix.clone()).await;
            assert_eq!((status, &receipt["duplicate"]), (StatusCode::OK, &json!(duplicate)), "{id}: {receipt}");
            assert_eq!(receipt["next_sequence"], if step == "selection" { 7 } else { 8 }, "{id}: {receipt}");
        }
        // The activity runs now, and the race is over already.
        end_child(&app).await;
        let (status, body) = complete(&app, &task, json!([charged(), {"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{id}: {body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!((carried_out(&history, step), events_of(&history, "ConditionWaitSatisfied").len()), (1, 1), "{id}: {history}");
        let charges = events_of(&history, "ActivityCompleted").iter().filter(|event| event["payload"]["activity_type"] == "charge").count();
        assert_eq!(charges, 1, "{id}: {history}");
    }
}

// A checkpoint has the limit of the completion whose commands it carries, not
// that of one payload.
#[tokio::test]
async fn a_checkpoint_takes_several_large_results() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    let result = envelope(Payload::String("x".repeat(1_200_000)));
    let side_effect = json!({"type": "record_side_effect", "result": result});
    let mut finished = [charged(), charged()];
    for (index, step) in finished.iter_mut().enumerate() {
        step["result"] = result.clone();
        step["attempts"][0]["attempt_id"] = json!(format!("large-{index}"));
    }
    // Finished local activities stand only in a scope's checkpoint.
    for (route, commands, event) in [("cancellation-scopes/checkpoint", json!(finished), "ActivityCompleted"),
        ("local-activities/checkpoint", json!([side_effect, side_effect]), "SideEffectRecorded")]
    {
        let id = format!("large-{event}");
        let started = start(&app, &id).await;
        let task = claim(&app, "scope-worker", "test").await;
        let (status, receipt) = task_call(&app, &task, route, json!({"checkpoint_id": "results", "start_sequence": 1, "commands": commands})).await;
        assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(3)), "{id}: {receipt}");
        let (status, body) = complete(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
        assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{id}: {body}");
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(events_of(&history, event).len(), 2, "{id}");
    }
}

// The next task comes as if the completion itself had the step. After the end
// of a race's loser none comes, because nothing is new for the workflow.
#[tokio::test]
async fn the_task_behind_a_checkpointed_step_comes_with_the_end_of_its_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    billing_catalog(&app).await;
    listener(&app).await;
    for step in STEPS {
        for (route, waits) in [("cancellation-scopes/checkpoint", false), ("cancellation-scopes/checkpoint", true), ("local-activities/checkpoint", false)] {
            let id = format!("next-{step}-{}-{waits}", route.split('/').next().unwrap());
            let (_, task, command) = racing(&app, &id, step).await;
            // A second checkpoint keeps what the first one asked for.
            let mut next = 7;
            for (name, commands) in [("first", json!([command])), ("second", json!([{"type": "record_side_effect", "result": envelope(Payload::Null)}]))] {
                let (status, receipt) = task_call(&app, &task, route, json!({"checkpoint_id": name, "start_sequence": next, "commands": commands})).await;
                assert_eq!(status, StatusCode::OK, "{id}: {receipt}");
                next = receipt["next_sequence"].as_i64().unwrap();
            }
            assert!(claim(&app, "scope-worker", "test").await.is_null(), "{id}: the claim goes on");
            let (status, body) = if waits {
                task_call(&app, &task, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await
            } else {
                complete(&app, &task, json!([{"type": "open_signal_wait", "signal_name": "later"}])).await
            };
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
            let following = claim(&app, "scope-worker", "test").await;
            assert_eq!(following.is_object(), step != "selection", "{id}: {following}");
            if following.is_object() {
                let (status, body) = task_call(&app, &following, "fail", json!({"failure": {"type": "WorkflowTaskWaitingForHistory", "message": "waiting"}})).await;
                assert_eq!(status, StatusCode::OK, "{id}: {body}");
                assert!(claim(&app, "scope-worker", "test").await.is_null(), "{id}: one task, not one after another");
            }
            end_child(&app).await;
            let last = claim(&app, "scope-worker", "test").await;
            let (status, body) = complete(&app, &last, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
        }
    }
}

// The next attempt reads what the lost one recorded, so its end asks for no
// further task.
#[tokio::test]
async fn a_new_attempt_has_the_checkpointed_outcome_in_its_history() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    listener(&app).await;
    let (run, task, command) = racing(&app, "lost", "signal").await;
    let (status, receipt) = task_call(&app, &task, "cancellation-scopes/checkpoint",
        json!({"checkpoint_id": "before", "start_sequence": 7, "commands": [command]})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (status, body) = task_call(&app, &task, "fail", json!({"failure": {"type": "RuntimeError", "message": "the worker stopped"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = claim_soon(&app).await;
    assert_eq!((events_of(&task["history_events"], "ExternalSignalRequested").len(), &task["workflow_task_attempt"]), (1, &json!(2)), "{task}");
    let (status, body) = complete(&app, &task, json!([{"type": "open_signal_wait", "signal_name": "later"}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "{}", run["run_id"]);
}

// A second scope is cancelled at once in a cancelled scope, which the same task
// has to deliver afterwards (sdk-typescript#269).
#[tokio::test]
async fn a_scope_in_a_cancelled_scope_is_cancelled_before_the_outer_delivery() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    workers(&app).await;
    let run = start(&app, "both").await;
    let task = claim(&app, "scope-worker", "test").await;
    let outer = open_scope(&app, &task, 1, "root").await;
    let (status, body) = complete(&app, &task, json!([cancel(&outer)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request_id = requested(&run_history(&app, &run["workflow_id"], &run["run_id"]).await)["request_id"].clone();
    let task = claim(&app, "scope-worker", "test").await;
    let inner = open_scope(&app, &task, 3, &outer).await;
    let (status, receipt) = task_call(&app, &task, "cancellation-scopes/checkpoint",
        json!({"checkpoint_id": "inner", "start_sequence": 4, "commands": [cancel(&inner)]})).await;
    assert_eq!((status, &receipt["next_sequence"]), (StatusCode::OK, &json!(5)), "{receipt}");
    for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
        let (status, body) = task_call(&app, &task, route, json!({"scope_id": outer, "request_id": request_id, "sequence": 5, "call_kind": "activity"})).await;
        assert_eq!(status, StatusCode::OK, "{route}: {body}");
    }
    let (status, body) = complete(&app, &task, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
}
