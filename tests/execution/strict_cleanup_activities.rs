//! A strict Avro JSON worker gets the activities of a cancelled run's cleanup
//! as it gets any other: reserved, in Avro JSON, and started when it confirms.
//! Workers that read binary Avro confirm them too, if they can.
use super::steps_before_cancellation::{call, cancel, clean, closes_cancelled, completes, delivers, finish_clean, opens, payloads, worker};
use super::*;
use durable_workflow_server::runtime::StructuralLimits;

const PROTOCOL: &str = "1.20";
const LONG_AGO: &str = "'2020-01-02 03:04:05.000000'";

pub(super) fn strict(runtime: Runtime) -> Runtime {
    runtime
        .with_avro_json_activity_poll(true)
        .with_avro_json_activity_worker_input(true)
        .with_avro_json_strict_activity_workers(true)
        .with_structural_limits(StructuralLimits { payload_bytes: Some(4096), ..Default::default() })
}

/// Registers a worker for `clean` that confirms what it takes. Its token.
pub(super) async fn registers(app: &Router, id: &str, strict: bool) -> Value {
    let capabilities = if strict {
        json!(["avro_json_strict_v1", "avro_json_activity_arguments_v2", "activity_delivery_release_v1"])
    } else {
        json!(["activity_delivery_release_v1"])
    };
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id":id,"task_queue":"test","runtime":"other",
        "supported_workflow_types":[],"supported_activity_types":["clean"],"capabilities":capabilities}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["registration_token"].clone()
}

pub(super) async fn polls(app: &Router, id: &str, token: &Value, poll: &str) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/activity-tasks/poll", json!({"worker_id":id,"task_queue":"test",
        "timeout_seconds":0,"poll_request_id":poll,"registration_token":token}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// The next reservation of a strict worker, once there is one.
pub(super) async fn reserves(app: &Router, id: &str, token: &Value) -> Value {
    for turn in 0..200 {
        let task = polls(app, id, token, &format!("{id}-{turn}-{}", ulid::Ulid::new())).await;
        if task.is_object() {
            assert_eq!((&task["admission_required"], &task["arguments"]["codec"]), (&json!(true), &json!("avro-json")), "{task}");
            return task;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{id} never got the activity");
}

pub(super) async fn acts(app: &Router, task: &Value, token: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    let mut body = extra;
    for field in ["lease_owner", "activity_attempt_id"] {
        body[field] = task[field].clone();
    }
    body["registration_token"] = token.clone();
    request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, PROTOCOL).await
}

pub(super) async fn does(app: &Router, task: &Value, token: &Value, route: &str, extra: Value) -> Value {
    let (status, body) = acts(app, task, token, route, extra).await;
    assert_eq!(status, StatusCode::OK, "{route}: {body}");
    body
}

pub(super) async fn refused(app: &Router, task: &Value, token: &Value, route: &str, reason: &str) {
    let (status, body) = acts(app, task, token, route, json!({})).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!(reason)), "{route}: {body}");
}

/// What a script sends: the result in Avro JSON.
pub(super) async fn finishes(app: &Router, task: &Value, token: &Value) {
    let done = does(app, task, token, "complete",
        json!({"result":{"codec":"avro-json","value":{"value":{"durable_workflow.protocol.StringValue":{"string":"done"}}}}})).await;
    assert_eq!(done["recorded"], true, "{done}");
}

/// A run in its cleanup, with the claimed task that takes the next step.
async fn cleaning(app: &Router, database: &TestDatabase, workflow: &str) -> (Value, Value) {
    let run = start(app, workflow).await["run_id"].clone();
    completes(app, &cooperative_poll(app, "workflow").await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    let request_id = cancel(app, database, workflow).await;
    let task = cooperative_poll(app, "workflow").await;
    delivers(app, &task, &request_id, 1).await;
    (run, task)
}

pub(super) async fn count(app: &Router, workflow: &str, run: &Value, kind: &str) -> usize {
    payloads(&run_history(app, &json!(workflow), run).await, kind).len()
}

async fn cleaned_up(app: &Router, workflow: &str, run: &Value) {
    closes_cancelled(app, &cooperative_poll(app, "workflow").await).await;
    let history = run_history(app, &json!(workflow), run).await;
    assert_eq!(payloads(&history, "WorkflowCancelled")[0]["cancellation_cleanup"]["outcome"], "completed", "{history}");
}

pub(super) async fn lose(database: &TestDatabase, task: &Value) {
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_tasks SET lease_expires_at={LONG_AGO} WHERE id='{}'",
        task["task_id"].as_str().unwrap()))).await;
}

pub(super) fn seconds_left(answer: &Value) -> i64 {
    (chrono::DateTime::parse_from_rfc3339(answer["lease_expires_at"].as_str().unwrap()).unwrap().to_utc() - chrono::Utc::now()).num_seconds()
}

#[tokio::test]
async fn a_strict_worker_does_the_cleanup_of_a_cancelled_run() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let token = registers(&app, "script", true).await;
    for (workflow, shield) in [("refund", None), ("refund-in-scope", Some(false)), ("refund-in-shield", Some(true))] {
        let (run, task) = cleaning(&app, &database, workflow).await;
        let mut step = clean();
        step["retry_policy"] = json!({"max_attempts":3,"backoff_seconds":[0]});
        step["heartbeat_timeout"] = json!(30);
        if let Some(shield) = shield {
            step["cancellation_scope_id"] = json!(opens(&app, &task, 2, "root", shield).await);
        }
        completes(&app, &task, json!([step])).await;

        // The first try fails, and the second one does the work.
        for attempt in 1..=2 {
            let task = reserves(&app, "script", &token).await;
            assert_eq!(task["attempt_number"], attempt, "{workflow}: {task}");
            assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, attempt - 1, "{workflow}: a reservation starts nothing");
            let admitted = does(&app, &task, &token, "admit", json!({})).await;
            assert_eq!((&admitted["outcome"], &admitted["attempt_number"]), (&json!("admitted"), &json!(attempt)), "{workflow}: {admitted}");
            // As for every worker, the lease in a cleanup is short.
            assert!((45..=60).contains(&seconds_left(&admitted)), "{workflow}: {admitted}");
            assert_eq!(does(&app, &task, &token, "admit", json!({})).await["lease_expires_at"], admitted["lease_expires_at"], "{workflow}: a repeat");
            does(&app, &task, &token, "heartbeat", json!({})).await;
            does(&app, &task, &token, "renew-lease", json!({})).await;
            assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, attempt, "{workflow}");
            if attempt == 1 {
                does(&app, &task, &token, "fail", json!({"failure":{"message":"no connection"}})).await;
            } else {
                finishes(&app, &task, &token).await;
            }
        }
        cleaned_up(&app, workflow, &run).await;
    }

    // One that gives up tells the workflow, which can still close as cancelled.
    let (run, task) = cleaning(&app, &database, "gives-up").await;
    completes(&app, &task, json!([clean()])).await;
    let task = reserves(&app, "script", &token).await;
    does(&app, &task, &token, "admit", json!({})).await;
    does(&app, &task, &token, "fail", json!({"failure":{"message":"declined","non_retryable":true}})).await;
    assert_eq!(count(&app, "gives-up", &run, "ActivityFailed").await, 1);
    cleaned_up(&app, "gives-up", &run).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_cleanup_reserved_and_never_confirmed_goes_to_the_next_worker_uncounted() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", true).await;
    let second = registers(&app, "second", true).await;
    let (run, task) = cleaning(&app, &database, "handed-on").await;
    let mut step = clean();
    step["retry_policy"] = json!({"max_attempts":1});
    completes(&app, &task, json!([step])).await;

    // A repeated poll gets the same reservation, and nobody else gets it.
    let mut reserved = Value::Null;
    for _ in 0..200 {
        reserved = polls(&app, "first", &first, "same").await;
        if reserved.is_object() { break; }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(polls(&app, "first", &first, "same").await["activity_attempt_id"], reserved["activity_attempt_id"], "{reserved}");
    assert!(polls(&app, "second", &second, "other").await.is_null());
    assert!(cooperative_poll(&app, "activity").await.is_null());

    // Lost, given back, and lost with its worker's registration.
    lose(&database, &reserved).await;
    let again = reserves(&app, "second", &second).await;
    refused(&app, &reserved, &first, "admit", "stale_activity_delivery").await;
    assert_eq!(does(&app, &again, &second, "release", json!({})).await["outcome"], "released");
    let again = reserves(&app, "first", &first).await;
    let first = registers(&app, "first", true).await;
    let last = reserves(&app, "second", &second).await;
    refused(&app, &again, &first, "admit", "stale_activity_delivery").await;
    assert_eq!(last["attempt_number"], 1, "a reservation is not an attempt: {last}");
    does(&app, &last, &second, "admit", json!({})).await;
    finishes(&app, &last, &second).await;
    assert_eq!(count(&app, "handed-on", &run, "ActivityStarted").await, 1);
    cleaned_up(&app, "handed-on", &run).await;
    runtime.close().await;
    database.remove().await;
}

// The five SDKs read binary Avro. In a cleanup they confirm, too. Only the claim
// of a worker that can't confirm starts the activity.
#[tokio::test]
async fn other_workers_confirm_in_a_cleanup_if_they_can() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let script = registers(&app, "script", true).await;
    let sdk = registers(&app, "sdk", false).await;
    let (run, task) = cleaning(&app, &database, "mixed").await;
    let mut large = clean();
    large["arguments"] = envelope(Payload::Array(vec![Payload::Bytes(vec![0xff; 2500])]));
    completes(&app, &task, json!([large])).await;

    // Too large for Avro JSON: back in the queue, marked, and not started.
    for turn in 0..3 {
        assert!(polls(&app, "script", &script, &format!("large-{turn}")).await.is_null());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (_, queue) = request(&app, "GET", "/api/task-queues/test", Value::Null).await;
    assert_eq!(queue["avro_json_strict"]["reasons"], json!({"arguments_over_budget":1}), "{queue}");
    assert_eq!(count(&app, "mixed", &run, "ActivityStarted").await, 0);

    let claimed = polls(&app, "sdk", &sdk, "claim").await;
    assert_eq!((&claimed["admission_required"], &claimed["attempt_number"], &claimed["arguments"]["codec"]), (&json!(true), &json!(1), &json!("avro")), "{claimed}");
    assert!((5..=10).contains(&seconds_left(&claimed)), "{claimed}");
    assert_eq!(count(&app, "mixed", &run, "ActivityStarted").await, 0);
    let admitted = does(&app, &claimed, &sdk, "admit", json!({})).await;
    assert!((45..=60).contains(&seconds_left(&admitted)), "{admitted}");
    assert_eq!(count(&app, "mixed", &run, "ActivityStarted").await, 1);
    does(&app, &claimed, &sdk, "complete", json!({"result":envelope(Payload::Null)})).await;
    completes(&app, &cooperative_poll(&app, "workflow").await, json!([clean()])).await;
    finish_clean(&app).await;
    cleaned_up(&app, "mixed", &run).await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn nothing_starts_once_the_run_or_its_cleanup_has_ended() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let token = registers(&app, "script", true).await;
    let sdk = registers(&app, "sdk", false).await;
    for (workflow, id, token) in [("terminated", "script", &token), ("too-late", "script", &token), ("terminated-sdk", "sdk", &sdk), ("too-late-sdk", "sdk", &sdk)] {
        let (run, task) = cleaning(&app, &database, workflow).await;
        completes(&app, &task, json!([clean()])).await;
        let reserved = super::reserved_before_cancellation::takes(&app, id, token).await;
        assert_eq!(reserved["admission_required"], true, "{workflow}: {reserved}");
        if workflow.starts_with("terminated") {
            let (status, body) = request(&app, "POST", &format!("/api/workflows/{workflow}/terminate"), json!({"reason":"now"})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            refused(&app, &reserved, token, "admit", "task_not_leased").await;
        } else {
            database.execute(sqlx::AssertSqlSafe(format!("UPDATE workflow_runs SET cancellation_deadline_at={LONG_AGO} WHERE id='{}'", run.as_str().unwrap()))).await;
            // The deadline's own sweep can close the run first.
            let (status, body) = acts(&app, &reserved, token, "admit", json!({})).await;
            assert!(status == StatusCode::CONFLICT && ["cancellation_deadline_expired", "run_closed", "task_not_leased"].contains(&body["reason"].as_str().unwrap()), "{body}");
        }
        for _ in 0..200 {
            if request(&app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await.1["is_terminal"] == true { break; }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let described = request(&app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await.1;
        assert_eq!(described["is_terminal"], true, "{workflow}: {described}");
        assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, 0, "{workflow}");
        assert!(polls(&app, id, token, &format!("after-{workflow}")).await.is_null(), "{workflow}");
    }

    // Reserved before the cancellation: it may not start any more.
    let run = start(&app, "before").await["run_id"].clone();
    completes(&app, &cooperative_poll(&app, "workflow").await, json!([clean()])).await;
    let reserved = reserves(&app, "script", &token).await;
    let request_id = cancel(&app, &database, "before").await;
    refused(&app, &reserved, &token, "admit", "activity_delivery_cancelled").await;
    let task = cooperative_poll(&app, "workflow").await;
    let (status, body) = call(&app, &task, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"activity"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    closes_cancelled(&app, &task).await;
    assert_eq!(count(&app, "before", &run, "ActivityStarted").await, 0);
    runtime.close().await;
    database.remove().await;
}

// An activity that the cancellation leaves open is still to be done after the
// run has closed.
#[tokio::test]
async fn a_strict_worker_does_an_abandoned_activity_of_a_closed_run() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let token = registers(&app, "script", true).await;
    let sdk = registers(&app, "sdk", false).await;
    let mut runs = Vec::new();
    for workflow in ["claimed", "abandoned"] {
        let run = start(&app, workflow).await["run_id"].clone();
        let mut step = clean();
        step["cancellation_policy"] = json!("abandon");
        step["start_to_close_timeout"] = json!(300);
        step["schedule_to_close_timeout"] = json!(600);
        completes(&app, &cooperative_poll(&app, "workflow").await, json!([step])).await;
        let request_id = cancel(&app, &database, workflow).await;
        let task = cooperative_poll(&app, "workflow").await;
        let (status, body) = call(&app, &task, "deliver-cancellation", json!({"request_id":request_id,"sequence":1,"call_kind":"activity"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        closes_cancelled(&app, &task).await;
        if workflow == "claimed" {
            let claimed = polls(&app, "sdk", &sdk, "claim").await;
            assert_eq!((&claimed["admission_required"], &claimed["attempt_number"]), (&json!(true), &json!(1)), "{claimed}");
            assert_eq!(does(&app, &claimed, &sdk, "admit", json!({})).await["outcome"], "admitted");
            assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, 1);
            does(&app, &claimed, &sdk, "complete", json!({"result":envelope(Payload::Null)})).await;
        }
        runs.push(run);
    }
    let run = runs.remove(1);

    let reserved = reserves(&app, "script", &token).await;
    lose(&database, &reserved).await;
    let task = reserves(&app, "script", &token).await;
    assert_eq!(task["attempt_number"], 1, "{task}");
    let admitted = does(&app, &task, &token, "admit", json!({})).await;
    assert!(seconds_left(&admitted) > 60, "no cleanup is left to end: {admitted}");
    does(&app, &task, &token, "admit", json!({})).await;
    does(&app, &task, &token, "heartbeat", json!({})).await;
    finishes(&app, &task, &token).await;
    for kind in ["ActivityStarted", "ActivityCompleted"] {
        assert_eq!(count(&app, "abandoned", &run, kind).await, 1, "{kind}");
    }
    runtime.close().await;
    database.remove().await;
}

// A refund with one attempt, in a cleanup of 30 seconds. A worker that stops
// gives it back, one that is lost says nothing, and one confirms after its time.
// That is refused. Another worker does the refund each time, and it's still the
// first attempt.
#[tokio::test]
async fn a_worker_that_goes_away_before_it_confirms_costs_a_short_cleanup_no_attempt() {
    let database = TestDatabase::new().await;
    let runtime = strict(database.open().await.unwrap());
    let app = router(runtime.clone());
    worker(&app).await;
    let first = registers(&app, "first", false).await;
    let second = registers(&app, "second", false).await;
    for workflow in ["stops", "is-lost", "confirms-late"] {
        let run = start(&app, workflow).await["run_id"].clone();
        completes(&app, &cooperative_poll(&app, "workflow").await, json!([{"type":"start_timer","delay_seconds":3600}])).await;
        let (status, requested) = request(&app, "POST", &format!("/api/workflows/{workflow}/cancel"),
            json!({"reason":"stop","cleanup_timeout_seconds":30})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{requested}");
        let task = cooperative_poll(&app, "workflow").await;
        delivers(&app, &task, &requested["cancellation_request"]["request_id"], 1).await;
        let mut refund = clean();
        refund["retry_policy"] = json!({"max_attempts":1});
        completes(&app, &task, json!([refund])).await;

        let reserved = super::reserved_before_cancellation::takes(&app, "first", &first).await;
        assert_eq!(reserved["admission_required"], true, "{workflow}: {reserved}");
        assert!(seconds_left(&reserved) <= 10, "{workflow}: {reserved}");
        let since = std::time::Instant::now();
        if workflow == "stops" {
            assert_eq!(does(&app, &reserved, &first, "release", json!({})).await["outcome"], "released");
        } else if workflow == "confirms-late" {
            tokio::time::sleep(std::time::Duration::from_millis(10_100)).await;
            let (status, body) = acts(&app, &reserved, &first, "admit", json!({})).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, 0, "{body}");
        }
        let mut taken = Value::Null;
        while taken.is_null() && since.elapsed().as_secs() < 25 {
            taken = polls(&app, "second", &second, &format!("{workflow}-{}", ulid::Ulid::new())).await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let waited = since.elapsed().as_secs();
        assert!(waited <= if workflow == "stops" { 5 } else { 15 }, "{workflow}: {waited} seconds until another worker had it");
        assert_eq!(taken["attempt_number"], 1, "{workflow}: {taken}");
        refused(&app, &reserved, &first, "admit", "stale_activity_delivery").await;
        does(&app, &taken, &second, "admit", json!({})).await;
        does(&app, &taken, &second, "complete", json!({"result":envelope(Payload::Null)})).await;
        assert_eq!(count(&app, workflow, &run, "ActivityStarted").await, 1, "{workflow}");
        cleaned_up(&app, workflow, &run).await;
    }
    runtime.close().await;
    database.remove().await;
}
