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

pub(super) fn charged(id: &str) -> Value {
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
        // With something kept, the next try comes at once and shows whether
        // the step is still refused. Otherwise the worker reports it.
        if kept == 0 {
            fails(&app, &turn, report()).await;
            assert_eq!(attention(&app, id).await["reason"], "workflow_replay_blocked", "{id}");
            end_pauses(&database).await;
        }
        let mut turn = poll(&app, "worker", "workflow").await;
        assert_eq!(turn["workflow_id"], id, "{turn}");
        assert_eq!(count(&turn["history_events"], "ActivityCompleted"), kept, "{id}: {}", turn["history_events"]);
        // The code hasn't changed, so the step is refused again, now with
        // nothing to keep. From here on the pauses grow.
        for tries in 1..=2 {
            let (status, body) = finish_task(&app, &turn, json!([notify("")])).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{id}: {body}");
            fails(&app, &turn, report()).await;
            let shown = attention(&app, id).await;
            assert_eq!(shown["reason"], "workflow_replay_blocked", "{id}: {shown}");
            assert_eq!(shown["consecutive"], tries + i64::from(kept == 0), "{id}: {shown}");
            assert!(shown["next_try_at"].is_string(), "{id}: {shown}");
            assert_eq!(poll(&app, "worker", "workflow").await, Value::Null, "{id}: the next try waits");
            end_pauses(&database).await;
            turn = poll(&app, "worker", "workflow").await;
            assert_eq!(turn["workflow_id"], id, "{turn}");
        }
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
    let task = cooperative::claim(&app, &run).await;
    assert_eq!(count(&task["history_events"], "ActivityCompleted"), 1, "{}", task["history_events"]);
    runtime.close().await;
    database.remove().await;
}

// Every other refusal keeps them too, of a completion and of a checkpoint,
// whatever its reason is. The refused request ends its claim, so that sending
// it again records nothing twice. The next claim begins behind what is kept,
// whether its worker has the run in its cache or not.
#[tokio::test]
async fn whatever_a_refusal_says_the_finished_local_activities_are_kept() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
        "build_id":"build-1","supported_workflow_types":["echo"],"supported_activity_types":[],
        "capabilities":["cooperative_cancellation","cancellation_scopes","local_activities","sticky_execution","memo_upserts"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let timer = json!({"type":"start_timer","delay_seconds":3600});
    let with = |mut command: Value, fields: Value| {
        command.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        command
    };
    let child = json!({"type":"start_child_workflow","workflow_type":"x","arguments":envelope(Payload::Array(vec![]))});
    let large = json!({"type":"upsert_memo","entries":envelope(Payload::Map(std::collections::BTreeMap::from([
        ("large".to_owned(), Payload::String("x".repeat(500_000)))])))});
    let frame = json!({"parallel_group_id":"parallel-calls:9:2","parallel_group_kind":"mixed","parallel_group_base_sequence":9,
        "parallel_group_size":2,"parallel_group_index":0});
    let grouped = with(with(timer.clone(), frame.clone()), json!({"parallel_group_path":[frame]}));
    // The route, whether the run is cancelled meanwhile, the commands, the
    // reason or status of the refusal, and how many outcomes are kept.
    let cases = [
        ("complete", false, json!([charged("a"), with(timer.clone(), json!({"cancellation_scope_id":"missing"}))]), "operation_scope_not_recorded", 1),
        ("complete", false, json!([charged("a"), {"type":"resolve_condition_wait","sequence":7}]), "condition_wait_not_open", 1),
        ("complete", false, json!([charged("a"), grouped]), "", 1),
        ("complete", false, json!([charged("a"), {"type":"complete_update","update_id":"missing","result":envelope(Payload::Null)}]), "invalid_commands", 1),
        ("complete", false, json!([charged("a"), timer, charged("b"), large.clone()]), "", 2),
        ("complete", true, json!([charged("a"), child.clone()]), "task_not_leased", 1),
        // The workflow got past the refused step only in this worker.
        ("complete", false, json!([charged("a"), {"type":"resolve_condition_wait","sequence":7}, charged("b")]), "condition_wait_not_open", 1),
        ("complete", false, json!([{"type":"resolve_condition_wait","sequence":7}, charged("b")]), "condition_wait_not_open", 0),
        ("checkpoint", false, json!([charged("a"), large]), "", 1),
        ("checkpoint", false, json!([charged("a"), with(timer.clone(), json!({"cancellation_scope_id":"missing"}))]), "operation_scope_not_recorded", 1),
        // The next task reads the outcome of what else is kept.
        ("complete", false, json!([{"type":"signal_external_workflow","workflow_id":"nobody","signal_name":"s","arguments":envelope(Payload::Array(vec![]))},
            charged("a"), with(timer.clone(), json!({"cancellation_scope_id":"missing"}))]), "operation_scope_not_recorded", 1),
        ("checkpoint", true, json!([charged("a"), child]), "cancellation_requested", 1),
    ];
    for (index, (route, cancelled, commands, reason, kept)) in cases.into_iter().enumerate() {
        for cached in [false, true] {
            let id = format!("refused-{index}-{cached}");
            let run = start(&app, &id).await["run_id"].clone();
            let mut task = cooperative::claim(&app, &run).await;
            if cached {
                let opened = json!({"commands":[{"type":"start_timer","delay_seconds":0}],
                    "sticky_cache":{"worker_id":"cleanup-worker","workflow_id":id,"run_id":run,"build_id":"build-1","ttl_seconds":300}});
                let (status, body) = cooperative::call(&app, &task, "complete", opened).await;
                assert_eq!(status, StatusCode::OK, "{id}: {body}");
                task = cooperative::claim(&app, &run).await;
                assert_eq!(task["sticky_replay_mode"], "sticky_hit_expected", "{id}: {task}");
            }
            if cancelled {
                cooperative::cancel(&app, &database, &id).await;
            }
            let (route, request) = match route {
                "complete" => (route, json!({"commands":commands})),
                _ => ("cancellation-scopes/checkpoint", json!({"commands":commands,"checkpoint_id":id,"start_sequence":1 + i64::from(cached)})),
            };
            let (status, refused) = cooperative::call(&app, &task, route, request.clone()).await;
            assert!(matches!(status, StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY), "{id}: {status} {refused}");
            assert!(reason.is_empty() || refused["reason"] == reason, "{id}: {refused}");
            let outcomes = async || count(&run_history(&app, &json!(id), &run).await, "ActivityCompleted");
            assert_eq!(outcomes().await, kept, "{id}: {refused}");
            let (status, again) = cooperative::call(&app, &task, route, request).await;
            assert!(status.is_client_error(), "{id}: {again}");
            assert_eq!(outcomes().await, kept, "{id}, sent again: {again}");
            if kept == 0 {
                let (status, body) = cooperative::call(&app, &task, "fail", json!({"failure":report()})).await;
                assert_eq!(status, StatusCode::OK, "{id}: {body}");
                end_pauses(&database).await;
            }
            let task = cooperative::claim(&app, &run).await;
            assert_eq!(count(&task["history_events"], "ActivityCompleted"), kept, "{id}: {task}");
            assert!(matches!(task["history_events"][0]["event_type"].as_str(), Some("StartAccepted" | "WorkflowStarted")), "{id}: {task}");
            if cancelled {
                assert!(task["cancellation_request"].is_object(), "{id}: {task}");
            }
            let (status, body) = cooperative::call(&app, &task, "complete", json!({"commands":done()})).await;
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
        }
    }
    summaries_settled(&database).await;
    runtime.close().await;
    database.remove().await;
}

// A checkpoint that begins elsewhere may be in the history already, and a
// closed run takes nothing.
#[tokio::test]
async fn a_refusal_of_a_recorded_checkpoint_or_a_closed_run_keeps_nothing() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation","local_activities"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "recorded").await["run_id"].clone();
    let task = cooperative::claim(&app, &run).await;
    let checkpoint = |id: &str| json!({"commands":[charged("a")],"checkpoint_id":id,"start_sequence":1});
    let outcomes = async || count(&run_history(&app, &json!("recorded"), &run).await, "ActivityCompleted");
    let (status, body) = cooperative::call(&app, &task, "cancellation-scopes/checkpoint", checkpoint("one")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = cooperative::call(&app, &task, "cancellation-scopes/checkpoint", checkpoint("other")).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("cancellation_scope_checkpoint_sequence_mismatch")), "{body}");
    assert_eq!(outcomes().await, 1);
    let (status, body) = request(&app, "POST", "/api/workflows/recorded/terminate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = cooperative::call(&app, &task, "complete", json!({"commands":[charged("b"), notify("")]})).await;
    assert!(status.is_client_error(), "{body}");
    assert_eq!(outcomes().await, 1);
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

// The SDK refuses its own mistake, or a connection is lost. The Server sees
// only that the task fails again and again, and the text can differ each time.
#[tokio::test]
async fn a_task_that_fails_again_and_again_blocks_the_run_until_a_try_succeeds() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let skip = || async { database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await };
    let lost = |number: i32| json!({"type":"ConnectionError","message":format!("connection refused: ledger:5432, try {number}")});
    for (id, tries) in [("short", 4), ("long", 6)] {
        let run = start(&app, id).await;
        for number in 1..=tries {
            let turn = poll(&app, "worker", "workflow").await;
            assert_eq!(turn["workflow_id"], id, "{turn}");
            fails(&app, &turn, lost(number)).await;
            let shown = attention(&app, id).await;
            if number < 5 {
                assert_eq!(shown, Value::Null, "try {number}");
            } else {
                assert_eq!((&shown["reason"], &shown["message"]), (&json!("workflow_replay_blocked"), &lost(number)["message"]), "try {number}: {shown}");
            }
            skip().await;
        }
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(finish_task(&app, &turn, json!([{"type":"start_timer","delay_seconds":0}])).await.0, StatusCode::OK);
        assert_eq!(attention(&app, id).await, Value::Null, "one success clears it");
        // The count begins again, too.
        let turn = poll_with_timeout(&app, "worker", "workflow", 10).await;
        fails(&app, &turn, lost(1)).await;
        assert_eq!(attention(&app, id).await, Value::Null, "the first failure of another task");
        skip().await;
        let turn = poll(&app, "worker", "workflow").await;
        assert_eq!(finish_task(&app, &turn, done()).await.0, StatusCode::OK);
        assert_eq!(count(&run_history(&app, &run["workflow_id"], &run["run_id"]).await, "WorkflowCompleted"), 1);
    }
    runtime.close().await;
    database.remove().await;
}

// A long task can fail for one reason after another and still get on. Each
// accepted checkpoint starts the count over, and clears the mark.
#[tokio::test]
async fn a_try_that_got_further_starts_the_count_over() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"php",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["cooperative_cancellation","local_activities"]}), "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, "further").await["run_id"].clone();
    let mut recorded = 0;
    for tries in [4, 6, 4] {
        for number in 1..=tries {
            let task = cooperative::claim(&app, &run).await;
            if number == 1 {
                let (status, body) = cooperative::call(&app, &task, "cancellation-scopes/checkpoint",
                    json!({"commands":[charged(&format!("further-{recorded}"))],"checkpoint_id":format!("further-{recorded}"),"start_sequence":recorded + 1})).await;
                assert_eq!((status, &body["checkpointed"]), (StatusCode::OK, &json!(true)), "{body}");
                recorded += 1;
                assert_eq!(attention(&app, "further").await, Value::Null, "a step was recorded");
            }
            let (status, body) = cooperative::call(&app, &task, "fail", json!({"failure":{"type":"Error","message":format!("{recorded}/{number}")}})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let shown = attention(&app, "further").await;
            assert_eq!(shown["consecutive"], if number < 5 { Value::Null } else { json!(number) }, "{recorded}/{number}: {shown}");
            database.execute("UPDATE workflow_tasks SET available_at='2020-01-01 00:00:00' WHERE status='ready'").await;
        }
    }
    summaries_settled(&database).await;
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
