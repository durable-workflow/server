//! Server #2037: an open run imported from Workflow continues here, or the
//! import refuses it. The bundles are unmodified exports of Workflow 2.52.0,
//! one per open state. Only their times move, so that a timeout counts from
//! now as it would right after an export. Each test runs on the selected
//! execution backend (SQLite, PostgreSQL or MySQL).
use super::workflow_import_fences::{import, refused, with_integrity};
use super::*;

const ROUTE: &str = "/api/workflows/import/embedded-v2";

macro_rules! exports {
    ($($name:literal),+ $(,)?) => {
        fn export(name: &str) -> Value {
            let text = match name {
                $($name => include_str!(concat!("../Fixtures/Execution/embedded-2.52.0/", $name, ".json")),)+
                _ => panic!("no export named {name}"),
            };
            moved_to_now(text)
        }
    };
}
exports!("activity", "activity-backoff", "activity-done", "activity-failed", "activity-retry", "activity-timeouts",
    "cancel-requested", "child", "child-closed", "child-of-parent", "compatibility", "compensating", "condition",
    "condition-timeout", "continued", "local-activity", "long-history", "markers", "nested-parallel",
    "parallel-activities", "parallel-children", "parallel-half", "parallel-mixed", "select", "signal",
    "signal-consumed", "signal-early", "signal-received", "signal-timed-out", "signal-timeout", "signal-timeout-fired",
    "signals-two", "timed-signal-applied", "timer", "timer-fired", "updatable", "update-applied", "update-pending",
    "update-submitted", "validated-update", "workflow-task");

/// The export with every time moved by one offset: the export happened 46
/// seconds ago, so its 45 second timers are due.
fn moved_to_now(text: &str) -> Value {
    let exported: Value = serde_json::from_str(text).unwrap();
    let at = chrono::DateTime::parse_from_rfc3339(exported["exported_at"].as_str().unwrap()).unwrap();
    let offset = chrono::Utc::now() - chrono::Duration::seconds(46) - at.to_utc();
    let time = regex_lite::Regex::new(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{6}Z").unwrap();
    let text = time.replace_all(text, |found: &regex_lite::Captures| {
        let moved = chrono::DateTime::parse_from_rfc3339(&found[0]).unwrap().to_utc() + offset;
        moved.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
    });
    let mut document: Value = serde_json::from_str(&text).unwrap();
    with_integrity(&mut document);
    document
}

/// One worker for every type the exports name.
async fn worker(app: &Router, document: &Value, capabilities: Value, contract: Option<Value>) -> Value {
    let kind = document["workflow"]["workflow_type"].as_str().unwrap();
    // History with markers, memo or search attributes needs a worker that
    // replays them. The PHP SDK's worker registers all of these.
    let mut capabilities = capabilities;
    capabilities.as_array_mut().unwrap().extend([json!("memo_upserts"), json!("typed_search_attributes")]);
    let mut body = json!({"worker_id":"worker","task_queue":"orders","runtime":"php","supported_workflow_types":[kind],
        "supported_activity_types":["orders.reserve-inventory","orders.capture-payment","orders.flaky","orders.beating"],
        "workflow_definition_fingerprints":{kind:"sdk-definition"},"capabilities":capabilities});
    if let Some(contract) = contract {
        body["workflow_command_contracts"] = json!({kind:contract});
    }
    let (status, reply) = request_protocol(app, "POST", "/api/worker/register", body, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    reply["registration_token"].clone()
}

async fn next(app: &Router, kind: &str, token: &Value) -> Value {
    let mut body = json!({"worker_id":"worker","task_queue":"orders","timeout_seconds":0});
    if kind == "activity" {
        body["poll_request_id"] = json!(ulid::Ulid::new().to_string());
        body["registration_token"] = token.clone();
    }
    let (status, reply) = request_protocol(app, "POST", &format!("/api/worker/{kind}-tasks/poll"), body, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply["task"].clone()
}

/// Completes the updates whose tasks are waiting, then the run.
pub(super) async fn finish_after_updates(app: &Router, name: &str, token: &Value) -> usize {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut updates = 0;
    loop {
        let task = next(app, "workflow", token).await;
        if task.is_null() {
            assert!(tokio::time::Instant::now() < deadline, "{name} has no workflow task after {updates} updates");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }
        let update = task["workflow_update_id"].is_string();
        let commands = if update {
            json!([{"type":"complete_update","update_id":task["workflow_update_id"],"result":envelope(Payload::Boolean(true))}])
        } else {
            complete()
        };
        let (status, reply) = finish_task(app, &task, commands).await;
        if update && reply["reason"] == "update_queued_behind_wake" {
            continue; // Something ended the wait meanwhile, so the update comes again after it.
        }
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
        if !update {
            return updates;
        }
        updates += 1;
    }
}

/// Takes one activity through delivery, admission and completion.
async fn run_activity(app: &Router, name: &str, task: &Value, token: &Value) {
    let task_id = task["task_id"].as_str().unwrap();
    if task["admission_required"] == true {
        let (status, grant) = request_protocol(app, "POST", &format!("/api/worker/activity-tasks/{task_id}/admit"),
            json!({"lease_owner":task["lease_owner"],"activity_attempt_id":task["activity_attempt_id"],
                "registration_token":token}), "1.20").await;
        assert_eq!(status, StatusCode::OK, "{name}: {grant}");
        assert!(grant["deadlines"].is_object(), "{name}: SDK workers require the object: {grant}");
    }
    let (status, reply) = request(app, "POST", &format!("/api/worker/activity-tasks/{task_id}/complete"),
        json!({"activity_attempt_id":task["activity_attempt_id"],"lease_owner":task["lease_owner"],
            "result":envelope(Payload::String("done".into()))})).await;
    assert_eq!(status, StatusCode::OK, "{name}: {reply}");
}

/// Runs the workflow until it has answered `turns`, one list of commands for
/// each workflow task that finds nothing else open, and the run is closed.
async fn finish(app: &Router, name: &str, document: &Value, token: &Value, turns: Vec<Value>) {
    let mut turns = turns.into_iter().peekable();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
    while turns.peek().is_some() {
        assert!(tokio::time::Instant::now() < deadline, "{name} never continued: {}",
            run_history(app, &document["workflow"]["instance_id"], &document["workflow"]["run_id"]).await);
        let activity = next(app, "activity", token).await;
        if !activity.is_null() {
            run_activity(app, name, &activity, token).await;
            continue;
        }
        let task = next(app, "workflow", token).await;
        if task.is_null() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            continue;
        }
        let commands = turns.next().unwrap();
        let (status, reply) = finish_task(app, &task, commands).await;
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
    }
    let path = format!("/api/workflows/{}", document["workflow"]["instance_id"].as_str().unwrap());
    let (status, run) = request(app, "GET", &path, Value::Null).await;
    assert_eq!((status, &run["status"]), (StatusCode::OK, &json!("completed")), "{name}: {run}");
}

fn complete() -> Value {
    json!([{"type":"complete_workflow","result":envelope(Payload::String("finished".into()))}])
}

fn pay() -> Value {
    json!([{"type":"schedule_activity","activity_type":"orders.capture-payment",
        "arguments":envelope(Payload::Array(vec![Payload::String("ada".into())]))}])
}

fn wait() -> Value {
    json!([{"type":"open_signal_wait","signal_name":"approve"}])
}

async fn accept(app: &Router, name: &str, document: &Value) -> Value {
    let (status, dry) = namespaces::scoped(app, "default", "POST", ROUTE, json!({"bundle":document,"dry_run":true})).await;
    assert_eq!((status, &dry["eligibility"]["errors"]), (StatusCode::OK, &json!([])), "{name}: {dry}");
    let (status, report) = import(app, "default", document).await;
    assert_eq!(status, StatusCode::CREATED, "{name}: {report}");
    assert_eq!(dry["eligibility"], report["eligibility"], "{name}");
    report
}

async fn approve(app: &Router, name: &str) {
    let (status, reply) = request(app, "POST", &format!("/api/workflows/{name}/signal/approve"),
        json!({"input":envelope(Payload::Array(vec![Payload::String("ada".into())]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{name}: {reply}");
}

/// Imports the export on its own server, answers it and finishes it.
async fn continues(name: &str, signal: bool, turns: Vec<Value>) {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = export(name);
    accept(&app, name, &document).await;
    let token = worker(&app, &document, json!(["activity_delivery_release_v1"]), None).await;
    if signal {
        approve(&app, name).await;
    }
    finish(&app, name, &document, &token, turns).await;
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_imported_run_with_a_scheduled_activity_finishes() {
    for name in ["activity", "activity-backoff", "activity-retry", "activity-timeouts", "signal-consumed"] {
        continues(name, false, vec![complete()]).await;
    }
}

#[tokio::test]
async fn an_imported_run_with_a_group_of_activities_and_timers_finishes() {
    for name in ["parallel-activities", "parallel-half", "parallel-mixed"] {
        // The group resolves as one step, whichever member finishes last.
        continues(name, false, vec![complete()]).await;
    }
}

#[tokio::test]
async fn an_imported_run_with_a_ready_workflow_task_or_a_due_timer_finishes() {
    for name in ["workflow-task", "activity-done", "activity-failed", "timer", "timer-fired"] {
        continues(name, false, vec![pay(), complete()]).await;
    }
}

#[tokio::test]
async fn an_imported_run_that_waits_for_a_signal_finishes() {
    for name in ["signal", "timed-signal-applied", "continued", "markers",
        "local-activity", "compensating", "long-history", "updatable", "update-applied"] {
        continues(name, true, vec![pay(), complete()]).await;
    }
}

/// Workflow stores a signal that arrives while nothing waits for it, and the
/// import's message cursor starts behind it. The next wait takes it, once.
#[tokio::test]
async fn an_imported_run_takes_a_signal_it_received_before_the_export() {
    // It arrived during an activity, or before the ready task saw it.
    continues("signal-early", false, vec![wait(), complete()]).await;
    continues("signal-received", false, vec![complete()]).await;
    // Two arrived at one wait. The second stays for the next wait.
    continues("signals-two", false, vec![wait(), complete()]).await;
}

#[tokio::test]
async fn an_imported_activity_keeps_its_schedule_timeouts() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = export("activity-timeouts");
    accept(&app, "activity-timeouts", &document).await;
    let rows = text_rows(&database,
        "SELECT schedule_deadline_at,schedule_to_close_deadline_at FROM activity_executions",
        "SELECT schedule_deadline_at::text,schedule_to_close_deadline_at::text FROM activity_executions",
        "SELECT CAST(schedule_deadline_at AS CHAR),CAST(schedule_to_close_deadline_at AS CHAR) FROM activity_executions").await;
    let [(start, close)] = rows.as_slice() else { panic!("one activity: {rows:?}") };
    let time = |text: &str| {
        let text = text.replace('T', " ");
        chrono::NaiveDateTime::parse_from_str(text.get(..19).unwrap(), "%Y-%m-%d %H:%M:%S").unwrap()
    };
    let scheduled = time(document["activities"][0]["created_at"].as_str().unwrap());
    assert!((time(start) - scheduled - chrono::Duration::seconds(3000)).num_seconds().abs() <= 1, "{start} {scheduled}");
    assert_eq!((time(close) - scheduled).num_seconds(), 6000);
    drop(app);
    runtime.close().await;
    database.remove().await;
}

fn contract(validators: Option<Value>) -> Value {
    let parameter = |name: &str| json!({"name":name,"parameters":[{"name":"value","type":"string","required":true,
        "variadic":false,"default_available":false,"allows_null":false}]});
    let mut contract = json!({"signals":["approve"],"signal_contracts":[parameter("approve")],"queries":[],
        "updates":["note","rename"],"update_contracts":[parameter("note"),parameter("rename")]});
    if let Some(validators) = validators {
        contract["update_validators"] = validators;
    }
    contract
}

/// The signal arrives while the update's own task waits for a worker.
#[tokio::test]
async fn an_update_waiting_for_a_worker_does_not_hold_a_signal_back() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    accept(&app, "updatable", &export("updatable")).await;
    let body = json!({"worker_id":"worker","task_queue":"orders","runtime":"php","supported_workflow_types":["orders.shape.updatable-wait"],
        "supported_activity_types":[],"workflow_command_contracts":{"orders.shape.updatable-wait":contract(Some(json!([])))},
        "capabilities":["workflow_updates","update_validation_tasks","activity_delivery_release_v1"]});
    let (status, reply) = request_protocol(&app, "POST", "/api/worker/register", body, "1.20").await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
    let (status, update) = request(&app, "POST", "/api/workflows/updatable/update/note",
        json!({"input":envelope(Payload::Array(vec![Payload::String("one".into())])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    approve(&app, "updatable").await;
    finish_after_updates(&app, "updatable", &reply["registration_token"]).await;
    let (_, run) = request(&app, "GET", "/api/workflows/updatable", Value::Null).await;
    assert_eq!(run["status"], "completed", "{run}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_update_reaches_an_imported_run_and_never_skips_a_validator_silently() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = export("updatable");
    accept(&app, "updatable", &document).await;
    let update = |name: &str, id: &str| {
        let path = format!("/api/workflows/updatable/update/{name}");
        let body = json!({"input":envelope(Payload::Array(vec![Payload::String("one".into())])),"request_id":id,"wait_for":"accepted"});
        let app = app.clone();
        async move { request(&app, "POST", &path, body).await }
    };
    // Nobody can say yet whether the update has a validator.
    let (status, reply) = update("note", "no-worker").await;
    assert!(!status.is_success(), "{reply}");
    assert_eq!(reply["reason"], "update_validator_worker_unavailable", "{reply}");
    // This worker has the handlers and doesn't say which have validators.
    let capabilities = json!(["workflow_updates", "update_validation_tasks", "activity_delivery_release_v1"]);
    worker(&app, &document, capabilities.clone(), Some(contract(None))).await;
    let (status, reply) = update("note", "unstated").await;
    assert!(!status.is_success(), "{reply}");
    assert_eq!(reply["reason"], "update_validator_contract_missing", "{reply}");

    let token = worker(&app, &document, capabilities, Some(contract(Some(json!(["rename"]))))).await;
    let (status, reply) = update("note", "plain").await;
    assert_eq!((status, &reply["update_status"]), (StatusCode::ACCEPTED, &json!("accepted")), "{reply}");
    let update_id = reply["update_id"].clone();
    let task = next(&app, "workflow", &token).await;
    let done = json!([{"type":"complete_update","update_id":update_id,"result":envelope(Payload::String("noted".into()))}]);
    let (status, reply) = finish_task(&app, &task, done).await;
    assert_eq!(status, StatusCode::OK, "{reply}");

    // The validated update waits for the validator's answer.
    let input = envelope(Payload::Array(vec![Payload::String("one".into())]));
    let pending = update_validation::send_update(&app, "updatable", "rename", json!({"input":input,"request_id":"validated"}));
    let task = update_validation::poll_validation(&app, "worker", "orders").await;
    assert_eq!((&task["task_kind"], &task["update_name"]), (&json!("update_validation"), &json!("rename")), "{task}");
    pending.abort();
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_imported_cancellation_is_accepted_with_a_warning_and_a_capable_worker_finishes_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = export("cancel-requested");
    let report = accept(&app, "cancel-requested", &document).await;
    let warnings = report["eligibility"]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{report}");
    assert_eq!(warnings[0]["rule"], "open_run.cancellation_requested");
    let token = worker(&app, &document, json!(["cooperative_cancellation"]), None).await;
    let task = next(&app, "workflow", &token).await;
    let pending = &task["cancellation_request"];
    assert!(pending["request_id"].is_string(), "{task}");
    let (status, reply) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/deliver-cancellation", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "request_id":pending["request_id"],"sequence":1,"call_kind":"signal"}), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // The worker's cleanup: one activity, then the end of the workflow.
    let cleanup = json!([{"type":"schedule_activity","activity_type":"orders.reserve-inventory",
        "arguments":envelope(Payload::Array(vec![]))}]);
    let (status, reply) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), completion(&task, cleanup), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let activity = next(&app, "activity", &token).await;
    run_activity(&app, "cancel-requested", &activity, &token).await;
    let task = next(&app, "workflow", &token).await;
    let (status, reply) = request_protocol(&app, "POST",
        &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        completion(&task, json!([{"type":"fail_workflow","message":"cancelled"}])), "1.20").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (_, run) = request(&app, "GET", "/api/workflows/cancel-requested", Value::Null).await;
    assert_eq!(run["status"], "cancelled", "{run}");
    drop(app);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn every_other_open_state_is_refused_by_the_dry_run_and_the_import() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    for (name, rule, names) in [
        ("child", "open_run.child_workflow", "child workflows"),
        ("child-closed", "open_run.child_workflow", "child workflows"),
        ("parallel-children", "open_run.child_workflow", "child workflows"),
        ("child-of-parent", "open_run.child_of_parent", "is a child workflow"),
        ("condition", "open_run.condition_wait", "on a condition"),
        ("condition-timeout", "open_run.condition_wait", "on a condition"),
        ("validated-update", "open_run.condition_wait", "on a condition"),
        ("update-submitted", "open_run.update_not_applied", "hasn't applied"),
        ("update-pending", "open_run.update_not_applied", "hasn't applied"),
        ("signal-timeout", "open_run.signal_timeout", "a signal with a timeout"),
        ("signal-timed-out", "open_run.signal_timeout", "a signal with a timeout"),
        ("signal-timeout-fired", "open_run.signal_timeout", "a signal with a timeout"),
        ("select", "open_run.selection", "select()"),
        ("nested-parallel", "open_run.nested_group", "inside another group"),
        ("compatibility", "open_run.compatibility", "compatibility marker"),
    ] {
        refuses(&app, &export(name), rule, names).await;
    }
    // Any event type without a rule of its own.
    let change = |edit: &dyn Fn(&mut Value)| {
        let mut document = export("signal");
        edit(&mut document);
        with_integrity(&mut document);
        document
    };
    let renamed = change(&|document| {
        let events = document["history_events"].as_array_mut().unwrap();
        let at = events.iter().position(|event| event["type"] == "ActivityStarted").unwrap();
        events[at]["type"] = json!("ActivityTimedOut");
    });
    refuses(&app, &renamed, "open_run.history_unproven", "\"ActivityTimedOut\"").await;
    let limited = change(&|document| {
        let events = document["history_events"].as_array_mut().unwrap();
        let started = events.iter_mut().find(|event| event["type"] == "WorkflowStarted").unwrap();
        started["payload"]["run_timeout_seconds"] = json!(60);
    });
    refuses(&app, &limited, "open_run.workflow_timeout", "run timeout").await;
    let mut lost = export("activity");
    lost["tasks"].as_array_mut().unwrap().retain(|task| task["status"] != "ready");
    with_integrity(&mut lost);
    refuses(&app, &lost, "open_run.nothing_pending", "no ready task").await;
    let mut failed = export("activity");
    failed["tasks"][0]["status"] = json!("failed");
    with_integrity(&mut failed);
    refuses(&app, &failed, "open_run.task_failed", "has failed").await;
    drop(app);
    runtime.close().await;
    database.remove().await;
}

async fn refuses(app: &Router, document: &Value, rule: &str, text: &str) {
    for dry_run in [true, false] {
        let (status, report) = namespaces::scoped(app, "default", "POST", ROUTE, json!({"bundle":document,"dry_run":dry_run})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rule} dry_run={dry_run}: {report}");
        refused(&report, rule, text);
        refused(&report, rule, "Let the run finish in the source application, then import it.");
    }
}

#[tokio::test]
async fn the_views_name_an_imported_run_and_leave_native_runs_unchanged() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let document = export("signal");
    let body = json!({"bundle":document,"import_id":"move-1"});
    let (status, report) = namespaces::scoped(&app, "default", "POST", ROUTE, body).await;
    assert_eq!(status, StatusCode::CREATED, "{report}");
    register(&app, "native", json!(["echo"]), json!([])).await;
    start(&app, "native-run").await;
    let run = document["workflow"]["run_id"].as_str().unwrap();
    let views = |workflow: &str, body: &Value| {
        if let Some(runs) = body["runs"].as_array() {
            return runs[0].clone();
        }
        body["workflows"].as_array().map_or_else(|| body.clone(), |rows| {
            rows.iter().find(|row| row["workflow_id"] == workflow).cloned().unwrap()
        })
    };
    for path in ["/api/workflows/signal".to_owned(), format!("/api/workflows/signal/runs/{run}"),
        "/api/workflows/signal/runs".into(), "/api/workflows".into()] {
        let (status, body) = request(&app, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = views("signal", &body);
        assert_eq!([&row["engine_source"], &row["import_source"], &row["import_id"]],
            [&json!("embedded_v2_import"), &json!("embedded_v2"), &json!("move-1")], "{path}: {row}");
    }
    for path in ["/api/workflows/native-run", "/api/workflows/native-run/runs", "/api/workflows"] {
        let (_, body) = request(&app, "GET", path, Value::Null).await;
        let row = views("native-run", &body);
        for field in ["engine_source", "import_source", "import_id"] {
            assert!(row.get(field).is_none(), "{path} {field}: {row}");
        }
    }
    drop(app);
    runtime.close().await;
    database.remove().await;
}
