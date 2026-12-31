//! Server #2331: a signal that the workflow can't read doesn't block the run.
//! The worker says so, the Server withdraws the signal, and the run goes on as
//! if it hadn't come.
use super::blocked_runs::attention;
use super::message_streams::{append, complete, deliveries, receive, streams};
use super::query_open_tasks::{admitted_poll, query_request};
use super::selections::{child_and_signal_selection, nested_child_selection, selection_pair};
use super::task_retry::{report, rows};
use super::*;
use std::time::Duration;

async fn setup(workflow: &str) -> (TestDatabase, Router, Value) {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({
        "worker_id":"reader","task_queue":"test","runtime":"php","capabilities":["workflow_updates","message_streams","query_tasks"],
        "supported_workflow_types":["echo"],"supported_activity_types":["activity-echo"],
        "workflow_command_contracts":{"echo":{"queries":["state"],"signals":["first","go"],"updates":["set"],"update_validators":[]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let run = start(&app, workflow).await;
    (database, app, run)
}

async fn send(app: &Router, run: &Value, name: &str, value: i64) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{}/signal/{name}", run["workflow_id"].as_str().unwrap()),
        json!({"input":envelope(Payload::Array(vec![Payload::Long(value)]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

async fn waits_for(app: &Router, commands: Value) {
    let task = poll(app, "reader", "workflow").await;
    let (status, body) = finish_task(app, &task, commands).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn received(task: &Value, value: i64) -> i64 {
    let arguments = envelope(Payload::Array(vec![Payload::Long(value)]));
    task["history_events"].as_array().unwrap().iter()
        .find(|event| event["event_type"] == "SignalReceived" && event["payload"]["arguments"] == arguments)
        .unwrap_or_else(|| panic!("no signal {value}: {task}"))["sequence"].as_i64().unwrap()
}

/// The worker says that the signal with this value doesn't fit.
async fn unfit(app: &Router, task: &Value, value: i64) -> Value {
    let (status, body) = report(app, task, json!({"lease_owner":"reader","workflow_task_attempt":task["workflow_task_attempt"],
        "failure":{"message":"The argument of signal first isn't a string.","type":"InvalidSignalArguments",
            "reason":"invalid_signal_arguments","sequence":received(task, value)}})).await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    body
}

async fn events_of(app: &Router, run: &Value, kind: &str) -> Vec<Value> {
    run_history(app, &run["workflow_id"], &run["run_id"]).await.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == kind).cloned().collect()
}

fn values(task: &Value) -> Vec<Value> {
    applied(task).iter().filter(|event| event["event_type"] == "SignalApplied").map(|event| {
        task["history_events"].as_array().unwrap().iter()
            .find(|other| other["event_type"] == "SignalReceived" && other["payload"]["signal_id"] == event["payload"]["signal_id"])
            .unwrap()["payload"]["arguments"].clone()
    }).collect()
}

fn value(value: i64) -> Value {
    envelope(Payload::Array(vec![Payload::Long(value)]))
}

#[tokio::test]
async fn the_wait_takes_the_next_signal_in_place_of_one_that_does_not_fit() {
    let (database, app, run) = setup("unfit").await;
    waits_for(&app, json!([{"type":"open_signal_wait","signal_name":"first"}])).await;
    send(&app, &run, "first", 1).await;
    let task = poll(&app, "reader", "workflow").await;
    let wait = applied_wait(&task);
    assert!(wait.is_string(), "{task}");
    let answer = unfit(&app, &task, 1).await;
    assert_ne!(answer["next_task_id"], task["task_id"], "{answer}");

    // One entry names what no longer counts. The events themselves stay.
    let rejected = events_of(&app, &run, "SignalRejected").await;
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["payload"]["rejection_reason"], "invalid_signal_arguments");
    let applied = events_of(&app, &run, "SignalApplied").await;
    assert_eq!(rejected[0]["payload"]["withdrawn_history_sequences"], json!([received(&task, 1), applied[0]["sequence"]]));

    // The diagnostics say why the task failed.
    let path = format!("/api/workflows/unfit/runs/{}/debug", run["run_id"].as_str().unwrap());
    let (_, debug) = request(&app, "GET", &path, Value::Null).await;
    let failure = &debug["latest_workflow_task_failure"];
    assert_eq!((&failure["reason"], &failure["sequence"], &failure["replay_blocked"]),
        (&json!("invalid_signal_arguments"), &json!(received(&task, 1)), &json!(false)), "{failure}");

    // The run isn't blocked, and it waits again.
    assert_eq!(attention(&app, "unfit").await, Value::Null);
    let again = poll(&app, "reader", "workflow").await;
    assert_eq!((&again["task_id"], &again["workflow_task_attempt"]), (&answer["next_task_id"], &json!(1)), "{again}");
    still_waiting(&app, &again).await;
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_run_waits WHERE kind='signal' AND status='open' AND resolved_at IS NULL").await, 1);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_signal_records WHERE status='rejected' AND rejection_reason='invalid_signal_arguments' AND applied_at IS NULL").await, 1);

    // A new process reads the same history.
    let app = router(database.open().await.unwrap());
    send(&app, &run, "first", 2).await;
    let next = poll(&app, "reader", "workflow").await;
    assert_eq!((applied_wait(&next), values(&next)), (wait, vec![value(2)]), "{next}");
    let (status, body) = finish_task(&app, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
}

#[tokio::test]
async fn the_time_limit_of_the_wait_keeps_its_end() {
    for seconds in [1, 600] {
        let (database, app, run) = setup("unfit-limit").await;
        waits_for(&app, json!([{"type":"open_signal_wait","signal_name":"first","timeout_seconds":seconds}])).await;
        send(&app, &run, "first", 1).await;
        let task = poll(&app, "reader", "workflow").await;
        assert_eq!(events_of(&app, &run, "TimerCancelled").await.len(), 1);
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        unfit(&app, &task, 1).await;
        assert_eq!(events_of(&app, &run, "SignalRejected").await[0]["payload"]["withdrawn_history_sequences"].as_array().unwrap().len(), 3);
        let again = poll(&app, "reader", "workflow").await;
        still_waiting(&app, &again).await;
        if seconds == 1 {
            let ended = poll_with_timeout(&app, "reader", "workflow", 3).await;
            assert_eq!(ended["resume_source_kind"], "timer", "{ended}");
            let fired = events_of(&app, &run, "TimerFired").await;
            assert_eq!(fired.len(), 1);
            assert_eq!(fired[0]["payload"]["timer_id"], events_of(&app, &run, "TimerScheduled").await[0]["payload"]["timer_id"]);
        } else {
            assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_run_waits WHERE kind='signal' AND status='open' AND resume_source_kind='timer' AND summary LIKE '%timeout after%'").await, 1);
            send(&app, &run, "first", 2).await;
            assert_eq!(values(&poll(&app, "reader", "workflow").await), [value(2)]);
            assert_eq!(events_of(&app, &run, "TimerCancelled").await.len(), 2);
        }
    }
}

#[tokio::test]
async fn a_child_that_ended_before_the_withdrawal_wins_the_race() {
    for child_ends in [true, false] {
        let (_database, app, run) = setup("unfit-race").await;
        register(&app, "child-worker", json!(["selection-child"]), json!([])).await;
        waits_for(&app, child_and_signal_selection()).await;
        let child = poll(&app, "child-worker", "workflow").await;
        send(&app, &run, "first", 1).await;
        let task = poll(&app, "reader", "workflow").await;
        assert_eq!(events_of(&app, &run, "SelectionResolved").await.len(), 1);
        let end_child = || async {
            let (status, body) = finish_task(&app, &child, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        if child_ends {
            end_child().await;
        }
        unfit(&app, &task, 1).await;
        let again = poll(&app, "reader", "workflow").await;
        if !child_ends {
            // Nobody has won. The child runs on, and wins when it ends.
            assert_eq!(events_of(&app, &run, "SelectionResolved").await.len(), 1);
            still_waiting(&app, &again).await;
            end_child().await;
        }
        let winners = events_of(&app, &run, "SelectionResolved").await;
        assert_eq!(winners.len(), 2, "{winners:?}");
        assert_eq!((&winners[0]["payload"]["operation_kind"], &winners[1]["payload"]["operation_kind"]), (&json!("signal"), &json!("child")));
        assert_eq!(winners[1]["payload"]["resolution_event_type"], "ChildRunCompleted");
    }
}

/// A group of children wins only with its last child.
#[tokio::test]
async fn a_group_that_ended_before_the_withdrawal_wins_the_race() {
    for ended in [1, 2] {
        let (_database, app, run) = setup("unfit-group").await;
        register(&app, "child-worker", json!(["selection-child"]), json!([])).await;
        waits_for(&app, nested_child_selection(true)).await;
        let children = [poll(&app, "child-worker", "workflow").await, poll(&app, "child-worker", "workflow").await];
        send(&app, &run, "first", 1).await;
        let task = poll(&app, "reader", "workflow").await;
        for child in &children[..ended] {
            let (status, body) = finish_task(&app, child, json!([{"type":"complete_workflow","result":envelope(Payload::Long(7))}])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        unfit(&app, &task, 1).await;
        let winners = events_of(&app, &run, "SelectionResolved").await;
        assert_eq!(winners.len(), ended, "{winners:?}");
        if ended == 2 {
            assert_eq!(winners[1]["payload"]["operation_kind"], "group");
        }
    }
}

#[tokio::test]
async fn later_messages_of_the_same_task_are_applied_again_in_order() {
    let (_database, app, run) = setup("unfit-many").await;
    waits_for(&app, json!([{"type":"open_signal_wait","signal_name":"first"}])).await;
    send(&app, &run, "first", 1).await;
    let (status, update) = request(&app, "POST", "/api/workflows/unfit-many/update/set",
        json!({"input":value(5),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    send(&app, &run, "first", 2).await;
    let task = poll(&app, "reader", "workflow").await;
    assert_eq!(applied_updates(&task).len(), 1, "{task}");
    unfit(&app, &task, 1).await;
    let again = poll(&app, "reader", "workflow").await;
    let kinds: Vec<_> = applied(&again).iter().map(|event| event["event_type"].clone()).collect();
    assert_eq!(kinds, ["UpdateApplied", "SignalApplied"], "{again}");
    assert_eq!((values(&again), applied_wait(&again).is_string()), (vec![value(2)], true), "{again}");
    let (status, body) = finish_task(&app, &again, json!([
        {"type":"complete_update","update_id":applied(&again)[0]["payload"]["update_id"],"result":envelope(Payload::Null)},
        {"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
}

/// The messages of a stream go back, too. The run's own position in its inbox only moves forward, and history says it
/// once. The position in the stream comes from the worker's completion, so the next run gets what this one hasn't read.
#[tokio::test]
async fn a_stream_behind_the_signal_keeps_its_place_across_continue_as_new() {
    let (_database, app, run) = setup("unfit-stream").await;
    let mut waits = json!([{"type":"open_signal_wait","signal_name":"first"}]);
    waits.as_array_mut().unwrap().extend(receive(0).as_array().unwrap().iter().cloned());
    waits_for(&app, waits).await;
    send(&app, &run, "first", 1).await;
    for message in ["m1", "m2"] {
        assert_eq!(append(&app, "unfit-stream", "orders", json!({"message_id":message,"input":[1]})).await.0, StatusCode::ACCEPTED);
    }
    let task = poll(&app, "reader", "workflow").await;
    assert_eq!(applied(&task).len(), 3, "{task}");
    let cursors = events_of(&app, &run, "MessageCursorAdvanced").await;
    assert_eq!(cursors.len(), 1);
    unfit(&app, &task, 1).await;

    let again = poll(&app, "reader", "workflow").await;
    assert_eq!(applied(&again).len(), 2, "{again}");
    assert_eq!(events_of(&app, &run, "MessageCursorAdvanced").await, cursors, "the position is recorded once");
    let read = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":1}]});
    let (status, body) = complete(&app, &again, json!([{"type":"resolve_condition_wait","sequence":2},
        {"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]), read, "1.20").await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");

    let next = poll(&app, "reader", "workflow").await;
    assert_ne!(next["run_id"], run["run_id"], "{next}");
    assert_eq!(deliveries(&next["history_events"]), [("cursor".into(), "orders".into(), "1".into()), ("message".into(), "orders".into(), "m2".into())]);
    // The rejected signal stays with the run that rejected it.
    let received: Vec<_> = next["history_events"].as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived" && event["payload"]["signal_name"] == "first").collect();
    assert!(received.is_empty(), "{next}");
    let read = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":2}]});
    let (status, body) = complete(&app, &next, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}]), read, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let orders = &streams(&app, "unfit-stream").await["streams"][0];
    assert_eq!((&orders["cursor_position"], &orders["pending_count"]), (&json!(2), &json!(0)), "{orders}");
}

/// Only another signal, a child or a group of children can race a signal. So a `TimerFired` in such a race is always
/// the time limit of a signal wait, and `settle_race_again` relies on that.
#[tokio::test]
async fn a_signal_never_races_a_plain_timer() {
    let (_database, app, run) = setup("unfit-timer").await;
    let task = poll(&app, "reader", "workflow").await;
    let signal = || json!({"type":"open_signal_wait","signal_name":"first"});
    let timer = || json!({"type":"start_timer","delay_seconds":5});
    for pair in [[(signal(), "signal", "signal"), (timer(), "timer", "timer")], [(timer(), "timer", "timer"), (signal(), "signal", "signal")]] {
        let (status, body) = finish_task(&app, &task, selection_pair(1, "mixed", pair)).await;
        assert_eq!((status, &body["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("development_selection_shape_unqualified")), "{body}");
    }
    assert!(events_of(&app, &run, "TimerScheduled").await.is_empty());
}

/// Two signals in a race, and the time limit of the other one has fired before the withdrawal.
#[tokio::test]
async fn the_time_limit_of_the_other_signal_wins_the_race() {
    let (_database, app, run) = setup("unfit-limits").await;
    let wait = |name: &str, seconds: Option<i64>| {
        let mut command = json!({"type":"open_signal_wait","signal_name":name});
        if let Some(seconds) = seconds {
            command["timeout_seconds"] = json!(seconds);
        }
        command
    };
    waits_for(&app, selection_pair(1, "signal", [(wait("first", None), "first", "signal"), (wait("go", Some(1)), "go", "signal")])).await;
    send(&app, &run, "first", 1).await;
    let task = poll(&app, "reader", "workflow").await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while events_of(&app, &run, "TimerFired").await.is_empty() {
        assert!(std::time::Instant::now() < deadline, "the time limit never fired");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    unfit(&app, &task, 1).await;
    let winners = events_of(&app, &run, "SelectionResolved").await;
    assert_eq!(winners.len(), 2, "{winners:?}");
    assert_eq!((&winners[1]["payload"]["resolution_event_type"], &winners[1]["payload"]["member_key"]), (&json!("TimerFired"), &json!("go")));
}

/// A signal that no wait took, for a handler or a condition, leaves the others as they are.
#[tokio::test]
async fn a_signal_for_a_handler_is_withdrawn_alone() {
    let (_database, app, run) = setup("unfit-handler").await;
    waits_for(&app, json!([{"type":"open_condition_wait","condition_key":"ready"}])).await;
    send(&app, &run, "go", 1).await;
    send(&app, &run, "go", 2).await;
    let task = poll(&app, "reader", "workflow").await;
    assert_eq!(values(&task), [value(1), value(2)], "{task}");
    unfit(&app, &task, 1).await;
    let applied = events_of(&app, &run, "SignalApplied").await;
    assert_eq!(events_of(&app, &run, "SignalRejected").await[0]["payload"]["withdrawn_history_sequences"],
        json!([received(&task, 1), applied[0]["sequence"]]));
    let again = poll(&app, "reader", "workflow").await;
    // The second one can be unfit, too.
    unfit(&app, &again, 2).await;
    assert_eq!(events_of(&app, &run, "SignalApplied").await.len(), 2, "nothing is applied twice");
    let last = poll(&app, "reader", "workflow").await;
    let (status, body) = finish_task(&app, &last, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The next task says again what woke the run, and a query waits for it as before. If the signal came first, the task was
/// the signal's. An activity and a time limit then have a task of their own, and it comes next. Beside an open task, a
/// child and an update get none, and a query waits for neither the signal's task nor the next one.
#[tokio::test]
async fn the_next_task_takes_over_what_woke_the_run() {
    let arguments = envelope(Payload::Array(vec![]));
    let causes = [
        ("timer", json!({"type":"open_signal_wait","signal_name":"first","timeout_seconds":1})),
        ("activity", json!({"type":"schedule_activity","activity_type":"activity-echo","queue":"test","arguments":arguments})),
        ("child", json!({"type":"start_child_workflow","workflow_type":"selection-child","payload_codec":"avro","arguments":arguments})),
        ("update", json!({"type":"open_condition_wait","condition_key":"ready"})),
    ];
    for (cause, command, signal_first) in causes.into_iter().flat_map(|(cause, command)| [(cause, command.clone(), false), (cause, command, true)]) {
        let case = format!("{cause}, signal first: {signal_first}");
        let (_database, app, run) = setup("unfit-wake").await;
        register(&app, "child-worker", json!(["selection-child"]), json!([])).await;
        waits_for(&app, json!([command])).await;
        if signal_first {
            send(&app, &run, "go", 1).await;
        }
        match cause {
            "timer" => while events_of(&app, &run, "TimerFired").await.is_empty() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
            "activity" => {
                let activity = poll(&app, "reader", "activity").await;
                let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
                    json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":"reader","result":envelope(Payload::Null)})).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            "child" => {
                let child = poll(&app, "child-worker", "workflow").await;
                let (status, body) = finish_task(&app, &child, json!([{"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            _ => {
                let (status, body) = request(&app, "POST", "/api/workflows/unfit-wake/update/set", json!({"input":value(5),"wait_for":"accepted"})).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            }
        }
        if !signal_first {
            send(&app, &run, "go", 1).await;
        }
        let asks = async || {
            let query = query_request(&app, "unfit-wake", &run["run_id"]);
            let answer = admitted_poll(&app, "reader", 1).await["poll_status"].clone();
            query.abort();
            answer
        };
        let own_task = !signal_first || matches!(cause, "timer" | "activity");
        let waits = if own_task { "workflow_task_pending" } else { "leased" };
        assert_eq!(asks().await, waits, "{case}");
        let task = poll(&app, "reader", "workflow").await;
        assert_eq!(values(&task), [value(1)], "{case}: {task}");
        // A task made for a message doesn't tell its worker so.
        let silent = ["workflow_wait_kind", "resume_source_id", "activity_execution_id"].iter().all(|field| task[field].is_null());
        assert_eq!(silent, signal_first || cause == "update", "{case}: {task}");
        let answer = unfit(&app, &task, 1).await;
        assert_eq!(asks().await, waits, "{case}");

        if cause == "update" {
            // The update is applied, so a worker without its handler doesn't get the task.
            register(&app, "without-updates", json!(["echo"]), json!([])).await;
            assert!(poll(&app, "without-updates", "workflow").await.is_null(), "{case}");
        }
        let again = poll(&app, "reader", "workflow").await;
        assert_eq!((&again["task_id"], &again["workflow_task_attempt"]), (&answer["next_task_id"], &json!(1)), "{case}: {again}");
        for field in ["workflow_wait_kind", "open_wait_id", "resume_source_kind", "resume_source_id", "workflow_command_id", "activity_execution_id",
            "activity_attempt_id", "activity_type", "child_call_id", "child_workflow_run_id", "workflow_sequence", "workflow_event_type", "timer_id",
            "condition_wait_id", "condition_key", "condition_definition_fingerprint"] {
            assert!(signal_first || again[field] == task[field], "{case}: {field}: {again}");
        }
        assert_eq!(again["resume_source_kind"].is_null(), !own_task || cause == "update", "{case}: {again}");
    }
}

/// What the workflow did after the signal can't be taken back.
#[tokio::test]
async fn a_signal_that_the_workflow_has_acted_on_stays() {
    let (_database, app, run) = setup("unfit-late").await;
    waits_for(&app, json!([{"type":"open_signal_wait","signal_name":"first"}])).await;
    send(&app, &run, "first", 1).await;
    waits_for(&app, json!([{"type":"schedule_activity","activity_type":"activity-echo","queue":"test","arguments":envelope(Payload::Array(vec![]))}])).await;
    let activity = poll(&app, "reader", "activity").await;
    let (status, body) = request(&app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":"reader","result":envelope(Payload::Null)})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = poll(&app, "reader", "workflow").await;
    unfit(&app, &task, 1).await;
    assert!(events_of(&app, &run, "SignalRejected").await.is_empty());
    assert_eq!(attention(&app, "unfit-late").await["reason"], "workflow_replay_blocked");
}
