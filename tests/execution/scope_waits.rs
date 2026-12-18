use super::*;
use sha2::{Digest, Sha256};

// Server #1808: signal and condition waits join a cancellation scope, and the
// scope's delivery cancels each open wait with its timeout in one fence
// (`ScopedWaitCancellation`). A selection handle over a range already
// authored below the next sequence is a delivery boundary too.

const PROTOCOL: &str = "1.20";
const WAIT_SCHEMA: &str = "durable-workflow.scoped-wait-cancellation/v1";

async fn register_worker(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation"]}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn claim(app: &Router) -> Value {
    let (status, body) = request_protocol(app, "POST", "/api/worker/workflow-tasks/poll",
        json!({"worker_id": "scope-worker", "task_queue": "test", "timeout_seconds": 0}), PROTOCOL).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["task"].clone()
}

/// The next workflow task, waiting up to ten seconds for a timer to fire.
async fn next_task(app: &Router) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let task = claim(app).await;
            if !task.is_null() {
                return task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a workflow task within ten seconds")
}

async fn call_at(app: &Router, task: &Value, route: &str, extra: Value, protocol: &str) -> (StatusCode, Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/{route}", task["task_id"].as_str().unwrap()), body, protocol).await
}

async fn call(app: &Router, task: &Value, route: &str, extra: Value) -> (StatusCode, Value) {
    call_at(app, task, route, extra, PROTOCOL).await
}

async fn open_scope(app: &Router, task: &Value, sequence: i64) -> String {
    let (status, body) = call(app, task, "cancellation-scopes/open", json!({"sequence": sequence, "parent_scope_id": "root"})).await;
    assert_eq!((status, &body["opened"]), (StatusCode::OK, &json!(true)), "{body}");
    body["scope_id"].as_str().unwrap().to_owned()
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    call(app, task, "complete", json!({"commands": commands})).await
}

fn signal_wait(scope: Option<&str>, name: &str, timeout: Option<i64>) -> Value {
    let mut command = json!({"type": "open_signal_wait", "signal_name": name});
    if let Some(scope) = scope {
        command["cancellation_scope_id"] = json!(scope);
    }
    if let Some(timeout) = timeout {
        command["timeout_seconds"] = json!(timeout);
    }
    command
}

fn condition_wait(scope: Option<&str>, occurrence: Option<&str>, timeout: Option<i64>) -> Value {
    let mut command = signal_wait(scope, "", timeout);
    let fields = command.as_object_mut().unwrap();
    fields.remove("signal_name");
    fields.insert("type".into(), json!("open_condition_wait"));
    fields.insert("condition_key".into(), json!("ready"));
    if let Some(occurrence) = occurrence {
        fields.insert("condition_wait_occurrence_id".into(), json!(occurrence));
    }
    command
}

fn cancel(scope: &str) -> Value {
    json!({"type": "request_scope_cancellation", "scope_id": scope, "reason": "customer withdrew", "cleanup_timeout_seconds": 300})
}

async fn signal(app: &Router, workflow: &str, name: &str) {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/{name}"),
        json!({"input": envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}

fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

fn kinds(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

/// History event ids by type, from the export bundle.
async fn ids(app: &Router, run: &Value, kind: &str) -> Vec<Value> {
    let (status, bundle) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/history/export",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    bundle["history_events"].as_array().unwrap().iter().filter(|event| event["type"] == kind).map(|event| event["id"].clone()).collect()
}

async fn history_of(app: &Router, run: &Value) -> Value {
    run_history(app, &run["workflow_id"], &run["run_id"]).await
}

/// The run's open waits, as its observation projects them.
async fn current_waits(app: &Router, run: &Value) -> i64 {
    let (status, observed) = request(app, "GET", &format!("/api/workflows/{}/runs/{}/observation",
        run["workflow_id"].as_str().unwrap(), run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{observed}");
    observed["current_waits"]["returned_count"].as_i64().unwrap_or_else(|| panic!("{observed}"))
}

fn request_id(history: &Value) -> Value {
    let step = events_of(history, "ScopeCancellationRequested");
    assert_eq!(step.len(), 1, "{history}");
    step[0]["payload"]["request_id"].clone()
}

fn boundary(scope: &str, request: &Value, sequence: i64, kind: &str) -> Value {
    json!({"scope_id": scope, "request_id": request, "sequence": sequence, "call_kind": kind})
}

/// The acceptance path: a scope holds an untimed signal wait and a timed
/// condition wait; its delivery cancels both and fences the timeout, a
/// signal that arrives afterwards stays buffered, and the parent continues.
#[tokio::test]
async fn a_cancelled_scope_cancels_its_open_waits_and_fences_their_timeouts() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-waits").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([signal_wait(Some(&scope), "approve", None),
        condition_wait(Some(&scope), None, Some(3600)), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history_of(&app, &run).await;
    let signal_opened = &events_of(&history, "SignalWaitOpened")[0]["payload"];
    let condition_opened = &events_of(&history, "ConditionWaitOpened")[0]["payload"];
    let timeout = &events_of(&history, "TimerScheduled")[0]["payload"];
    assert_eq!((signal_opened["cancellation_scope_id"].clone(), condition_opened["cancellation_scope_id"].clone(),
        timeout["cancellation_scope_id"].clone(), timeout["timer_kind"].clone()),
        (json!(scope), json!(scope), json!(scope), json!("condition_timeout")), "{history}");
    let request = request_id(&history);
    assert_eq!(current_waits(&app, &run).await, 2);

    let resume = claim(&app).await;
    let at = boundary(&scope, &request, 2, "signal");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let history = history_of(&app, &run).await;
    let preparation = &events_of(&history, "CancellationScopeDeliveryPrepared")[0]["payload"];
    let members = preparation["wait_members"].as_array().unwrap();
    assert_eq!(members.len(), 2, "{preparation}");
    assert_eq!((members[0]["kind"].clone(), members[0]["sequence"].clone(), members[0]["wait_id"].clone(), members[0]["timer_id"].clone()),
        (json!("signal"), json!(2), signal_opened["signal_wait_id"].clone(), Value::Null));
    assert_eq!((members[1]["kind"].clone(), members[1]["sequence"].clone(), members[1]["wait_id"].clone(), members[1]["timer_id"].clone()),
        (json!("condition"), json!(3), condition_opened["condition_wait_id"].clone(), timeout["timer_id"].clone()));
    // The hash PHP's `json_encode` gives the untimed signal wait's facts.
    let opening = ids(&app, &run, "SignalWaitOpened").await[0].clone();
    let facts = json!([scope, opening, "signal", 2, signal_opened["signal_wait_id"], null, null, null, "approve", null, null, null, []]);
    let hash: String = Sha256::digest(facts.to_string().as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(members[0]["descriptor_hash"], json!(hash));
    assert_eq!(preparation["timer_members"][0]["timer_id"], timeout["timer_id"], "{preparation}");

    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let signal_cancelled = ids(&app, &run, "SignalWaitCancelled").await;
    let condition_cancelled = ids(&app, &run, "ConditionWaitCancelled").await;
    assert_eq!(delivered["wait_cancellations"], json!([
        {"kind": "signal", "wait_id": signal_opened["signal_wait_id"], "sequence": 2, "cancelled": true, "history_event_id": signal_cancelled[0]},
        {"kind": "condition", "wait_id": condition_opened["condition_wait_id"], "sequence": 3, "cancelled": true,
            "history_event_id": condition_cancelled[0]},
    ]), "{delivered}");
    let timer_cancelled = ids(&app, &run, "TimerCancelled").await;
    assert_eq!(delivered["timer_cancellations"], json!([{"fenced": true, "history_event_id": timer_cancelled[0],
        "timer_id": timeout["timer_id"], "sequence": 3}]), "{delivered}");

    let history = history_of(&app, &run).await;
    let tail: Vec<_> = kinds(&history).into_iter().skip_while(|kind| kind != "CancellationScopeDeliveryPrepared").collect();
    assert_eq!(tail, ["CancellationScopeDeliveryPrepared", "SignalWaitCancelled", "ConditionWaitCancelled", "TimerCancelled",
        "CancellationScopeDelivered"], "{history}");
    let cancelled = &events_of(&history, "SignalWaitCancelled")[0]["payload"];
    let snapshot = &cancelled["cancellation_scope"];
    let preparation_id = ids(&app, &run, "CancellationScopeDeliveryPrepared").await[0].clone();
    assert_eq!((cancelled["signal_name"].clone(), cancelled["sequence"].clone(), snapshot["schema"].clone(), snapshot["scope_id"].clone(),
        snapshot["request_id"].clone(), snapshot["preparation_history_event_id"].clone()),
        (json!("approve"), json!(2), json!(WAIT_SCHEMA), json!(scope), request.clone(), preparation_id));
    assert!(cancelled["cancelled_at"].is_string() && cancelled.get("timer_id").is_none(), "{cancelled}");
    let cancelled = &events_of(&history, "ConditionWaitCancelled")[0]["payload"];
    assert_eq!((cancelled["condition_key"].clone(), cancelled["timer_id"].clone(), cancelled["timeout_seconds"].clone()),
        (json!("ready"), timeout["timer_id"].clone(), json!(3600)), "{cancelled}");
    let fence = &events_of(&history, "TimerCancelled")[0]["payload"];
    assert_eq!(fence["cancellation_scope"]["schema"], "durable-workflow.scoped-timer-cancellation/v1", "{fence}");
    // Both waits are closed in the run's projection.
    assert_eq!(current_waits(&app, &run).await, 0);

    // A repeated delivery, and one from a fresh runtime, answer the same
    // receipts and write nothing.
    let count = history.as_array().unwrap().len();
    let (status, again) = call(&app, &resume, "cancellation-scopes/deliver", at.clone()).await;
    assert_eq!((status, &again["history_event_id"], &again["wait_cancellations"]),
        (StatusCode::OK, &delivered["history_event_id"], &delivered["wait_cancellations"]), "{again}");
    let fresh = router(database.open().await.unwrap());
    let (status, again) = call(&fresh, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &again["wait_cancellations"], &again["timer_cancellations"]),
        (StatusCode::OK, &delivered["wait_cancellations"], &delivered["timer_cancellations"]), "{again}");
    assert_eq!(history_of(&app, &run).await.as_array().unwrap().len(), count);

    // A signal that arrives after the fence is not applied to the cancelled
    // wait; it waits as a buffered signal.
    signal(&app, "scope-waits", "approve").await;
    let history = history_of(&app, &run).await;
    let received = &events_of(&history, "SignalReceived")[0]["payload"];
    assert!(received["signal_wait_id"].as_str().unwrap().starts_with("signal-command:"), "{received}");
    assert!(events_of(&history, "SignalApplied").is_empty(), "{history}");

    // The parent continues at the next authored sequence.
    let (status, body) = complete(&app, &resume, json!([{"type": "record_side_effect", "result": envelope(Payload::Long(7))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history_of(&app, &run).await;
    assert_eq!(events_of(&history, "SideEffectRecorded")[0]["payload"]["sequence"], 5, "{history}");
    assert!(events_of(&history, "SignalApplied").is_empty(), "{history}");
}

/// A wait whose signal arrived before the delivery keeps that outcome; the
/// delivery records no wait cancellation and reports the timeout the signal
/// cancelled.
#[tokio::test]
async fn a_wait_resolved_before_delivery_keeps_its_outcome() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-signalled").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([signal_wait(Some(&scope), "approve", Some(3600))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    signal(&app, "scope-signalled", "approve").await;
    let resumed = claim(&app).await;
    let (status, body) = complete(&app, &resumed, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history_of(&app, &run).await;
    assert_eq!((events_of(&history, "SignalApplied").len(), events_of(&history, "TimerCancelled").len()), (1, 1), "{history}");
    let request = request_id(&history);

    let resume = claim(&app).await;
    let at = boundary(&scope, &request, 4, "timer");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    let wait = &delivered["wait_cancellations"][0];
    assert_eq!((wait["cancelled"].clone(), wait["history_event_id"].clone()),
        (json!(false), ids(&app, &run, "SignalReceived").await[0].clone()), "{delivered}");
    assert_eq!((delivered["timer_cancellations"][0]["fenced"].clone(), delivered["timer_cancellations"][0]["history_event_id"].clone()),
        (json!(true), ids(&app, &run, "TimerCancelled").await[0].clone()), "{delivered}");
    let history = history_of(&app, &run).await;
    assert!(events_of(&history, "SignalWaitCancelled").is_empty(), "{history}");
    assert_eq!(events_of(&history, "TimerCancelled").len(), 1, "{history}");
}

/// A timeout that fired before the delivery keeps its outcome; nothing is
/// cancelled and the timer receipt is unfenced.
#[tokio::test]
async fn a_timeout_that_fired_first_keeps_its_outcome() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-timed-out").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([condition_wait(Some(&scope), None, Some(1))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let fired = next_task(&app).await;
    let history = history_of(&app, &run).await;
    assert_eq!(events_of(&history, "TimerFired").len(), 1, "{history}");
    let (status, body) = complete(&app, &fired, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);

    let resume = claim(&app).await;
    let at = boundary(&scope, &request, 4, "timer");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!((delivered["wait_cancellations"][0]["cancelled"].clone(), delivered["timer_cancellations"][0]["fenced"].clone(),
        delivered["timer_cancellations"][0]["history_event_id"].clone()), (json!(false), json!(false), Value::Null), "{delivered}");
    let history = history_of(&app, &run).await;
    assert!(events_of(&history, "ConditionWaitCancelled").is_empty() && events_of(&history, "TimerCancelled").is_empty(), "{history}");
}

/// Refusals: an older protocol, an unknown or prepared scope, an occurrence
/// that changes scope, and one its scope cancelled.
#[tokio::test]
async fn scoped_waits_are_refused_where_a_scope_cannot_take_them() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-wait-refusals").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let before = history_of(&app, &run).await.as_array().unwrap().len();
    let (status, body) = call_at(&app, &first, "complete", json!({"commands": [signal_wait(Some(&scope), "approve", None)]}), "1.19").await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("cancellation_scope_membership_unavailable")), "{body}");
    for (command, reason) in [
        (signal_wait(Some("missing"), "approve", None), "operation_scope_not_recorded"),
        (condition_wait(Some("missing"), None, None), "operation_scope_not_recorded"),
    ] {
        let (status, body) = complete(&app, &first, json!([command])).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some(reason)), "{command} {body}");
    }
    // An occurrence stays in the scope of its first opening.
    let (status, body) = complete(&app, &first, json!([condition_wait(Some(&scope), Some("occurrence-1"), Some(3600)),
        condition_wait(None, Some("occurrence-1"), Some(3600))])).await;
    assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some("condition_wait_occurrence_mismatch")), "{body}");
    assert_eq!(history_of(&app, &run).await.as_array().unwrap().len(), before);

    // A delivered scope admits no new wait, and its cancelled occurrence
    // cannot be reopened elsewhere.
    let (status, body) = complete(&app, &first, json!([condition_wait(Some(&scope), Some("occurrence-1"), Some(3600)), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);
    let resume = claim(&app).await;
    let at = boundary(&scope, &request, 2, "condition");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["wait_cancellations"][0]["cancelled"]), (StatusCode::OK, &json!(true)), "{delivered}");
    for (command, reason) in [
        (signal_wait(Some(&scope), "approve", None), "operation_scope_cancellation_prepared"),
        (condition_wait(None, Some("occurrence-1"), Some(3600)), "condition_wait_occurrence_cancelled"),
    ] {
        let (status, body) = complete(&app, &resume, json!([command])).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some(reason)), "{command} {body}");
    }
}

/// An activity and a timer selection member, the qualified pair.
fn selection_member(scope: &str, index: i64) -> Value {
    let kind = if index == 0 { "activity" } else { "timer" };
    let group = json!({"parallel_group_id": "select-calls:2:2", "parallel_group_kind": "mixed", "parallel_group_base_sequence": 2,
        "parallel_group_size": 2, "parallel_group_index": index, "parallel_group_mode": "select", "selection_member_key": kind,
        "selection_member_index": index, "selection_member_base_sequence": 2 + index, "selection_member_size": 1,
        "selection_member_kind": kind});
    let mut command = if index == 0 {
        json!({"type": "schedule_activity", "activity_type": "act", "queue": "test", "arguments": envelope(Payload::Array(vec![]))})
    } else {
        json!({"type": "start_timer", "delay_seconds": 3600})
    };
    command["cancellation_scope_id"] = json!(scope);
    for (field, value) in group.as_object().unwrap() {
        command[field] = value.clone();
    }
    command["parallel_group_path"] = json!([group]);
    command
}

/// A selection handle awaited at the next sequence over a range already
/// authored below it is a scope delivery boundary.
#[tokio::test]
async fn a_scope_delivers_at_a_selection_handle() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-selection").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([selection_member(&scope, 0), selection_member(&scope, 1), cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);
    let resume = claim(&app).await;
    let handle = |sequence: i64, operation: i64, span: i64| json!({"scope_id": scope, "request_id": request, "sequence": sequence,
        "call_kind": "selection_handle", "operation_sequence": operation, "operation_sequence_span": span});
    for (at, reason) in [(handle(4, 2, 2), "cancellation_delivery_sequence_mismatch"), (handle(5, 2, 4), "cancellation_delivery_sequence_mismatch"),
        (handle(5, 1, 1), "cancellation_delivery_sequence_mismatch")]
    {
        let (status, body) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::CONFLICT, Some(reason)), "{at} {body}");
    }
    let at = handle(5, 2, 2);
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!((delivered["activity_cancellations"][0]["fenced"].clone(), delivered["timer_cancellations"][0]["fenced"].clone()),
        (json!(true), json!(true)), "{delivered}");
    let history = history_of(&app, &run).await;
    let marker = &events_of(&history, "CancellationScopeDelivered")[0]["payload"];
    assert_eq!((marker["call_kind"].clone(), marker["operation_sequence"].clone(), marker["operation_sequence_span"].clone()),
        (json!("selection_handle"), json!(2), json!(2)), "{marker}");
}

/// The scope worker, also declaring a `stop` update and an `approve` signal.
/// Registered after the run starts, so the run's start records no durable
/// contract: its first completion binds this one, which admits the update
/// and the signal, and a received signal advances the run only through its
/// wait.
async fn register_update_worker(app: &Router) {
    let (status, body) = request_protocol(app, "POST", "/api/worker/register", json!({"worker_id": "scope-worker", "task_queue": "test",
        "runtime": "php", "supported_workflow_types": ["echo"], "supported_activity_types": ["act"],
        "capabilities": ["cooperative_cancellation", "workflow_updates"], "workflow_command_contracts": {"echo": {
            "signals": ["approve"], "signal_contracts": [{"name": "approve", "parameters": []}], "updates": ["stop"], "update_validators": [],
            "update_contracts": [{"name": "stop", "parameters": []}]}}}), PROTOCOL).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Accept an update without waiting for its completion; it gets the run's
/// next workflow task.
async fn accept_update(app: &Router, workflow: &str) -> Value {
    let (status, update) = request(app, "POST", &format!("/api/workflows/{workflow}/update/stop"),
        json!({"input": envelope(Payload::Array(vec![])), "wait_for": "accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    update
}

fn complete_update(update: &Value) -> Value {
    json!({"type": "complete_update", "update_id": update["update_id"], "result": envelope(Payload::String("requested".into()))})
}

/// Server #1882: an update and a signal arrive together at a scoped signal
/// wait, as the Go SDK's live `kept` case sends them. The signal is received
/// for the wait while the update's task is open, so no signal task can be
/// created yet. The update cancels the scope, and the delivery keeps the
/// received signal as the wait's outcome. The scope-request task's
/// completion must then offer that signal its own task, which applies it.
#[tokio::test]
async fn a_signal_received_before_the_fence_is_applied_on_its_own_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "scope-kept").await;
    register_update_worker(&app).await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([signal_wait(Some(&scope), "approve", None)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let update = accept_update(&app, "scope-kept").await;
    signal(&app, "scope-kept", "approve").await;
    let history = history_of(&app, &run).await;
    let wait_id = events_of(&history, "SignalWaitOpened")[0]["payload"]["signal_wait_id"].clone();
    let received = events_of(&history, "SignalReceived")[0]["payload"].clone();
    assert_eq!(received["signal_wait_id"], wait_id, "{history}");

    // The update's task cancels the scope.
    let updating = claim(&app).await;
    assert_eq!(updating["workflow_update_id"], update["update_id"], "{updating}");
    let (status, body) = complete(&app, &updating, json!([cancel(&scope), complete_update(&update)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);

    // The scope's delivery at the wait keeps its received signal.
    let resume = claim(&app).await;
    assert_eq!(resume["resume_source_kind"], "cancellation_scope_request", "{resume}");
    let at = boundary(&scope, &request, 2, "signal");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");
    assert_eq!(delivered["wait_cancellations"], json!([{"kind": "signal", "wait_id": wait_id, "sequence": 2, "cancelled": false,
        "history_event_id": ids(&app, &run, "SignalReceived").await[0]}]), "{delivered}");

    // The workflow observes the cancellation and waits for the signal again,
    // outside the cancelled scope. The completion offers the kept signal.
    let (status, body) = complete(&app, &resume, json!([signal_wait(None, "approve", None)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"].as_array().map(Vec::len), Some(1), "{body}");
    let applying = claim(&app).await;
    assert_eq!((applying["task_id"].clone(), applying["resume_source_kind"].clone(), applying["workflow_signal_id"].clone(),
        applying["signal_wait_id"].clone()),
        (body["created_task_ids"][0].clone(), json!("workflow_signal"), received["signal_id"].clone(), wait_id.clone()), "{applying}");
    let (status, body) = complete(&app, &applying, json!([{"type": "complete_workflow", "result": envelope(Payload::String("raced".into()))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");

    let history = history_of(&app, &run).await;
    let applied = events_of(&history, "SignalApplied");
    assert_eq!(applied.len(), 1, "{history}");
    assert_eq!((applied[0]["payload"]["signal_wait_id"].clone(), applied[0]["payload"]["sequence"].clone()), (wait_id, json!(2)), "{history}");
    assert!(events_of(&history, "SignalRejected").is_empty() && events_of(&history, "SignalWaitCancelled").is_empty(), "{history}");
    let order = kinds(&history);
    assert_eq!(order.last().map(String::as_str), Some("WorkflowCompleted"), "{order:?}");
}

/// Server #1882, through a run cancellation: the signal is received for the
/// scoped wait while the cancellation's task is open. The run's request
/// reaches the scope, whose delivery keeps the signal. Cleanup goes on past
/// that task, and the signal gets its own task before the run closes
/// cancelled.
#[tokio::test]
async fn a_run_cancellation_keeps_a_received_scoped_signal_for_its_own_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "scope-run-kept").await;
    register_update_worker(&app).await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([signal_wait(Some(&scope), "approve", None)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = request(&app, "POST", "/api/workflows/scope-run-kept/request-cancellation",
        json!({"reason": "stop", "cleanup_timeout_seconds": 300})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let pending = body["cancellation_request"].clone();
    signal(&app, "scope-run-kept", "approve").await;
    let history = history_of(&app, &run).await;
    let wait_id = events_of(&history, "SignalWaitOpened")[0]["payload"]["signal_wait_id"].clone();
    let received = events_of(&history, "SignalReceived")[0]["payload"].clone();
    assert_eq!(received["signal_wait_id"], wait_id, "{history}");
    let scope_request = events_of(&history, "CancellationScopeRequested").into_iter()
        .find(|event| event["payload"]["scope_id"] == json!(scope)).unwrap_or_else(|| panic!("{history}"))["payload"]["request_id"].clone();

    // The run's request reaches the wait through its scope's delivery.
    let resume = claim(&app).await;
    let (status, refused) = super::cooperative_children::deliver(&app, &resume, &pending, 2, "signal").await;
    assert_eq!((status, &refused["reason"]), (StatusCode::CONFLICT, &json!("cancellation_delivery_requires_scope")), "{refused}");
    let at = boundary(&scope, &scope_request, 2, "signal");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["wait_cancellations"][0]["cancelled"]), (StatusCode::OK, &json!(false)), "{delivered}");
    // The run's own request is delivered at the cleanup's first await.
    let (status, delivered) = super::cooperative_children::deliver(&app, &resume, &pending, 3, "timer").await;
    assert_eq!((status, &delivered["delivered"]), (StatusCode::OK, &json!(true)), "{delivered}");

    // Cleanup goes on past this task (it cannot open a wait), and the kept
    // signal gets its task.
    let (status, body) = complete(&app, &resume, json!([{"type": "start_timer", "delay_seconds": 3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let applying = claim(&app).await;
    assert!(body["created_task_ids"].as_array().unwrap().contains(&applying["task_id"]), "{body} {applying}");
    assert_eq!((applying["resume_source_kind"].clone(), applying["workflow_signal_id"].clone()),
        (json!("workflow_signal"), received["signal_id"].clone()), "{applying}");
    let (status, body) = complete(&app, &applying, json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = history_of(&app, &run).await;
    assert_eq!(events_of(&history, "SignalApplied").len(), 1, "{history}");
    assert!(events_of(&history, "SignalRejected").is_empty(), "{history}");
    assert_eq!(kinds(&history).last().map(String::as_str), Some("WorkflowCancelled"), "{history}");
}

/// Server #1895: the condition-wait counterpart of #1882. A run with no
/// recorded signal contract waits on a condition in a scope. A signal that
/// condition could take is received while the update's task is open, so it
/// gets no task. The update cancels the scope, and its scope-request task
/// fences the wait and closes the run, after the SDK's replay ran the
/// signal's handler. The close must give the signal its own task, as a
/// recorded contract does, rather than reject it after `WorkflowCompleted`.
#[tokio::test]
async fn a_signal_a_fenced_condition_could_take_gets_its_task_before_the_close() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let run = start(&app, "scope-condition-kept").await;
    register_update_worker(&app).await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([condition_wait(Some(&scope), None, Some(3600))])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let update = accept_update(&app, "scope-condition-kept").await;
    signal(&app, "scope-condition-kept", "approve").await;
    let history = history_of(&app, &run).await;
    let received = events_of(&history, "SignalReceived")[0]["payload"].clone();
    let wait_id = events_of(&history, "ConditionWaitOpened")[0]["payload"]["condition_wait_id"].clone();

    // The update's task cancels the scope; its scope-request task comes
    // first, so the signal still has no task.
    let updating = claim(&app).await;
    assert_eq!(updating["workflow_update_id"], update["update_id"], "{updating}");
    let (status, body) = complete(&app, &updating, json!([cancel(&scope), complete_update(&update)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);
    let resume = claim(&app).await;
    assert_eq!(resume["resume_source_kind"], "cancellation_scope_request", "{resume}");
    assert!(claim(&app).await.is_null(), "one open workflow task");

    // The delivery fences the condition wait, which the signal never
    // satisfied.
    let at = boundary(&scope, &request, 2, "condition");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["wait_cancellations"][0]["wait_id"], &delivered["wait_cancellations"][0]["cancelled"]),
        (StatusCode::OK, &wait_id, &json!(true)), "{delivered}");

    // The replay ran the handler and closes the run. The close waits for the
    // signal's own task.
    let (status, body) = complete(&app, &resume, json!([{"type": "complete_workflow", "result": envelope(Payload::String("done".into()))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("waiting")), "{body}");
    assert_eq!(body["created_task_ids"].as_array().map(Vec::len), Some(1), "{body}");
    assert!(events_of(&history_of(&app, &run).await, "SignalRejected").is_empty());
    let applying = claim(&app).await;
    assert_eq!((applying["task_id"].clone(), applying["resume_source_kind"].clone(), applying["workflow_signal_id"].clone()),
        (body["created_task_ids"][0].clone(), json!("workflow_signal"), received["signal_id"].clone()), "{applying}");
    let (status, body) = complete(&app, &applying, json!([{"type": "complete_workflow", "result": envelope(Payload::String("done".into()))}])).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");

    let history = history_of(&app, &run).await;
    assert_eq!(events_of(&history, "SignalApplied").len(), 1, "{history}");
    assert!(events_of(&history, "SignalRejected").is_empty() && events_of(&history, "ConditionWaitSatisfied").is_empty(), "{history}");
    let order = kinds(&history);
    assert_eq!(order.last().map(String::as_str), Some("WorkflowCompleted"), "{order:?}");
}

/// Server #1895, for a worker that declares no handler for the signal: the
/// fenced condition still holds the close for the signal's own task, and
/// that task's completion is accepted, although nothing applies the signal.
/// Without application evidence the close then rejects it, as Core does.
#[tokio::test]
async fn a_fenced_condition_signal_without_a_declared_handler_is_rejected_after_its_turn() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_worker(&app).await;
    let run = start(&app, "scope-condition-undeclared").await;
    let first = claim(&app).await;
    let scope = open_scope(&app, &first, 1).await;
    let (status, body) = complete(&app, &first, json!([condition_wait(Some(&scope), None, Some(3600)),
        {"type": "start_timer", "delay_seconds": 1}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The timer's task is open when the signal arrives, and cancels the scope.
    let fired = next_task(&app).await;
    signal(&app, "scope-condition-undeclared", "approve").await;
    let (status, body) = complete(&app, &fired, json!([cancel(&scope)])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = request_id(&history_of(&app, &run).await);
    let resume = claim(&app).await;
    assert_eq!(resume["resume_source_kind"], "cancellation_scope_request", "{resume}");
    let at = boundary(&scope, &request, 2, "condition");
    let (status, prepared) = call(&app, &resume, "cancellation-scopes/prepare", at.clone()).await;
    assert_eq!((status, &prepared["prepared"]), (StatusCode::OK, &json!(true)), "{prepared}");
    let (status, delivered) = call(&app, &resume, "cancellation-scopes/deliver", at).await;
    assert_eq!((status, &delivered["wait_cancellations"][0]["cancelled"]), (StatusCode::OK, &json!(true)), "{delivered}");

    let close = json!([{"type": "complete_workflow", "result": envelope(Payload::Null)}]);
    let (status, body) = complete(&app, &resume, close.clone()).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("waiting")), "{body}");
    let signalled = claim(&app).await;
    assert_eq!(signalled["resume_source_kind"], "workflow_signal", "{signalled}");
    let (status, body) = complete(&app, &signalled, close).await;
    assert_eq!((status, &body["run_status"]), (StatusCode::OK, &json!("completed")), "{body}");
    let history = history_of(&app, &run).await;
    assert!(events_of(&history, "SignalApplied").is_empty(), "{history}");
    let order = kinds(&history);
    assert_eq!(&order[order.len() - 2..], ["WorkflowCompleted", "SignalRejected"], "{order:?}");
}
