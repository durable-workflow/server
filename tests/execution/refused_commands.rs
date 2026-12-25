//! .github#989, Server #2223: a run whose code asks for something that no
//! repeat can make valid says so, waits longer and longer, and goes on once the
//! code is corrected. Its finished local activities don't run again.
use super::blocked_runs::{attention, end_pauses};
use super::local_activity_errors::local;
use super::steps_before_cancellation as cooperative;
use super::*;

async fn worker(app: &Router) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({"worker_id":"worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["notify"],"capabilities":["local_activities","typed_search_attributes"],
        "capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.0"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.0"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.0"}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn fails(app: &Router, task: &Value, failure: Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"failure":failure})).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
}

/// What a worker says about any refusal.
fn report() -> Value {
    json!({"type":"ServerError","message":"POST /complete failed with status 422"})
}

fn charged(id: &str) -> Value {
    let mut command = local(id, "x");
    command["outcome"] = json!("completed");
    for field in ["message", "exception_type"] {
        command.as_object_mut().unwrap().remove(field);
    }
    command["result"] = envelope(Payload::Long(1));
    command["attempts"] = json!([{"attempt_id":format!("{id}-1"),"attempt_number":1,"outcome":"completed","duration_ms":5}]);
    command
}

fn notify(name: &str) -> Value {
    json!({"type":"schedule_activity","activity_type":name,"arguments":envelope(Payload::Array(vec![]))})
}

fn done() -> Value {
    json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])
}

fn count(events: &Value, kind: &str) -> usize {
    events.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).count()
}

#[tokio::test]
async fn a_value_that_nothing_makes_valid_blocks_the_run_with_its_text() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let child = |fields: Value| {
        let mut command = json!({"type":"start_child_workflow","workflow_type":"x","arguments":envelope(Payload::Array(vec![]))});
        command.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        command
    };
    let mut attempts = notify("x");
    attempts["retry_policy"] = json!({"max_attempts":true});
    let cases = [
        ("name", notify(""), "The activity type must not be empty."),
        ("space", notify("charge "), "The activity type must not begin or end with a space. It is \"charge \"."),
        ("attempts", attempts, "The retry_policy.max_attempts of the activity \"x\" must be a whole number of at least 1. It is true."),
        ("queue", child(json!({"queue":""})), "The queue of the child workflow \"x\" must not be empty."),
        ("timeout", child(json!({"run_timeout_seconds":0})), "The run_timeout_seconds of the child workflow \"x\" must be a whole number of at least 1. It is 0."),
        ("change", json!({"type":"record_version_marker","change_id":"fix ","version":1,"min_supported":1,"max_supported":1}),
            "The change ID must not begin or end with a space. It is \"fix \"."),
        ("search", json!({"type":"upsert_search_attributes","attributes":{"a":{"card":"4111"}}}),
            "Search attribute [a] can't hold a map. Use a text, a number, a boolean or a list of texts."),
        ("stream", json!({"type":"record_side_effect","result":envelope(Payload::Null),"workflow_stream":{"operation":"append","stream_name":"",
            "command_identity":"c","command_ordinal":0,"items":[{"payload":{"codec":"avro","blob":"x"}}]}}),
            "The name of the workflow stream must not be empty."),
        ("delay", json!({"type":"start_timer","delay_seconds":i64::MAX}), "The Server refuses a command of this workflow task: invalid_timer_delay."),
    ];
    for (id, command, text) in cases {
        let run = start(&app, id).await;
        let mut since = Value::Null;
        for tries in 1..=2 {
            let turn = poll(&app, "worker", "workflow").await;
            assert_eq!(turn["workflow_id"], id, "{turn}");
            let (status, body) = finish_task(&app, &turn, json!([command.clone()])).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{id}: {body}");
            // The run says it before the worker's report, which can get lost.
            let shown = attention(&app, id).await;
            assert_eq!((&shown["reason"], &shown["message"]), (&json!("workflow_replay_blocked"), &json!(text)), "{id}: {shown}");
            fails(&app, &turn, report()).await;
            let shown = attention(&app, id).await;
            assert_eq!((&shown["message"], &shown["consecutive"]), (&json!(text), &json!(tries)), "{id}: {shown}");
            assert!(shown["next_try_at"].is_string(), "{shown}");
            if tries == 1 { since = shown["blocked_since"].clone(); }
            assert_eq!(shown["blocked_since"], since, "{shown}");
            end_pauses(&database).await;
        }
        // The corrected code goes on with the same task.
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(finish_task(&app, &turn, json!([{"type":"start_timer","delay_seconds":3600}])).await.0, StatusCode::OK);
        assert_eq!(attention(&app, id).await, Value::Null, "{id}");
        assert_eq!(count(&run_history(&app, &run["workflow_id"], &run["run_id"]).await, "TimerScheduled"), 1);
    }
    runtime.close().await;
    database.remove().await;
}

// The third step of the task is refused. The outcomes before it are in the
// history, so that the next try begins behind them.
#[tokio::test]
async fn finished_local_activities_before_a_refused_step_are_kept() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let endless = json!({"type":"start_timer","delay_seconds":i64::MAX});
    for (id, commands, kept) in [
        ("one", json!([charged("one-a"), notify("")]), 1),
        ("two", json!([charged("two-a"), notify("notify"), charged("two-b"), notify("")]), 2),
        ("before", json!([charged("before-a"), notify(""), charged("before-b")]), 1),
        // Its refusal doesn't name the step.
        ("unnamed", json!([charged("unnamed-a"), endless, charged("unnamed-b")]), 1),
        ("first", json!([notify(""), charged("first-a")]), 0),
    ] {
        let run = start(&app, id).await;
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(turn["workflow_id"], id, "{turn}");
        let (status, body) = finish_task(&app, &turn, commands).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{id}: {body}");
        fails(&app, &turn, report()).await;
        assert_eq!(attention(&app, id).await["reason"], "workflow_replay_blocked", "{id}");
        end_pauses(&database).await;
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(turn["workflow_id"], id, "{turn}");
        assert_eq!(count(&turn["history_events"], "ActivityCompleted"), kept, "{id}: {}", turn["history_events"]);
        let (status, body) = finish_task(&app, &turn, done()).await;
        assert_eq!(status, StatusCode::OK, "{id}: {body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!((count(&history, "ActivityCompleted"), count(&history, "WorkflowCompleted")), (kept, 1), "{id}: {history}");
    }
    summaries_settled(&database).await;
    runtime.close().await;
    database.remove().await;
}

// The same in the cleanup of a cancelled run, where every step is allowed.
#[tokio::test]
async fn a_refused_step_of_a_cleanup_keeps_what_is_finished() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":["clean"],
        "capabilities":["cooperative_cancellation","local_activities"],"capability_manifest":{"local_activities":{"supported":true,"minimum_protocol_version":"1.0"},
            "worker_sessions":{"supported":false,"minimum_protocol_version":"1.0"},"sticky_execution":{"supported":false,"minimum_protocol_version":"1.0"}}}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "cleanup").await["run_id"].clone();
    let request_id = cooperative::cancel(&app, &database, "cleanup").await;
    let task = cooperative::claim(&app, &run).await;
    cooperative::delivers(&app, &task, &request_id, 1).await;
    let (status, body) = cooperative::call(&app, &task, "complete", json!({"commands":[cooperative::clean(), charged("cleanup-a"), notify("")]})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = cooperative::call(&app, &task, "fail", json!({"failure":report()})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(attention(&app, "cleanup").await["message"], "The activity type must not be empty.");
    end_pauses(&database).await;
    let task = cooperative::claim(&app, &run).await;
    assert_eq!(count(&task["history_events"], "ActivityCompleted"), 1, "{}", task["history_events"]);
    runtime.close().await;
    database.remove().await;
}

// A worker that lost its task can't mark the run of the one that has it.
#[tokio::test]
async fn a_lost_claim_marks_nothing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    start(&app, "lost").await;
    let mut turn = poll(&app, "worker", "workflow").await;
    turn["workflow_task_attempt"] = json!(7);
    let (status, body) = finish_task(&app, &turn, json!([charged("lost-a"), notify("")])).await;
    assert!(status.is_client_error(), "{body}");
    assert_eq!(attention(&app, "lost").await, Value::Null);
    turn["workflow_task_attempt"] = json!(1);
    assert_eq!(finish_task(&app, &turn, done()).await.0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

// The SDK refuses its own mistake, or a connection is lost: the Server sees
// only the same text again and again.
#[tokio::test]
async fn the_same_failure_again_and_again_blocks_the_run_until_a_try_succeeds() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let skip = || async { database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await };
    let lost = json!({"type":"ConnectionError","message":"connection refused: ledger:5432"});
    for (id, tries) in [("short", 4), ("long", 6)] {
        let run = start(&app, id).await;
        for number in 1..=tries {
            let turn = poll(&app, "worker", "workflow").await;
            assert_eq!(turn["workflow_id"], id, "{turn}");
            fails(&app, &turn, lost.clone()).await;
            let shown = attention(&app, id).await;
            if number < 5 {
                assert_eq!(shown, Value::Null, "try {number}");
            } else {
                assert_eq!((&shown["reason"], &shown["message"]), (&json!("workflow_replay_blocked"), &lost["message"]), "try {number}: {shown}");
            }
            skip().await;
        }
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(finish_task(&app, &turn, json!([{"type":"start_timer","delay_seconds":0}])).await.0, StatusCode::OK);
        assert_eq!(attention(&app, id).await, Value::Null, "one success clears it");
        // The count begins again, too.
        let turn = poll_with_timeout(&app, "worker", "workflow", 10).await;
        fails(&app, &turn, lost.clone()).await;
        assert_eq!(attention(&app, id).await, Value::Null, "the first failure of another task");
        skip().await;
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(finish_task(&app, &turn, done()).await.0, StatusCode::OK);
        assert_eq!(count(&run_history(&app, &run["workflow_id"], &run["run_id"]).await, "WorkflowCompleted"), 1);
    }
    runtime.close().await;
    database.remove().await;
}

// Server #2223: a signal that this worker can't read. All five SDKs report it so.
#[tokio::test]
async fn a_value_that_a_worker_cannot_read_blocks_the_run() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    start(&app, "unread").await;
    let turn = poll(&app, "worker", "workflow").await;
    fails(&app, &turn, json!({"type":"PayloadTypeMismatch","reason":"payload_type_mismatch","sequence":2,"message":"The signal can't be read."})).await;
    let shown = attention(&app, "unread").await;
    assert_eq!((&shown["reason"], &shown["message"]), (&json!("workflow_replay_blocked"), &json!("The signal can't be read.")), "{shown}");
    end_pauses(&database).await;
    let turn = poll(&app, "worker", "workflow").await;
    assert_eq!(finish_task(&app, &turn, done()).await.0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}
