//! Server #2199: a worker has reserved an activity and hasn't confirmed it
//! when the run is cancelled. What the cancellation leaves open still starts,
//! what it may end doesn't, and a refused reservation is free at once.
use super::steps_before_cancellation::{call, cancel, claim, clean, checkpoints, closes_cancelled, completes, delivers, effect, in_group_at, opens, payloads, worker};
use super::strict_cleanup_activities::{acts, count, does, lose, polls, refused, registers, seconds_left, strict};
use super::*;
use std::time::Duration;

/// The next activity task of a worker, reserved or claimed.
pub(super) async fn takes(app: &Router, id: &str, token: &Value) -> Value {
    for _ in 0..200 {
        let task = polls(app, id, token, &format!("{id}-{}", ulid::Ulid::new())).await;
        if task.is_object() {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{id} never got the activity");
}

pub(super) async fn takes_nothing(app: &Router, id: &str, token: &Value, when: &str) {
    for _ in 0..4 {
        let task = polls(app, id, token, &format!("{id}-{}", ulid::Ulid::new())).await;
        assert_eq!(task, Value::Null, "{when}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The workflow says that it waits, as it does in a shield.
pub(super) async fn waits(app: &Router, task: &Value) {
    let (status, body) = call(app, task, "fail", json!({"failure":{"type":"WorkflowTaskWaitingForHistory","message":"waiting"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Every answer that a worker gets while it runs the activity.
async fn runs_to_its_end(app: &Router, task: &Value, token: &Value, avro_json: bool, name: &str) {
    for route in ["heartbeat", "renew-lease", "status", "heartbeat"] {
        if route == "status" {
            let mut query = json!({});
            for field in ["lease_owner", "activity_attempt_id"] {
                query[field] = task[field].clone();
            }
            query["registration_token"] = token.clone();
            let (status, body) = request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/status", task["task_id"].as_str().unwrap()), query, "1.20").await;
            assert_eq!((status, &body["can_continue"], &body["cancel_requested"]), (StatusCode::OK, &json!(true), &json!(false)), "{name}, {route}: {body}");
            continue;
        }
        let answer = does(app, task, token, route, json!({})).await;
        assert_eq!((&answer["can_continue"], &answer["cancel_requested"], &answer["reason"]), (&json!(true), &json!(false), &Value::Null), "{name}, {route}: {answer}");
    }
    let result = if avro_json {
        json!({"codec":"avro-json","value":{"value":{"durable_workflow.protocol.StringValue":{"string":"done"}}}})
    } else {
        envelope(Payload::Null)
    };
    let done = does(app, task, token, "complete", json!({"result":result})).await;
    assert_eq!(done["recorded"], true, "{name}: {done}");
}

/// The activity's lease has only this long left.
async fn expires_in(database: &TestDatabase, task: &Value, seconds: i64) {
    let end = (chrono::Utc::now() + chrono::Duration::seconds(seconds)).format("%Y-%m-%d %H:%M:%S%.6f");
    for (table, field) in [("workflow_tasks", "task_id"), ("activity_attempts", "activity_attempt_id")] {
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET lease_expires_at='{end}' WHERE id='{}'", task[field].as_str().unwrap()))).await;
    }
}

async fn task_status(database: &TestDatabase, task: &Value) -> String {
    let id = task["task_id"].as_str().unwrap();
    let rows = text_rows(database, "SELECT id,status FROM workflow_tasks WHERE task_type='activity'",
        "SELECT id,status FROM workflow_tasks WHERE task_type='activity'",
        "SELECT CAST(id AS CHAR),CAST(status AS CHAR) FROM workflow_tasks WHERE task_type='activity'").await;
    rows.into_iter().find(|(row, _)| row == id).unwrap().1
}

fn abandoned() -> Value {
    let mut step = clean();
    step["cancellation_policy"] = json!("abandon");
    step["schedule_to_close_timeout"] = json!(600);
    step
}

#[tokio::test]
async fn an_activity_that_the_cancellation_leaves_open_starts_although_it_was_reserved_before() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    for avro_json in [false, true] {
        let id = if avro_json { "script" } else { "sdk" };
        let token = registers(&app, id, avro_json).await;
        for case in ["shield", "scope-in-shield", "shield-in-scope", "abandon"] {
            let name = format!("{case}-{id}");
            let run = start(&app, &name).await["run_id"].clone();
            let task = claim(&app, &run).await;
            let mut step = clean();
            match case {
                "abandon" => step = abandoned(),
                "shield" => step["cancellation_scope_id"] = json!(opens(&app, &task, 1, "root", true).await),
                _ => {
                    let outer = opens(&app, &task, 1, "root", case == "scope-in-shield").await;
                    step["cancellation_scope_id"] = json!(opens(&app, &task, 2, &outer, case == "shield-in-scope").await);
                }
            }
            completes(&app, &task, json!([step])).await;
            let reserved = takes(&app, id, &token).await;
            assert_eq!(reserved["admission_required"], true, "{name}: {reserved}");
            let request_id = cancel(&app, &database, &name).await;
            let admitted = does(&app, &reserved, &token, "admit", json!({})).await;
            assert_eq!(admitted["outcome"], "admitted", "{name}: {admitted}");
            assert!(seconds_left(&admitted) > 200, "{name}: the lease of any activity: {admitted}");
            assert_eq!(does(&app, &reserved, &token, "admit", json!({})).await["lease_expires_at"], admitted["lease_expires_at"], "{name}: a repeat");
            // The workflow says that it waits in the shield.
            if case != "abandon" {
                waits(&app, &claim(&app, &run).await).await;
            }
            runs_to_its_end(&app, &reserved, &token, avro_json, &name).await;
            let task = claim(&app, &run).await;
            let next = match case { "abandon" => 2, "shield" => 3, _ => 4 };
            delivers(&app, &task, &request_id, next).await;
            closes_cancelled(&app, &task).await;
            for event in ["ActivityStarted", "ActivityCompleted"] {
                assert_eq!(count(&app, &name, &run, event).await, 1, "{name}: {event}");
            }
        }
        let (status, body) = request(&app, "DELETE", &format!("/api/workers/{id}"), Value::Null).await;
        assert!(status.is_success(), "{body}");
    }
    runtime.close().await;
    database.remove().await;
}

// An activity with `abandon` has a life of its own after its run's
// cancellation, up to its own deadline. It starts in the closed run, whether it
// waited in its queue or a worker had reserved it. Any other end of the run
// takes it back.
#[tokio::test]
async fn an_abandoned_activity_starts_in_a_closed_run_only_after_its_cancellation() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let second = registers(&app, "second", false).await;
    for (case, starts) in [("waiting", true), ("reserved", true), ("given-back", true), ("reserved-terminated", false), ("waiting-terminated", false)] {
        let run = start(&app, case).await["run_id"].clone();
        completes(&app, &claim(&app, &run).await, json!([abandoned()])).await;
        let reserved = if case.starts_with("waiting") { Value::Null } else { takes(&app, "first", &first).await };
        if starts {
            let request_id = cancel(&app, &database, case).await;
            let task = claim(&app, &run).await;
            delivers(&app, &task, &request_id, 2).await;
            closes_cancelled(&app, &task).await;
        } else {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{case}/terminate"), json!({"reason":"stop"})).await;
            assert!(status.is_success(), "{case}: {body}");
        }
        let (_, described) = request(&app, "GET", &format!("/api/workflows/{case}"), Value::Null).await;
        assert_eq!(described["status"], if starts { "cancelled" } else { "terminated" }, "{case}: {described}");
        let (task, token) = match case {
            "reserved" => {
                assert_eq!(does(&app, &reserved, &first, "admit", json!({})).await["outcome"], "admitted", "{case}");
                (reserved, &first)
            }
            "given-back" => {
                assert_eq!(does(&app, &reserved, &first, "release", json!({})).await["outcome"], "released", "{case}");
                let task = takes(&app, "second", &second).await;
                does(&app, &task, &second, "admit", json!({})).await;
                (task, &second)
            }
            "waiting" => {
                let task = takes(&app, "second", &second).await;
                does(&app, &task, &second, "admit", json!({})).await;
                (task, &second)
            }
            _ => {
                if reserved.is_object() {
                    let (status, body) = acts(&app, &reserved, &first, "admit", json!({})).await;
                    assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
                }
                takes_nothing(&app, "second", &second, case).await;
                assert_eq!(count(&app, case, &run, "ActivityStarted").await, 0, "{case}");
                continue;
            }
        };
        runs_to_its_end(&app, &task, token, false, case).await;
        for event in ["ActivityStarted", "ActivityCompleted"] {
            assert_eq!(count(&app, case, &run, event).await, 1, "{case}: {event}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

// The parent's cancellation reaches its child, whose step stands in a shield.
#[tokio::test]
async fn a_shield_in_a_child_that_its_parent_cancels_holds_for_a_reserved_activity() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let token = registers(&app, "sdk", false).await;
    let parent = start(&app, "parent").await["run_id"].clone();
    completes(&app, &claim(&app, &parent).await, json!([{"type":"start_child_workflow","workflow_type":"echo","queue":"test",
        "arguments":envelope(Payload::Array(vec![])),"cancellation_policy":"wait_cancellation_completed"}])).await;
    let task = cooperative_poll(&app, "workflow").await;
    let (child, workflow) = (task["run_id"].clone(), task["workflow_id"].as_str().unwrap().to_owned());
    assert_ne!(child, parent, "{task}");
    let mut step = clean();
    step["cancellation_scope_id"] = json!(opens(&app, &task, 1, "root", true).await);
    completes(&app, &task, json!([step])).await;
    let reserved = takes(&app, "sdk", &token).await;
    let request_id = cancel(&app, &database, "parent").await;
    let held = claim(&app, &parent).await;
    let (status, body) = call(&app, &held, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"child"})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::OK, &json!("cancellation_waiting_for_child")), "{body}");

    assert_eq!(does(&app, &reserved, &token, "admit", json!({})).await["outcome"], "admitted");
    let task = claim(&app, &child).await;
    assert!(task["cancellation_request"].is_object(), "{task}");
    waits(&app, &task).await;
    runs_to_its_end(&app, &reserved, &token, false, "child").await;
    let task = claim(&app, &child).await;
    delivers(&app, &task, &task["cancellation_request"]["request_id"], 3).await;
    closes_cancelled(&app, &task).await;
    assert_eq!(count(&app, &workflow, &child, "ActivityCompleted").await, 1);
    runtime.close().await;
    database.remove().await;
}

// Until the workflow has its cancellation, nobody starts an activity that the
// cancellation may end. What it left open then starts at once.
#[tokio::test]
async fn an_activity_that_the_cancellation_may_end_waits_for_the_workflow() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let second = registers(&app, "second", false).await;
    for route in ["admit", "release", "never reserved"] {
        for ending in ["ended", "beside", "awaited-in-a-shield", "another-step-in-a-shield"] {
            let name = format!("{route}-{ending}").replace(' ', "-");
            let run = start(&app, &name).await["run_id"].clone();
            let task = claim(&app, &run).await;
            let mut commands = json!([clean()]);
            if ending == "beside" {
                commands.as_array_mut().unwrap().push(json!({"type":"start_timer","delay_seconds":3600}));
            }
            completes(&app, &task, commands).await;
            let reserved = if route == "never reserved" { Value::Null } else { takes(&app, "first", &first).await };
            let request_id = cancel(&app, &database, &name).await;
            if route == "never reserved" {
                // Still in its queue.
            } else if route == "admit" {
                refused(&app, &reserved, &first, "admit", "activity_delivery_cancelled").await;
                assert_eq!(task_status(&database, &reserved).await, "ready", "{name}: the reservation is free");
                assert_eq!(does(&app, &reserved, &first, "release", json!({})).await["outcome"], "released", "{name}");
                refused(&app, &reserved, &first, "admit", "stale_activity_delivery").await;
            } else {
                assert_eq!(does(&app, &reserved, &first, "release", json!({})).await["outcome"], "released", "{name}");
            }
            takes_nothing(&app, "second", &second, &format!("{name}, before the workflow's task")).await;
            let task = claim(&app, &run).await;
            takes_nothing(&app, "second", &second, &format!("{name}, during the workflow's task")).await;
            match ending {
                "ended" => {
                    let (status, body) = call(&app, &task, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"activity"})).await;
                    assert_eq!((status, &body["delivered"]), (StatusCode::OK, &json!(true)), "{body}");
                    takes_nothing(&app, "second", &second, &name).await;
                    closes_cancelled(&app, &task).await;
                    assert_eq!(count(&app, &name, &run, "ActivityStarted").await, 0, "{name}");
                    continue;
                }
                "beside" => delivers(&app, &task, &request_id, 2).await,
                // The workflow waits for the activity inside a shield.
                "awaited-in-a-shield" => waits(&app, &task).await,
                _ => {
                    completes(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
                    takes_nothing(&app, "second", &second, &format!("{name}, before the next answer")).await;
                    waits(&app, &claim(&app, &run).await).await;
                }
            }
            eprintln!("{name}: takes the activity");
            let taken = takes(&app, "second", &second).await;
            assert_eq!(taken["attempt_number"], 1, "{name}: {taken}");
            assert!(reserved.is_null() || taken["task_id"] == reserved["task_id"], "{name}: {taken}");
            does(&app, &taken, &second, "admit", json!({})).await;
            does(&app, &taken, &second, "complete", json!({"result":envelope(Payload::Null)})).await;
            if ending == "beside" {
                closes_cancelled(&app, &task).await;
            } else {
                let task = claim(&app, &run).await;
                delivers(&app, &task, &request_id, if ending == "awaited-in-a-shield" { 2 } else { 3 }).await;
                closes_cancelled(&app, &task).await;
            }
            assert_eq!(count(&app, &name, &run, "ActivityStarted").await, 1, "{name}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

async fn until(app: &Router, workflow: &str, run: &Value, kind: &str, times: usize) {
    for _ in 0..400 {
        if count(app, workflow, run, kind).await >= times {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{workflow}: no {kind}");
}

async fn starts_clean(app: &Router, id: &str, token: &Value) -> Value {
    let task = takes(app, id, token).await;
    does(app, &task, token, "admit", json!({})).await;
    task
}

async fn ends_clean(app: &Router, task: &Value, token: &Value) {
    does(app, task, token, "complete", json!({"result":envelope(Payload::Null)})).await;
}

/// A run whose race is over, and whose losing timer has fired since. Its next
/// task, and the command that cancels that timer: the Server takes it, and it
/// records nothing.
async fn cancels_a_fired_timer(app: &Router, name: &str, token: &Value) -> (Value, Value, Value) {
    let run = start(app, name).await["run_id"].clone();
    let race = json!([in_group_at(1, json!({"type":"start_timer","delay_seconds":1}), 0, true), in_group_at(1, clean(), 1, true)]);
    completes(app, &claim(app, &run).await, race).await;
    ends_clean(app, &starts_clean(app, "first", token).await, token).await;
    let task = claim(app, &run).await;
    until(app, name, &run, "TimerFired", 1).await;
    let timer = payloads(&run_history(app, &json!(name), &run).await, "TimerScheduled")[0].clone();
    let nothing = json!({"type":"cancel_selection_operation","selection_group_id":timer["parallel_group_id"],
        "member_key":timer["selection_member_key"],"member_index":0,"member_base_sequence":1,"member_size":1,
        "operation_kind":"timer","operation_identity":timer["timer_id"]});
    (run, task, nothing)
}

async fn signals(app: &Router, workflow: &str) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/go"), json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

// The workflow waits in a shield, and sends a command in every task that
// records nothing. That is the same as an answer that it waits: it gets no
// further task for its cancellation, and the lost activity's next attempt
// starts. A worker that waits without knowing of the request gets one more.
#[tokio::test]
async fn an_answer_that_records_nothing_gets_no_further_task_and_the_retry_starts() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let second = registers(&app, "second", false).await;
    for name in ["asked-before-the-task", "asked-during-the-task"] {
        let (run, task, nothing) = cancels_a_fired_timer(&app, name, &first).await;
        let mut step = clean();
        step["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
        completes(&app, &task, json!([nothing, step])).await;
        let lost = starts_clean(&app, "first", &first).await;
        let request_id = if name == "asked-before-the-task" {
            cancel(&app, &database, name).await
        } else {
            signals(&app, name).await;
            let task = claim(&app, &run).await;
            let request_id = cancel(&app, &database, name).await;
            waits(&app, &task).await;
            request_id
        };
        let task = claim(&app, &run).await;
        assert!(task["cancellation_request"].is_object(), "{name}: {task}");
        lose(&database, &lost).await;
        until(&app, name, &run, "ActivityRetryScheduled", 1).await;
        takes_nothing(&app, "second", &second, &format!("{name}, before the workflow's answer")).await;
        let answer = completes(&app, &task, json!([nothing])).await;
        assert_eq!(answer["created_task_ids"], json!([]), "{name}: {answer}");

        let retry = starts_clean(&app, "second", &second).await;
        assert_eq!(retry["attempt_number"], 2, "{name}: {retry}");
        ends_clean(&app, &retry, &second).await;
        let task = claim(&app, &run).await;
        delivers(&app, &task, &request_id, 4).await;
        closes_cancelled(&app, &task).await;
    }
    runtime.close().await;
    database.remove().await;
}

// What happens while such an answer is on its way still brings the workflow its
// next task, and so does a task that records a step,
// with its answer or before it.
#[tokio::test]
async fn whatever_goes_on_during_an_answer_that_records_nothing_brings_the_next_task() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    for name in ["a-signal", "a-timer", "an-activity", "a-step", "a-checkpoint"] {
        let (run, task, nothing) = cancels_a_fired_timer(&app, name, &first).await;
        let timer = json!({"type":"start_timer","delay_seconds":if name == "a-timer" { 1 } else { 3600 }});
        completes(&app, &task, json!([nothing, clean(), timer])).await;
        let running = starts_clean(&app, "first", &first).await;
        let request_id = cancel(&app, &database, name).await;
        let task = claim(&app, &run).await;
        let mut answer = json!([nothing]);
        match name {
            "a-signal" => signals(&app, name).await,
            "a-timer" => until(&app, name, &run, "TimerFired", 2).await,
            "an-activity" => ends_clean(&app, &running, &first).await,
            "a-checkpoint" => {
                checkpoints(&app, &task, "part", 5, &json!([effect()])).await;
            }
            _ => answer = json!([nothing, effect()]),
        }
        completes(&app, &task, answer).await;
        let task = claim(&app, &run).await;
        delivers(&app, &task, &request_id, if matches!(name, "a-step" | "a-checkpoint") { 6 } else { 5 }).await;
        closes_cancelled(&app, &task).await;
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_reservation_refused_for_its_deadline_is_free_too() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let token = registers(&app, "sdk", false).await;
    let run = start(&app, "late").await["run_id"].clone();
    let mut step = clean();
    step["schedule_to_start_timeout"] = json!(1);
    completes(&app, &claim(&app, &run).await, json!([step])).await;
    let reserved = takes(&app, "sdk", &token).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // The deadline's own pass can end the activity first.
    let (status, body) = acts(&app, &reserved, &token, "admit", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_ne!(task_status(&database, &reserved).await, "leased", "{body}");
    assert_eq!(count(&app, "late", &run, "ActivityStarted").await, 0);
    runtime.close().await;
    database.remove().await;
}

// The lease in a cleanup is the same for the claim, the heartbeat and the
// renewal. It is long enough for a database that hangs, and short enough that
// another worker can still finish the step after this one is lost.
#[tokio::test]
async fn a_cancellation_shortens_only_the_leases_that_begin_after_it() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let second = registers(&app, "second", false).await;

    // Started before the cancellation, in a shield or not: the cancellation
    // changes nothing about its lease, also when it was about to end.
    let run = start(&app, "ending").await["run_id"].clone();
    completes(&app, &claim(&app, &run).await, json!([clean()])).await;
    let ending = takes(&app, "first", &first).await;
    does(&app, &ending, &first, "admit", json!({})).await;
    cancel(&app, &database, "ending").await;
    waits(&app, &claim(&app, &run).await).await;
    let run = start(&app, "running").await["run_id"].clone();
    let task = claim(&app, &run).await;
    let mut step = clean();
    step["cancellation_scope_id"] = json!(opens(&app, &task, 1, "root", true).await);
    completes(&app, &task, json!([step])).await;
    let running = takes(&app, "first", &first).await;
    let admitted = does(&app, &running, &first, "admit", json!({})).await;
    assert!(seconds_left(&admitted) > 200, "{admitted}");
    let request_id = cancel(&app, &database, "running").await;
    for task in [&ending, &running] {
        for route in ["heartbeat", "renew-lease"] {
            expires_in(&database, task, 20).await;
            let answer = does(&app, task, &first, route, json!({})).await;
            assert!(seconds_left(&answer) > 200, "{route}: {answer}");
        }
    }
    waits(&app, &claim(&app, &run).await).await;
    does(&app, &running, &first, "complete", json!({"result":envelope(Payload::Null)})).await;
    let task = claim(&app, &run).await;
    delivers(&app, &task, &request_id, 3).await;

    // A step of the cleanup, whose first worker is lost after a renewal.
    let mut step = clean();
    step["retry_policy"] = json!({"max_attempts":2,"backoff_seconds":[0]});
    completes(&app, &task, json!([step])).await;
    let taken = takes(&app, "first", &first).await;
    let admitted = does(&app, &taken, &first, "admit", json!({})).await;
    assert!((45..=60).contains(&seconds_left(&admitted)), "{admitted}");
    for route in ["heartbeat", "renew-lease", "heartbeat"] {
        let answer = does(&app, &taken, &first, route, json!({})).await;
        assert!((45..=60).contains(&seconds_left(&answer)), "{route}: {answer}");
    }
    lose(&database, &taken).await;
    let again = takes(&app, "second", &second).await;
    assert_eq!(again["attempt_number"], 2, "{again}");
    does(&app, &again, &second, "admit", json!({})).await;
    does(&app, &again, &second, "complete", json!({"result":envelope(Payload::Null)})).await;
    closes_cancelled(&app, &claim(&app, &run).await).await;
    let history = run_history(&app, &json!("running"), &run).await;
    assert_eq!(payloads(&history, "WorkflowCancelled")[0]["cancellation_cleanup"]["outcome"], "completed", "{history}");
    runtime.close().await;
    database.remove().await;
}

// A worker that sends a heartbeat now and then and doesn't renew. Its lease is
// still there after longer than a cancelled run gave it before.
#[tokio::test]
async fn a_heartbeat_in_a_cancelled_run_does_not_end_the_lease_of_a_shielded_activity() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let run = start(&app, "slow").await["run_id"].clone();
    let task = claim(&app, &run).await;
    let mut step = clean();
    step["cancellation_scope_id"] = json!(opens(&app, &task, 1, "root", true).await);
    step["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
    completes(&app, &task, json!([step])).await;
    let running = takes(&app, "first", &first).await;
    does(&app, &running, &first, "admit", json!({})).await;
    cancel(&app, &database, "slow").await;
    does(&app, &running, &first, "heartbeat", json!({})).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    let second = registers(&app, "second", false).await;
    takes_nothing(&app, "second", &second, "the first worker still runs it").await;
    does(&app, &running, &first, "complete", json!({"result":envelope(Payload::Null)})).await;
    assert_eq!(count(&app, "slow", &run, "ActivityStarted").await, 1);
    runtime.close().await;
    database.remove().await;
}
