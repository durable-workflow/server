//! Server #2056: the steps a workflow can take before the wait at which it
//! sees its cancellation. The worker sends them like any other, then delivers
//! the cancellation at that wait. The same steps also work during cleanup.
use super::*;

const PROTOCOL: &str = "1.20";

pub(super) async fn worker(app: &Router) {
    let registered = request_protocol(app, "POST", "/api/worker/register",
        json!({"worker_id":"cleanup-worker","task_queue":"test","runtime":"python","supported_workflow_types":["echo"],
            "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation","nexus_cooperative_cancellation","typed_search_attributes","memo_upserts","local_activities"],
            "workflow_command_contracts":{"echo":{"signals":["go"],"signal_contracts":[{"name":"go","parameters":[]}]}}}), PROTOCOL).await;
    assert_eq!(registered.0, StatusCode::CREATED, "{}", registered.1);
}

pub(super) async fn claim(app: &Router, run: &Value) -> Value {
    let task = cooperative_poll(app, "workflow").await;
    assert_eq!(&task["run_id"], run, "{task}");
    task
}

pub(super) async fn cancel(app: &Router, database: &TestDatabase, workflow: &str) -> Value {
    picked_up(database).await;
    let requested = request(app, "POST", &format!("/api/workflows/{workflow}/cancel"),
        json!({"reason":"stop","cleanup_timeout_seconds":300})).await;
    assert_eq!(requested.0, StatusCode::ACCEPTED, "{}", requested.1);
    requested.1["cancellation_request"]["request_id"].clone()
}

pub(super) async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"]});
    for (field, value) in extra.as_object().unwrap() {
        body[field] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

pub(super) async fn completes(app: &Router, task: &Value, commands: Value) -> Value {
    let (status, body) = call(app, task, "complete", json!({"commands":commands})).await;
    assert_eq!(status, StatusCode::OK, "{commands}: {body}");
    body
}

pub(super) async fn delivers(app: &Router, task: &Value, request_id: &Value, sequence: i64) {
    let (status, body) = call(app, task, "deliver-cancellation",
        json!({"request_id":request_id,"sequence":sequence,"call_kind":"timer"})).await;
    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
}

pub(super) fn clean() -> Value {
    json!({"type":"schedule_activity","activity_type":"clean","arguments":envelope(Payload::Array(vec![]))})
}

pub(super) async fn finish_clean(app: &Router) {
    let activity = cooperative_poll(app, "activity").await;
    assert_eq!(activity["activity_type"], "clean", "{activity}");
    redrive::complete_activity(app, &activity).await;
}

pub(super) async fn closes_cancelled(app: &Router, task: &Value) {
    let closed = completes(app, task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(closed["run_status"], "cancelled", "{closed}");
}

pub(super) fn payloads(history: &Value, kind: &str) -> Vec<Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).map(|event| event["payload"].clone()).collect()
}

#[tokio::test]
async fn a_step_before_the_first_wait_is_recorded_and_the_cancellation_delivered_after_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    // On a queue nobody polls, so its own tasks stay out of the way.
    let signalled = request(&app, "POST", "/api/workflows",
        json!({"workflow_id":"signalled","workflow_type":"echo","task_queue":"unpolled","input":[]})).await;
    assert_eq!(signalled.0, StatusCode::CREATED, "{}", signalled.1);
    let steps = [
        ("marker", "VersionMarkerRecorded", json!({"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1})),
        ("memo", "MemoUpserted", json!({"type":"upsert_memo","entries":envelope(Payload::Map(std::collections::BTreeMap::from([("k".into(), Payload::Long(1))])))})),
        ("attributes", "SearchAttributesUpserted", json!({"type":"upsert_search_attributes","attributes":{"K":"v"}})),
        ("signal", "ExternalSignalRequested", json!({"type":"signal_external_workflow","workflow_id":"signalled","signal_name":"go",
            "arguments":envelope(Payload::Array(vec![]))})),
        ("effect", "SideEffectRecorded", json!({"type":"record_side_effect","result":envelope(Payload::Long(1))})),
    ];
    for (name, event, step) in steps {
        for started in [false, true] {
            let workflow = format!("before-{name}-{started}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut next = 1;
            if started {
                completes(&app, &claim(&app, &run).await, json!([clean()])).await;
                finish_clean(&app).await;
                next = 2;
            }
            let request_id = cancel(&app, &database, &workflow).await;
            completes(&app, &claim(&app, &run).await, json!([step])).await;
            // The next task still carries the request, for the wait.
            let task = claim(&app, &run).await;
            assert_eq!((&task["cancellation_request"]["request_id"], &task["cancellation_request"]["delivered_at"]),
                (&request_id, &Value::Null), "{workflow}: {task}");
            delivers(&app, &task, &request_id, next + 1).await;
            // Cleanup can take the same step again.
            let mut again = step.clone();
            if name == "marker" {
                again["change_id"] = json!("cleanup");
            }
            completes(&app, &task, json!([again, clean()])).await;
            finish_clean(&app).await;
            let task = claim(&app, &run).await;
            closes_cancelled(&app, &task).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            let sequences: Vec<_> = payloads(&history, event).iter().map(|payload| payload["sequence"].as_i64().unwrap()).collect();
            assert_eq!(sequences, [next, next + 2], "{workflow}: {history}");
            assert_eq!(payloads(&history, "ActivityScheduled").last().unwrap()["sequence"], next + 3, "{workflow}: {history}");
            assert!(payloads(&history, "CooperativeCancellationDelivered").len() == 1, "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

pub(super) async fn opens(app: &Router, task: &Value, sequence: i64, parent: &str, shield: bool) -> String {
    let (status, body) = call(app, task, "cancellation-scopes/open",
        json!({"sequence":sequence,"parent_scope_id":parent,"shield_parent":shield})).await;
    assert_eq!((status, &body["opened"]), (StatusCode::OK, &json!(true)), "{body}");
    body["scope_id"].as_str().unwrap().to_owned()
}

// A scope that opens under a requested cancellation takes the request at
// once, through every unshielded parent, and the cancellation is delivered at
// the first wait inside it. The cleanup in the scope runs, then the run's own.
#[tokio::test]
async fn a_scope_opened_after_the_request_takes_it_and_delivers_inside() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "scope-after-request").await["run_id"].clone();
    let request_id = cancel(&app, &database, "scope-after-request").await;
    let task = claim(&app, &run).await;
    let outer = opens(&app, &task, 1, "root", false).await;
    assert_eq!(opens(&app, &task, 1, "root", false).await, outer, "a retry returns the recorded scope");
    let inner = opens(&app, &task, 2, &outer, false).await;
    let shielded = opens(&app, &task, 3, &inner, true).await;
    let under_shield = opens(&app, &task, 4, &shielded, false).await;
    let history = run_history(&app, &json!("scope-after-request"), &run).await;
    let requests = payloads(&history, "CancellationScopeRequested");
    let scopes: Vec<_> = requests.iter().map(|payload| payload["scope_id"].as_str().unwrap()).collect();
    assert_eq!(scopes, [&outer, &inner], "{under_shield}: {history}");
    for payload in &requests {
        assert_eq!(payload["cancellation"]["root_context"]["root_request_id"], request_id, "{payload}");
    }
    // The outer scope's delivery covers the inner one.
    let boundary = json!({"scope_id":outer,"request_id":requests[0]["request_id"],"sequence":5,"call_kind":"timer"});
    let (status, prepared) = call(&app, &task, "cancellation-scopes/prepare", boundary.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &task, "cancellation-scopes/deliver", boundary).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    delivers(&app, &task, &request_id, 7).await;
    // A scope that the cleanup opens is new work: the request doesn't reach it.
    opens(&app, &task, 8, "root", false).await;
    let history = run_history(&app, &json!("scope-after-request"), &run).await;
    assert_eq!(payloads(&history, "CancellationScopeRequested").len(), 2, "{history}");
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    closes_cancelled(&app, &task).await;
    runtime.close().await;
    database.remove().await;
}

pub(super) fn condition() -> Value {
    json!({"type":"open_condition_wait","condition_key":"approved","condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64))})
}

fn in_group(command: Value, index: i64, select: bool) -> Value {
    in_group_at(1, command, index, select)
}

pub(super) fn in_group_at(base: i64, mut command: Value, index: i64, select: bool) -> Value {
    let name = format!("{}-calls:{base}:2", if select { "select" } else { "parallel" });
    let kind = if command["type"] == "start_timer" { "timer" } else { "activity" };
    let mut entry = json!({"parallel_group_id":name,"parallel_group_kind":"mixed","parallel_group_base_sequence":base,
        "parallel_group_size":2,"parallel_group_index":index});
    if select {
        for (field, value) in [("parallel_group_mode", json!("select")), ("selection_member_key", json!(kind)),
            ("selection_member_index", json!(index)), ("selection_member_base_sequence", json!(base + index)),
            ("selection_member_size", json!(1)), ("selection_member_kind", json!(kind))] {
            entry[field] = value;
        }
    }
    for (field, value) in entry.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([entry]);
    command
}

// A condition that is already true waits for nothing, so it can precede the
// cancellation's delivery and stand in the cleanup.
#[tokio::test]
async fn a_condition_that_is_already_true_is_recorded_beside_a_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let ends = |sequence: i64| json!({"type":"resolve_condition_wait","sequence":sequence});
    let mut limited = condition();
    limited["timeout_seconds"] = json!(3600);
    for way in ["before the claim", "during the claim", "checkpoint", "scope"] {
        let workflow = format!("already-true {way}").replace(' ', "-");
        let run = start(&app, &workflow).await["run_id"].clone();
        let (request_id, mut task) = if way == "during the claim" {
            let task = claim(&app, &run).await;
            (cancel(&app, &database, &workflow).await, task)
        } else {
            (cancel(&app, &database, &workflow).await, claim(&app, &run).await)
        };
        let mut next = 1;
        let mut first = limited.clone();
        if way == "scope" {
            first["cancellation_scope_id"] = json!(opens(&app, &task, 1, "root", true).await);
            next = 2;
        }
        let commands = json!([first, ends(next)]);
        if way == "checkpoint" {
            checkpoints(&app, &task, "c", next, &commands).await;
        } else {
            completes(&app, &task, commands).await;
            task = claim(&app, &run).await;
        }
        delivers(&app, &task, &request_id, next + 1).await;
        completes(&app, &task, json!([limited, ends(next + 2), clean()])).await;
        finish_clean(&app).await;
        closes_cancelled(&app, &claim(&app, &run).await).await;
        let history = run_history(&app, &json!(workflow), &run).await;
        for event in ["ConditionWaitOpened", "ConditionWaitSatisfied"] {
            let sequences: Vec<_> = payloads(&history, event).iter().map(|payload| payload["sequence"].as_i64().unwrap()).collect();
            assert_eq!(sequences, [next, next + 2], "{workflow}, {event}: {history}");
        }
        assert!(payloads(&history, "TimerScheduled").is_empty(), "{workflow}: {history}");
    }
    runtime.close().await;
    database.remove().await;
}

/// The steps that the cancellation should reach first, with the kind and span
/// of the call at which it is delivered if they are recorded all the same.
fn endings() -> Vec<(&'static str, Value, &'static str, i64)> {
    let timer = json!({"type":"start_timer","delay_seconds":3600});
    vec![
        ("condition", json!([condition()]), "condition", 1),
        ("signal", json!([{"type":"open_signal_wait","signal_name":"go"}]), "signal", 1),
        ("child", json!([{"type":"start_child_workflow","workflow_type":"echo","queue":"unpolled","arguments":envelope(Payload::Array(vec![]))}]), "child", 1),
        ("group", json!([in_group(clean(), 0, false), in_group(timer.clone(), 1, false)]), "parallel", 2),
        ("selection", json!([in_group(clean(), 0, true), in_group(timer, 1, true)]), "parallel", 2),
    ]
}

/// The refused completion's answer: the claim is over.
/// Released SDKs recognize a lost claim by these fields. The attempt is the
/// ended claim's, not the next delivery's: PHP drops the task without
/// reporting a failure only for its own attempt and a ready task. Rust also
/// needs its run and `recorded: false`.
fn claim_is_over(ended: &Value, answer: &(StatusCode, Value)) {
    assert_eq!((&answer.1["task_id"], &answer.1["workflow_task_attempt"], &answer.1["run_id"]),
        (&ended["task_id"], &ended["workflow_task_attempt"], &ended["run_id"]), "{}", answer.1);
    assert_eq!((answer.0, &answer.1["reason"], &answer.1["refused_reason"], &answer.1["recorded"], &answer.1["task_status"]),
        (StatusCode::CONFLICT, &json!("task_not_leased"), &json!("cancellation_requested"), &json!(false), &json!("ready")), "{}", answer.1);
}

// Server #2078: the cancellation is requested while a worker runs a task that
// ends in a step the request rules out. Nothing of the completion is
// recorded, the claim is over, and the next delivery carries the request.
// The first worker's later calls change nothing for the second one.
#[tokio::test]
async fn a_task_that_ends_in_a_refused_step_is_delivered_again_with_the_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let second = request_protocol(&app, "POST", "/api/worker/register",
        json!({"worker_id":"second-worker","task_queue":"test","runtime":"go","supported_workflow_types":["echo"],
            "supported_activity_types":["clean"],"capabilities":["cooperative_cancellation"]}), PROTOCOL).await;
    assert_eq!(second.0, StatusCode::CREATED, "{}", second.1);
    let before = [
        clean(),
        json!({"type":"record_side_effect","result":envelope(Payload::Long(1))}),
        json!({"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1}),
    ];
    for (name, ending, ..) in endings() {
        for with_steps in [false, true] {
            // A group's own commands start at its base sequence.
            if with_steps && matches!(name, "group" | "selection") {
                continue;
            }
            let workflow = format!("during-{name}-{with_steps}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let stale = claim(&app, &run).await;
            let request_id = cancel(&app, &database, &workflow).await;
            let recorded = run_history(&app, &json!(workflow), &run).await;
            let mut commands = if with_steps { before.to_vec() } else { vec![] };
            commands.extend(ending.as_array().unwrap().iter().cloned());
            claim_is_over(&stale, &call(&app, &stale, "complete", json!({"commands":commands})).await);
            assert_eq!(run_history(&app, &json!(workflow), &run).await, recorded, "{workflow}: nothing is recorded");
            assert_eq!(cooperative_poll(&app, "activity").await, Value::Null, "{workflow}: no activity is scheduled");

            let (status, polled) = request_protocol(&app, "POST", "/api/worker/workflow-tasks/poll",
                json!({"worker_id":"second-worker","task_queue":"test","timeout_seconds":0}), PROTOCOL).await;
            let task = polled["task"].clone();
            assert_eq!((status, &task["task_id"], &task["workflow_task_attempt"], &task["cancellation_request"]["request_id"]),
                (StatusCode::OK, &stale["task_id"], &json!(2), &request_id), "{workflow}: {polled}");
            // The first worker still handles its 409. Nothing it sends
            // reaches the second worker's claim.
            for (route, extra) in [
                ("complete", json!({"commands":commands})),
                ("complete", json!({"commands":[clean()]})),
                ("fail", json!({"failure":{"type":"InvalidArgument","message":"workflow task completion failed"}})),
                ("fail", json!({"failure":{"type":"NonDeterministicReplayError","message":"replay failed","reason":"condition_wait_key_mismatch","sequence":1}})),
                ("heartbeat", json!({})),
                ("deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"timer"})),
            ] {
                let late = call(&app, &stale, route, extra).await;
                assert_eq!((late.0, late.1["recorded"] == true), (StatusCode::CONFLICT, false), "{workflow}, late {route}: {}", late.1);
            }
            assert_eq!(run_history(&app, &json!(workflow), &run).await, recorded, "{workflow}: late calls record nothing");
            delivers(&app, &task, &request_id, 1).await;
            completes(&app, &task, json!([clean()])).await;
            finish_clean(&app).await;
            assert_eq!(cooperative_poll(&app, "activity").await, Value::Null, "{workflow}: the cleanup runs once");
            closes_cancelled(&app, &claim(&app, &run).await).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            assert_eq!(payloads(&history, "ActivityScheduled").len(), 1, "{workflow}: {history}");
            assert_eq!(payloads(&history, "CooperativeCancellationDelivered").len(), 1, "{workflow}: {history}");
            for kind in ["SideEffectRecorded", "VersionMarkerRecorded"] {
                assert!(payloads(&history, kind).is_empty(), "{workflow}, {kind}: {history}");
            }
        }
    }
    runtime.close().await;
    database.remove().await;
}

// A local activity has run when its task's completion arrives. The request can
// still rule out the step after it, and the worker may not have known of the
// request. So the outcome is recorded with the steps before it, and only the
// rest is refused. The cancellation is delivered at the next call.
#[tokio::test]
async fn a_finished_local_activity_is_recorded_when_the_step_after_it_is_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let effect = json!({"type":"record_side_effect","result":envelope(Payload::Long(1))});
    let local = |name: &str| json!({"type":"record_local_activity","activity_type":"local","arguments":envelope(Payload::Array(vec![])),
        "result":envelope(Payload::Long(1)),"outcome":"completed",
        "attempts":[{"attempt_id":name,"attempt_number":1,"outcome":"completed","duration_ms":5}]});
    let failed = |name: &str| json!({"type":"record_local_activity","activity_type":"local","arguments":envelope(Payload::Array(vec![])),
        "outcome":"failed","message":"declined","exception_type":"CardDeclined","non_retryable":true,
        "attempts":[{"attempt_id":name,"attempt_number":1,"outcome":"failed","duration_ms":5,"message":"declined",
            "exception_type":"CardDeclined","non_retryable":true}]});
    for (name, ending, ..) in endings() {
        // A group's own commands start at its base sequence.
        if matches!(name, "group" | "selection") {
            continue;
        }
        for (started, expired) in [(false, false), (true, false), (true, true)] {
            let workflow = format!("local-{name}-{started}-{expired}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut before = 0;
            if started {
                completes(&app, &claim(&app, &run).await, json!([clean()])).await;
                finish_clean(&app).await;
                before = 1;
            }
            let stale = claim(&app, &run).await;
            let request_id = cancel(&app, &database, &workflow).await;
            let mut commands = vec![effect.clone(), local(&format!("{workflow}-1")), failed(&format!("{workflow}-2")),
                local(&format!("{workflow}-3")), effect.clone()];
            commands.extend(ending.as_array().unwrap().iter().cloned());
            let sent = json!({"commands":commands});
            // A worker whose lease has ended records nothing.
            if expired {
                let untouched = run_history(&app, &json!(workflow), &run).await;
                database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at='2000-01-01 00:00:00.000000' WHERE id='{}'",
                    stale["task_id"].as_str().unwrap()))).await;
                let refused = call(&app, &stale, "complete", sent.clone()).await;
                assert_eq!((refused.0, refused.1["recorded"] == true), (StatusCode::CONFLICT, false), "{workflow}: {}", refused.1);
                assert_eq!(run_history(&app, &json!(workflow), &run).await, untouched, "{workflow}: an ended lease records nothing");
                let next = claim(&app, &run).await;
                assert_eq!(next["cancellation_request"]["request_id"], request_id, "{workflow}: {next}");
                let late = call(&app, &stale, "complete", sent).await;
                assert_eq!((late.0, late.1["recorded"] == true), (StatusCode::CONFLICT, false), "{workflow}: {}", late.1);
                assert_eq!(run_history(&app, &json!(workflow), &run).await, untouched, "{workflow}: nor when another claim has the task");
                delivers(&app, &next, &request_id, before + 1).await;
                closes_cancelled(&app, &next).await;
                continue;
            }
            claim_is_over(&stale, &call(&app, &stale, "complete", sent.clone()).await);
            let recorded = run_history(&app, &json!(workflow), &run).await;
            let sequences = |history: &Value, kind: &str| payloads(history, kind).iter()
                .map(|payload| payload["sequence"].as_i64().unwrap()).filter(|sequence| *sequence > before).collect::<Vec<_>>();
            assert_eq!(sequences(&recorded, "SideEffectRecorded"), [before + 1], "{workflow}: {recorded}");
            assert_eq!(sequences(&recorded, "ActivityCompleted"), [before + 2, before + 4], "{workflow}: {recorded}");
            assert_eq!(sequences(&recorded, "ActivityFailed"), [before + 3], "{workflow}: {recorded}");
            for outcome in ["ActivityCompleted", "ActivityFailed"].iter().flat_map(|kind| payloads(&recorded, kind))
                .filter(|payload| payload["sequence"].as_i64() > Some(before)) {
                assert_eq!(outcome["execution_mode"], "local", "{workflow}: a worker recognizes by it that the step has passed");
            }
            // The worker repeats its completion, for example after a lost answer.
            let late = call(&app, &stale, "complete", sent).await;
            assert_eq!((late.0, late.1["recorded"] == true), (StatusCode::CONFLICT, false), "{workflow}: {}", late.1);
            assert_eq!(run_history(&app, &json!(workflow), &run).await, recorded, "{workflow}: the repeat records nothing");

            let task = claim(&app, &run).await;
            assert_eq!((&task["cancellation_request"]["request_id"], &task["cancellation_request"]["delivered_at"]),
                (&request_id, &Value::Null), "{workflow}: {task}");
            delivers(&app, &task, &request_id, before + 5).await;
            completes(&app, &task, json!([clean()])).await;
            finish_clean(&app).await;
            closes_cancelled(&app, &claim(&app, &run).await).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            assert_eq!(sequences(&history, "ActivityCompleted"), [before + 2, before + 4, before + 6], "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// The workflow can start a step without awaiting it and then run a local
// activity. When the request arrives during that activity, the workflow has
// passed both, so both are recorded, whatever the step is and whatever follows.
#[tokio::test]
async fn a_finished_local_activity_is_recorded_with_every_step_before_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    authored_service_calls::billing_catalog(&app, &[("invoice", authored_service_calls::start_invoice())]).await;
    worker(&app).await;
    let target = request(&app, "POST", "/api/workflows",
        json!({"workflow_id":"target","workflow_type":"echo","task_queue":"unpolled","input":[]})).await;
    assert_eq!(target.0, StatusCode::CREATED, "{}", target.1);
    let child = json!({"type":"start_child_workflow","workflow_type":"echo","queue":"unpolled","arguments":envelope(Payload::Array(vec![]))});
    let timer = json!({"type":"start_timer","delay_seconds":3600});
    let mut stopped = child.clone();
    stopped["cancellation_policy"] = json!("try_cancel");
    let mut parked = clean();
    parked["queue"] = json!("unpolled");
    let started = [
        ("child", json!([child]), "ChildWorkflowScheduled", 1),
        ("awaited", json!([stopped]), "ChildWorkflowScheduled", 1),
        ("two", json!([child, child]), "ChildWorkflowScheduled", 2),
        ("group", json!([in_group(parked.clone(), 0, false), in_group(timer.clone(), 1, false)]), "ActivityScheduled", 2),
        ("selection", json!([in_group(parked, 0, true), in_group(timer, 1, true)]), "ActivityScheduled", 2),
        ("signal", json!([{"type":"open_signal_wait","signal_name":"go"}]), "SignalWaitOpened", 1),
        ("external", json!([{"type":"signal_external_workflow","workflow_id":"target","signal_name":"go",
            "arguments":envelope(Payload::Array(vec![]))}]), "ExternalSignalRequested", 1),
        ("service", json!([authored_service_calls::call_command("invoice", json!({}))]), "ServiceCallStarted", 1),
    ];
    for (name, before, event, steps) in started {
        for (end, after) in [("child", Some(child.clone())), ("activity", Some(clean())), ("nothing", None)] {
            let workflow = format!("passed-{name}-{end}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let task = claim(&app, &run).await;
            let request_id = cancel(&app, &database, &workflow).await;
            let mut commands = before.as_array().unwrap().clone();
            if name == "service" {
                commands[0]["idempotency_key"] = json!(workflow);
            }
            commands.push(json!({"type":"record_local_activity","activity_type":"charge","arguments":envelope(Payload::Array(vec![])),
                "result":envelope(Payload::Long(1)),"outcome":"completed",
                "attempts":[{"attempt_id":workflow,"attempt_number":1,"outcome":"completed","duration_ms":5}]}));
            commands.extend(after);
            let sent = json!({"commands":commands});
            let answer = call(&app, &task, "complete", sent.clone()).await;
            // Only a step after the local activity can be refused.
            if end == "child" {
                claim_is_over(&task, &answer);
            } else {
                assert_eq!(answer.0, StatusCode::OK, "{workflow}: {}", answer.1);
            }
            let recorded = run_history(&app, &json!(workflow), &run).await;
            let sequences = |history: &Value, kind: &str| payloads(history, kind).iter()
                .map(|payload| payload["sequence"].as_i64().unwrap()).collect::<Vec<_>>();
            let events = if matches!(name, "group" | "selection") { vec![1] } else { (1..=steps).collect() };
            assert_eq!(sequences(&recorded, event)[..events.len()], events, "{workflow}: {recorded}");
            assert_eq!(sequences(&recorded, "ActivityCompleted"), [steps + 1], "{workflow}: {recorded}");
            call(&app, &task, "complete", sent).await;
            assert_eq!(run_history(&app, &json!(workflow), &run).await, recorded, "{workflow}: the repeat records nothing");

            let task = claim(&app, &run).await;
            assert_eq!((&task["cancellation_request"]["request_id"], &task["cancellation_request"]["delivered_at"]),
                (&request_id, &Value::Null), "{workflow}: {task}");
            // The workflow may also wait for the child that it had started.
            let (sequence, call_kind) = match (name, end) {
                ("awaited", _) => (1, "child"),
                (_, "activity") => (steps + 2, "activity"),
                _ => (steps + 2, "timer"),
            };
            let delivered = call(&app, &task, "deliver-cancellation",
                json!({"request_id":request_id,"sequence":sequence,"call_kind":call_kind})).await;
            assert_eq!((delivered.0, &delivered.1["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {}", delivered.1);
            let told = payloads(&run_history(&app, &json!(workflow), &run).await, "ChildCancellationRequested").len();
            assert_eq!(told, usize::from(name == "awaited"), "{workflow}: only the awaited child hears of it");
            completes(&app, &task, json!([clean()])).await;
            finish_clean(&app).await;
            closes_cancelled(&app, &claim(&app, &run).await).await;
        }
    }
    runtime.close().await;
    database.remove().await;
}

// Server #2073: only the claim that didn't carry the request ends. A worker
// that knows the request can write the step, because a shield may hold the
// cancellation back. The cancellation is then delivered at that step.
#[tokio::test]
async fn a_worker_that_knows_the_request_can_take_every_step_before_the_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for (name, ending, kind, span) in endings() {
        let workflow = format!("knows-{name}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let task = claim(&app, &run).await;
        let request_id = cancel(&app, &database, &workflow).await;
        claim_is_over(&task, &call(&app, &task, "complete", json!({"commands":ending})).await);
        completes(&app, &claim(&app, &run).await, ending).await;
        let task = claim(&app, &run).await;
        let (status, body) = call(&app, &task, "deliver-cancellation",
            json!({"request_id":request_id,"sequence":1,"call_kind":kind,"sequence_span":span})).await;
        assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{workflow}: {body}");
        closes_cancelled(&app, &task).await;
    }
    runtime.close().await;
    database.remove().await;
}

// The same with a new group inside a shielded scope: the shield holds the
// cancellation back until the group has ended.
#[tokio::test]
async fn a_shielded_scope_can_start_a_group_before_the_delivery() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for opened_before in [false, true] {
        for select in [false, true] {
            let workflow = format!("shielded-group-{opened_before}-{select}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut next = 1;
            let mut scope = String::new();
            let scoped = |mut command: Value, scope: &str| {
                command["cancellation_scope_id"] = json!(scope);
                command
            };
            if opened_before {
                let task = claim(&app, &run).await;
                scope = opens(&app, &task, 1, "root", true).await;
                completes(&app, &task, json!([scoped(clean(), &scope)])).await;
                next = 3;
            }
            let request_id = cancel(&app, &database, &workflow).await;
            if opened_before {
                finish_clean(&app).await;
            }
            let task = claim(&app, &run).await;
            assert_eq!(task["cancellation_request"]["request_id"], request_id, "{workflow}: {task}");
            if !opened_before {
                scope = opens(&app, &task, 1, "root", true).await;
                next = 2;
            }
            let second = if select { json!({"type":"start_timer","delay_seconds":3600}) } else { clean() };
            let group = json!([scoped(in_group_at(next, clean(), 0, select), &scope), scoped(in_group_at(next, second, 1, select), &scope)]);
            completes(&app, &task, group).await;
            finish_clean(&app).await;
            if !select {
                finish_clean(&app).await;
            }
            let task = claim(&app, &run).await;
            let history = run_history(&app, &json!(workflow), &run).await;
            assert!(payloads(&history, "CancellationScopeRequested").is_empty(), "{workflow}: {history}");
            assert!(payloads(&history, "ActivityCancelled").is_empty(), "{workflow}: {history}");
            delivers(&app, &task, &request_id, next + 2).await;
            closes_cancelled(&app, &task).await;
        }
    }
    runtime.close().await;
    database.remove().await;
}

// Server #2078: the same inside a scope. The run's request reaches the open
// scope at once, so the next delivery is taken inside it.
#[tokio::test]
async fn a_task_that_ends_in_a_wait_inside_a_scope_is_delivered_again_with_the_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let run = start(&app, "during-scope").await["run_id"].clone();
    let task = claim(&app, &run).await;
    let scope = opens(&app, &task, 1, "root", false).await;
    let request_id = cancel(&app, &database, "during-scope").await;
    let mut wait = condition();
    wait["cancellation_scope_id"] = json!(scope);
    claim_is_over(&task, &call(&app, &task, "complete", json!({"commands":[wait]})).await);
    let task = claim(&app, &run).await;
    assert_eq!(task["cancellation_request"]["request_id"], request_id, "{task}");
    let history = run_history(&app, &json!("during-scope"), &run).await;
    let requests = payloads(&history, "CancellationScopeRequested");
    assert_eq!((requests.len(), &requests[0]["scope_id"]), (1, &json!(scope)), "{history}");
    let boundary = json!({"scope_id":scope,"request_id":requests[0]["request_id"],"sequence":2,"call_kind":"timer"});
    for (route, field) in [("prepare", "prepared"), ("deliver", "delivered")] {
        let (status, answer) = call(&app, &task, &format!("cancellation-scopes/{route}"), boundary.clone()).await;
        assert_eq!((status, &answer[field]), (StatusCode::OK, &json!(true)), "{answer}");
    }
    completes(&app, &task, json!([clean()])).await;
    finish_clean(&app).await;
    let task = claim(&app, &run).await;
    delivers(&app, &task, &request_id, 4).await;
    closes_cancelled(&app, &task).await;
    runtime.close().await;
    database.remove().await;
}

pub(super) fn effect() -> Value {
    json!({"type":"record_side_effect","result":envelope(Payload::Long(1))})
}

pub(super) async fn checkpoints(app: &Router, task: &Value, id: &str, sequence: i64, commands: &Value) -> Value {
    let (status, body) = call(app, task, "cancellation-scopes/checkpoint",
        json!({"checkpoint_id":id,"start_sequence":sequence,"commands":commands})).await;
    assert_eq!((status, &body["checkpointed"]), (StatusCode::OK, &json!(true)), "{commands}: {body}");
    body
}

/// Delivers at the first wait in the scope, cleans up once and closes.
async fn cleans_up_in_scope(app: &Router, workflow: &str, run: &Value, task: &Value, scope: &str, sequence: i64, kind: &str) -> Value {
    let history = run_history(app, &json!(workflow), run).await;
    let requests = payloads(&history, "CancellationScopeRequested");
    assert_eq!(requests.len(), 1, "{workflow}: {history}");
    let boundary = json!({"scope_id":scope,"request_id":requests[0]["request_id"],"sequence":sequence,"call_kind":kind});
    for route in ["prepare", "deliver"] {
        let (status, body) = call(app, task, &format!("cancellation-scopes/{route}"), boundary.clone()).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
    }
    completes(app, task, json!([clean()])).await;
    finish_clean(app).await;
    let task = claim(app, run).await;
    completes(app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    run_history(app, &json!(workflow), run).await
}

// Server #2085: an SDK checkpoints its earlier steps before it opens a scope.
// With the run's cancellation requested and not yet delivered, the checkpoint
// takes the same steps as a completion.
#[tokio::test]
async fn a_step_checkpointed_before_a_scope_does_not_block_the_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    let steps = [
        ("effect", "SideEffectRecorded", effect()),
        ("marker", "VersionMarkerRecorded", json!({"type":"record_version_marker","change_id":"rate","version":1,"min_supported":-1,"max_supported":1})),
        ("memo", "MemoUpserted", json!({"type":"upsert_memo","entries":envelope(Payload::Map(std::collections::BTreeMap::from([("k".into(), Payload::Long(1))])))})),
        ("attributes", "SearchAttributesUpserted", json!({"type":"upsert_search_attributes","attributes":{"K":"v"}})),
    ];
    for (name, event, step) in steps {
        for started in [false, true] {
            let workflow = format!("checkpoint-{name}-{started}");
            let run = start(&app, &workflow).await["run_id"].clone();
            let mut next = 1;
            if started {
                completes(&app, &claim(&app, &run).await, json!([clean()])).await;
                finish_clean(&app).await;
                next = 2;
            }
            cancel(&app, &database, &workflow).await;
            let task = claim(&app, &run).await;
            let first = checkpoints(&app, &task, "c", next, &json!([step])).await;
            assert_eq!((&first["duplicate"], &first["next_sequence"]), (&json!(false), &json!(next + 1)), "{workflow}: {first}");
            let again = checkpoints(&app, &task, "c", next, &json!([step])).await;
            assert_eq!(again["duplicate"], true, "{workflow}: {again}");
            let scope = opens(&app, &task, next + 1, "root", false).await;
            let history = cleans_up_in_scope(&app, &workflow, &run, &task, &scope, next + 2, "timer").await;
            let sequences: Vec<_> = payloads(&history, event).iter().map(|payload| payload["sequence"].clone()).collect();
            assert_eq!(sequences, [json!(next)], "{workflow}: {history}");
            assert_eq!(payloads(&history, "ActivityScheduled").last().unwrap()["sequence"], next + 3, "{workflow}: {history}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// With Server #2078: the cancellation arrives while the worker runs the task.
// Its checkpoint is recorded, its completion isn't, and the task is delivered
// again. The next worker replays the recorded step and can't record it twice.
#[tokio::test]
async fn a_checkpointed_step_is_applied_once_when_the_completion_is_refused() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    worker(&app).await;
    for requested_first in [false, true] {
        let workflow = format!("checkpoint-refused-{requested_first}");
        let run = start(&app, &workflow).await["run_id"].clone();
        let stale = claim(&app, &run).await;
        if requested_first {
            cancel(&app, &database, &workflow).await;
        }
        checkpoints(&app, &stale, "c", 1, &json!([effect()])).await;
        if !requested_first {
            cancel(&app, &database, &workflow).await;
        }
        let scope = opens(&app, &stale, 2, "root", false).await;
        let signal = json!({"type":"open_signal_wait","signal_name":"go","cancellation_scope_id":scope});
        let answer = call(&app, &stale, "complete", json!({"commands":[signal]})).await;
        claim_is_over(&stale, &answer);

        let task = claim(&app, &run).await;
        assert_eq!(task["task_id"], stale["task_id"], "{task}");
        assert!(task["cancellation_request"].is_object(), "{task}");
        let effects = |history: &Value| payloads(history, "SideEffectRecorded").iter().map(|payload| payload["sequence"].clone()).collect::<Vec<_>>();
        let delivered = json!(task["history_events"]);
        assert_eq!(effects(&delivered), [json!(1)], "{workflow}: the next delivery replays the step: {delivered}");
        // Neither worker can write the step again.
        for (worker, reason) in [(&stale, "workflow_task_attempt_mismatch"), (&task, "cancellation_scope_checkpoint_sequence_mismatch")] {
            let (status, refused) = call(&app, worker, "cancellation-scopes/checkpoint",
                json!({"checkpoint_id":"again","start_sequence":1,"commands":[effect()]})).await;
            assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!(reason)), "{workflow}: {refused}");
        }
        assert_eq!(opens(&app, &task, 2, "root", false).await, scope, "{workflow}");
        let history = cleans_up_in_scope(&app, &workflow, &run, &task, &scope, 3, "signal").await;
        assert_eq!(effects(&history), [json!(1)], "{workflow}: {history}");
        assert_eq!(payloads(&history, "CancellationScopeOpened").len(), 1, "{workflow}: {history}");
    }
    runtime.close().await;
    database.remove().await;
}
