// Server #2054: a delivery of a scope's cancellation is never too late. The
// request has a far date, and the cleanup time starts when a worker prepares
// the delivery. Only the Server applies it: to the children that the scope
// cancels, and to the wait for an activity to stop.

use super::scope_execution::{PROTOCOL, Outcome, activity, activity_poll, boundary, cancel, child, claim, complete, events_of, hold, open_scope,
    register_scope_workers, report, requested, task_call, timer};
use super::*;
use chrono::{DateTime, Utc};

fn at(value: &Value) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value.as_str().unwrap_or_else(|| panic!("{value}"))).unwrap().with_timezone(&Utc)
}

/// The seconds from now until then.
fn ahead(value: &Value) -> i64 {
    (at(value) - Utc::now()).num_seconds()
}

fn far(value: &Value) -> bool {
    (364 * 86400..=365 * 86400).contains(&ahead(value))
}

async fn pause(milliseconds: u64) {
    tokio::time::sleep(std::time::Duration::from_millis(milliseconds)).await;
}

fn cancel_within(scope: &str, seconds: i64) -> Value {
    let mut command = cancel(scope);
    command["cleanup_timeout_seconds"] = json!(seconds);
    command
}

/// Makes the scope's request what an older Server recorded: its date is the
/// end of a cleanup time that began with the request.
async fn as_an_older_server(database: &TestDatabase, history: &Value) {
    let request = &events_of(history, "CancellationScopeRequested")[0]["payload"];
    let root = &request["cancellation"]["root_context"];
    let old = json!(root["requested_at"].as_str().unwrap());
    let end = (at(&old) + chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    for (from, to) in [(root["cleanup_deadline_at"].as_str().unwrap(), end.as_str()), ("cleanup_timeout_seconds", "written_by_an_older_server")] {
        let sql = match database {
            TestDatabase::Postgres { .. } => format!("UPDATE workflow_history_events SET payload=REPLACE(payload::text,'{from}','{to}')::json WHERE event_type='CancellationScopeRequested'"),
            _ => format!("UPDATE workflow_history_events SET payload=REPLACE(payload,'{from}','{to}') WHERE event_type='CancellationScopeRequested'"),
        };
        database.execute(sqlx::AssertSqlSafe(sql)).await;
    }
}

/// The delivery comes after the cleanup time, and the worker needs longer than
/// that between its two requests. The workflow gets the cancellation and goes
/// on. The same for a request that an older Server recorded.
#[tokio::test]
async fn a_scope_is_delivered_after_its_cleanup_time() {
    for older in [false, true] {
        for asks in [false, true] {
            let database = TestDatabase::new().await;
            let app = router(database.open().await.unwrap());
            register_scope_workers(&app).await;
            let run = start(&app, "late-scope").await;
            let first = claim(&app, "scope-worker", "test").await;
            let scope = open_scope(&app, &first, 1, "root").await;
            let (status, body) = complete(&app, &first, json!([timer(&scope), cancel_within(&scope, 1)])).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            let request = events_of(&history, "CancellationScopeRequested")[0]["payload"].clone();
            assert_eq!(request["cleanup_timeout_seconds"], 1, "{request}");
            assert!(far(&request["cancellation"]["root_context"]["cleanup_deadline_at"]), "{request}");
            assert!(far(&request["cancellation"]["lineage"][0]["cleanup_deadline_at"]), "{request}");
            if older {
                as_an_older_server(&database, &history).await;
            }
            pause(1500).await;

            let second = claim(&app, "scope-worker", "test").await;
            let mut call = boundary(&scope, &request["request_id"], 2, "timer");
            if asks {
                call["accepts_cleanup_ends_at"] = json!(true);
            }
            let (status, prepared) = task_call(&app, &second, "cancellation-scopes/prepare", call.clone()).await;
            assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{older} {asks} {prepared}");
            if asks {
                assert!((0..=1).contains(&ahead(&prepared["cleanup_ends_at"])), "it starts with the preparation: {prepared}");
            }
            pause(1500).await;
            let (status, delivered) = task_call(&app, &second, "cancellation-scopes/deliver", call.clone()).await;
            assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{older} {asks} {delivered}");
            // The recorded event decides what a repeated request gets.
            call["accepts_cleanup_ends_at"] = json!(!asks);
            let (status, repeated) = task_call(&app, &second, "cancellation-scopes/deliver", call).await;
            assert_eq!((status, &repeated["history_event_id"], repeated.get("cleanup_ends_at")),
                (StatusCode::OK, &delivered["history_event_id"], delivered.get("cleanup_ends_at")), "{repeated}");

            // Only a worker that asks finds the field in history: another one
            // may have worked with the far date before.
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            for kind in ["CancellationScopeDeliveryPrepared", "CancellationScopeDelivered"] {
                let event = &events_of(&history, kind)[0]["payload"];
                assert_eq!(event.get("cleanup_ends_at"), if asks { prepared.get("cleanup_ends_at") } else { None }, "{event}");
                assert_eq!(far(&event["authority_deadline_at"]), !older, "{event}");
            }
            let (status, body) = complete(&app, &second, json!([{"type": "complete_workflow", "result": envelope(Payload::Long(1))}])).await;
            assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
        }
    }
}

/// A preparation without the field, as a local activity's control records it,
/// is followed by a delivery that has it.
#[tokio::test]
async fn a_delivery_has_the_end_of_the_cleanup_when_its_preparation_does_not() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    let run = start(&app, "late-field").await;
    let first = claim(&app, "scope-worker", "test").await;
    let outer = open_scope(&app, &first, 1, "root").await;
    let inner = open_scope(&app, &first, 2, &outer).await;
    let (status, body) = complete(&app, &first, json!([timer(&inner), cancel_within(&outer, 300)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = claim(&app, "scope-worker", "test").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let mut call = boundary(&outer, &requested(&history)["request_id"], 3, "timer");
    let (status, prepared) = task_call(&app, &second, "cancellation-scopes/prepare", call.clone()).await;
    assert_eq!((status, prepared.get("cleanup_ends_at")), (StatusCode::OK, None), "{prepared}");
    call["accepts_cleanup_ends_at"] = json!(true);
    let (status, delivered) = task_call(&app, &second, "cancellation-scopes/deliver", call).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert!((290..=300).contains(&ahead(&delivered["cleanup_ends_at"])), "{delivered}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert!(events_of(&history, "CancellationScopeDeliveryPrepared")[0]["payload"].get("cleanup_ends_at").is_none(), "{history}");
    assert_eq!(events_of(&history, "CancellationScopeDelivered")[0]["payload"]["cleanup_ends_at"], delivered["cleanup_ends_at"]);
    // The scope inside has the same cleanup time.
    let requests = events_of(&history, "CancellationScopeRequested");
    assert_eq!(requests.iter().map(|event| event["payload"]["cleanup_timeout_seconds"].clone()).collect::<Vec<_>>(), [json!(300), json!(300)]);
}

/// A child gets the cleanup time, counted from the preparation, and never the
/// far date.
#[tokio::test]
async fn a_child_of_a_cancelled_scope_has_the_real_cleanup_time() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    let run = start(&app, "late-child").await;
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([child(&scope, "try_cancel"), cancel_within(&scope, 2)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pause(2500).await;
    let second = claim(&app, "scope-worker", "test").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let call = boundary(&scope, &requested(&history)["request_id"], 2, "child");
    for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
        let (status, body) = task_call(&app, &second, route, call.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let receipt = &events_of(&history, "ChildCancellationRequested")[0]["payload"];
    assert_eq!(receipt["request_outcome"], "accepted", "{receipt}");
    assert!((0..=2).contains(&ahead(&receipt["child_cleanup_deadline_at"])), "{receipt}");
    let task = claim(&app, "child-worker", "kids").await;
    assert!((0..=2).contains(&ahead(&task["cancellation_request"]["cleanup_deadline_at"])), "the child can still clean up: {task}");
}

/// The run's own deadline is the far date when it has one, and a cancellation
/// of the run still ends every scope's time.
#[tokio::test]
async fn the_dates_of_the_run_limit_a_scope() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    let (status, run) = request(&app, "POST", "/api/workflows", json!({"workflow_id": "limited", "workflow_type": "echo", "task_queue": "test",
        "input": envelope(Payload::Array(vec![])), "run_timeout_seconds": 600})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    let first = claim(&app, "scope-worker", "test").await;
    let scope = open_scope(&app, &first, 1, "root").await;
    let (status, body) = complete(&app, &first, json!([timer(&scope), cancel_within(&scope, 3000)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = claim(&app, "scope-worker", "test").await;
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    let request = &events_of(&history, "CancellationScopeRequested")[0]["payload"];
    assert!((580..=600).contains(&ahead(&request["cancellation"]["root_context"]["cleanup_deadline_at"])), "{request}");
    let mut call = boundary(&scope, &request["request_id"], 2, "timer");
    call["accepts_cleanup_ends_at"] = json!(true);
    let (status, prepared) = task_call(&app, &second, "cancellation-scopes/prepare", call).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert!((580..=600).contains(&ahead(&prepared["cleanup_ends_at"])), "{prepared}");
}

/// The worker of a cancelled activity repeats its confirmation of the stop
/// until the date in the answer. That is the real end, also for a worker that
/// never heard of the new field.
#[tokio::test]
async fn the_stop_receipt_names_the_real_end() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    let held = hold(&app, "late-receipt", 300).await;
    let own = json!({"activity_attempt_id": held.leased["activity_attempt_id"], "lease_owner": held.leased["lease_owner"]});
    let (status, observed) = request_protocol(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/status", held.leased["task_id"].as_str().unwrap()), own, PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{observed}");
    assert!((290..=300).contains(&ahead(&observed["cancellation_acknowledgement"]["cleanup_deadline_at"])), "{observed}");
}

/// An activity that never confirms its stop holds the delivery until the
/// cleanup time is over. A worker that asks then delivers, whether the Server
/// had woken the run or not, and a confirmation after that changes nothing.
#[tokio::test]
async fn a_delivery_stops_waiting_for_an_activity_after_the_cleanup_time() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_scope_workers(&app).await;
    let held = hold(&app, "late-stop", 2).await;
    pause(2200).await;
    let (status, delivered) = task_call(&app, &held.delivering, "cancellation-scopes/deliver", held.at.clone()).await;
    assert_eq!((status, &delivered["delivered"], &delivered["activity_cancellations"][0]["waiting_for_stop"]),
        (StatusCode::OK, &json!(true), &json!(false)), "{delivered}");
    let (status, late) = report(&app, &held.leased, Outcome::Complete).await;
    assert_eq!((status, &late["reason"]), (StatusCode::CONFLICT, &json!("stale_attempt")), "{late}");
    assert!(claim(&app, "scope-worker", "test").await.is_null(), "the late stop adds no task");
    // Whoever looks at the run sees the real end, not the far date.
    let (status, timeline) = request(&app, "GET", &format!("/api/workflows/late-stop/runs/{}/history/export",
        held.run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{timeline}");
    let receipt = &timeline["history_events"].as_array().unwrap().iter()
        .find(|event| event["type"] == "ActivityCancellationAcknowledged").unwrap()["payload"];
    assert!(ahead(&receipt["cleanup_ends_at"]) <= 0 && receipt["received_after_deadline"] == true, "{receipt}");
    let scopes: Vec<&Value> = timeline["timeline"].as_array().unwrap().iter()
        .filter(|entry| entry["kind"] == "cancellation_scope").map(|entry| &entry["cancellation_scope"]).collect();
    assert!(scopes.iter().any(|scope| scope["cleanup_timeout_seconds"] == 2), "{scopes:?}");
    assert!(scopes.iter().all(|scope| !scope.to_string().contains("deadline_at")), "{scopes:?}");
    // The workflow goes on with another step.
    let (status, body) = complete(&app, &held.delivering, json!([activity("root")])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(activity_poll(&app).await.is_object(), "the next step runs");
}

/// No date of a scope limits a step of its cleanup. A run from an older Server
/// is delivered after its request's date, and a timer, an activity, a child
/// and a prepared local activity still run in the scope.
#[tokio::test]
async fn a_cleanup_step_may_begin_after_the_date_of_its_scope() {
    for older in [false, true] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register_scope_workers(&app).await;
        let (status, body) = request_protocol(&app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
            "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act", "greet"],
            "capabilities": ["cooperative_cancellation", "prepared_local_activities"]}), PROTOCOL).await;
        assert!(status.is_success(), "{body}");
        let run = start(&app, "late-cleanup").await;
        let first = claim(&app, "scope-worker", "test").await;
        let scope = open_scope(&app, &first, 1, "root").await;
        let (status, body) = complete(&app, &first, json!([timer(&scope), cancel_within(&scope, 1)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        if older {
            as_an_older_server(&database, &history).await;
        }
        pause(1500).await;
        let second = claim(&app, "scope-worker", "test").await;
        let request_id = requested(&history)["request_id"].clone();
        let call = boundary(&scope, &request_id, 2, "timer");
        let mut delivered = Value::Null;
        for route in ["cancellation-scopes/prepare", "cancellation-scopes/deliver"] {
            let (status, body) = task_call(&app, &second, route, call.clone()).await;
            assert_eq!(status, StatusCode::OK, "{older} {body}");
            delivered = body;
        }
        pause(1500).await;

        let proof = json!({"scope_id": scope, "request_id": request_id, "delivery_history_event_id": delivered["history_event_id"]});
        let (status, prepared) = task_call(&app, &second, "local-activities/prepare", json!({"sequence": 4, "worker_attempt_id": "cleanup",
            "descriptor": {"type": "record_local_activity", "activity_type": "greet", "arguments": envelope(Payload::Long(3)),
                "cancellation_scope_id": scope, "cancellation_cleanup": proof}})).await;
        assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{older} {prepared}");
        let local = |route: &str| format!("local-activities/{}/{route}", prepared["activity_attempt_id"].as_str().unwrap());
        let (status, control) = task_call(&app, &second, &local("control"), json!({"renew_lease": true})).await;
        assert_eq!((status, &control["active"]), (StatusCode::OK, &json!(true)), "{older} {control}");
        let (status, done) = task_call(&app, &second, &local("outcome"),
            json!({"report": {"outcome": "completed", "result": envelope(Payload::Long(4))}})).await;
        assert_eq!((status, &done["event_type"]), (StatusCode::OK, &json!("ActivityCompleted")), "{older} {done}");

        let mut steps = [json!({"type": "start_timer", "delay_seconds": 1, "cancellation_scope_id": scope}), activity("root"), child("root", "try_cancel")];
        steps[0]["cancellation_cleanup"] = proof;
        let (status, body) = complete(&app, &second, json!(steps)).await;
        assert_eq!(status, StatusCode::OK, "{older} {body}");
        assert!(activity_poll(&app).await.is_object(), "{older}");
        assert!(claim(&app, "child-worker", "kids").await.is_object(), "{older}");
    }
}
