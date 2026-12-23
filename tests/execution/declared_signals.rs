use super::*;

// Workflow 2.9.0 `PendingMessageTask` and `UnprojectedSignalDelivery`: the
// server cannot load an external worker's workflow class, so a run delivers
// a received signal its durable command contract declares even when no wait
// for it is open. The worker gets a signal task and the signal is applied
// without a workflow sequence. A run started before its worker registered
// uses the declaration it bound at its first accepted completion (Server
// #1947). The declaration need not be a complete durable contract: a query
// or update named without its handler contract does not stop the declared
// signals (Server #1969). An undeclared signal, or any signal of a run without
// a worker declaration, waits for a wait that takes it.

fn declaring_worker(worker: &str) -> Value {
    json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"workflow_command_contracts":{"echo":{"signals":["note"],
            "signal_contracts":[{"name":"note","parameters":[]}]}}})
}

async fn signal(app: &Router, workflow: &str, name: &str) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/workflows/{workflow}/signal/{name}"), json!([])).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

/// A started run of the declaring worker, waiting on a long timer.
async fn waiting_on_a_timer(app: &Router, workflow: &str) -> Value {
    let started = start(app, workflow).await;
    let task = poll(app, "declaring", "workflow").await;
    let (status, body) = finish_task(app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    started
}

#[tokio::test]
async fn a_declared_signal_without_an_open_wait_gets_its_own_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    let started = waiting_on_a_timer(&app, "declared-delivery").await;
    signal(&app, "declared-delivery", "note").await;
    let task = poll(&app, "declaring", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "the declared signal gets a task: {task}");
    // The SDKs acknowledge a task without new commands as waiting for history.
    let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let applied = events(&history, "SignalApplied");
    assert_eq!(applied.len(), 1, "{history}");
    assert_eq!(applied[0]["payload"]["signal_name"], "note");
    assert!(applied[0]["payload"].get("sequence").is_none(), "no wait, no sequence: {history}");
    assert_eq!(events(&history, "MessageCursorAdvanced").len(), 1, "{history}");
    assert!(events(&history, "TimerCancelled").is_empty(), "the timer wait stays open");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_signal_records WHERE status='applied' AND workflow_sequence IS NULL AND applied_at IS NOT NULL").await, 1);
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_commands WHERE command_type='signal' AND applied_at IS NOT NULL").await, 1);
    assert!(poll(&app, "declaring", "workflow").await.is_null(), "one delivery");
}

/// Server #1947: a run started before its worker registered binds that
/// worker's declaration at its first accepted completion. A signal the bound
/// declaration handles is delivered without an open wait, as it is to a run
/// that captured the declaration at start.
#[tokio::test]
async fn a_signal_the_bound_contract_declares_gets_its_own_task() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let started = start(&app, "bound-delivery").await;
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    let task = poll(&app, "declaring", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(events(&history, "WorkflowStarted")[0]["payload"]["declared_signals"].is_null(), "{history}");

    let receipt = signal(&app, "bound-delivery", "note").await;
    let task = poll(&app, "declaring", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "the bound declaration's signal gets a task: {task}");
    assert_eq!((&task["resume_source_kind"], &task["workflow_command_id"]), (&json!("workflow_signal"), &receipt["command_id"]), "{task}");
    let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let applied = events(&history, "SignalApplied");
    assert_eq!(applied.len(), 1, "{history}");
    assert_eq!(applied[0]["payload"]["signal_name"], "note");
    assert!(events(&history, "TimerCancelled").is_empty(), "the timer wait stays open");
    assert!(poll(&app, "declaring", "workflow").await.is_null(), "one delivery");

    // A signal the bound declaration does not handle is still admitted, as
    // the start captured no contract, and waits for a wait that takes it.
    signal(&app, "bound-delivery", "other").await;
    assert!(poll(&app, "declaring", "workflow").await.is_null(), "no task for a signal nothing can take");
}

/// Server #1969: a worker that names a query or update without its handler
/// contract leaves the run without a durable contract, but its declared
/// signals still wake the run. Before the fix the signal stayed received and
/// the run waited for the hour-long timer.
#[tokio::test]
async fn a_declared_signal_wakes_the_run_when_a_query_or_update_lacks_its_contract() {
    for (index, commands) in [
        json!({"signals":["note"],"queries":["state"]}),
        json!({"signals":["note"],"updates":["bump"],"update_validators":[]}),
        json!({"signals":["note"],"queries":["state"],"updates":["bump"]}),
    ].into_iter().enumerate() {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        let mut worker = declaring_worker("declaring");
        worker["workflow_command_contracts"]["echo"] = commands.clone();
        assert_eq!(request(&app, "POST", "/api/worker/register", worker).await.0, StatusCode::CREATED);
        let workflow = format!("name-only-{index}");
        let started = waiting_on_a_timer(&app, &workflow).await;
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        let declared = &events(&history, "WorkflowStarted")[0]["payload"];
        assert_eq!(declared["declared_signals"], json!(["note"]), "{commands}: {history}");
        let receipt = signal(&app, &workflow, "note").await;
        let task = poll(&app, "declaring", "workflow").await;
        assert_eq!(task["run_id"], started["run_id"], "{commands}: the declared signal gets a task: {task}");
        assert_eq!(task["resume_source_kind"], "workflow_signal", "{commands}: {task}");
        assert_eq!(task["workflow_command_id"], receipt["command_id"], "{commands}: {task}");
        let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(events(&history, "SignalApplied").len(), 1, "{commands}: {history}");
        assert!(events(&history, "TimerCancelled").is_empty(), "the timer wait stays open");
        assert!(poll(&app, "declaring", "workflow").await.is_null(), "{commands}: one delivery");

        // The contract is still not durable: an undeclared signal is admitted
        // and waits for a wait that takes it, as on a run without a contract.
        signal(&app, &workflow, "other").await;
        assert!(poll(&app, "declaring", "workflow").await.is_null(), "{commands}: no task for an undeclared signal");
        runtime.close().await;
        database.remove().await;
    }
}

#[tokio::test]
async fn an_undeclared_signal_waits_for_a_wait_that_takes_it() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    // A run started before any worker declared a contract binds the first
    // completing worker's declaration (Server #1947). It does not handle
    // `other`, so nothing delivers `other` without a wait either.
    start(&app, "uncontracted-delivery").await;
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    start(&app, "undeclared-delivery").await;
    for _ in 0..2 {
        let task = poll(&app, "declaring", "workflow").await;
        assert_eq!(finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await.0, StatusCode::OK);
    }
    // The captured contract makes `other` unknown, so it is refused outright;
    // a run whose start captured no contract admits it and keeps it received.
    let (status, refused) = request(&app, "POST", "/api/workflows/undeclared-delivery/signal/other", json!([])).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    signal(&app, "uncontracted-delivery", "other").await;
    assert!(poll(&app, "declaring", "workflow").await.is_null(), "no task for a signal nothing can take");
    assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_signal_records WHERE status='received'").await, 1);
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn pre_registration_false_wakes_record_only_the_declared_handler() {
    for tracked in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let runtime = if tracked { runtime.with_workflow_turn_recording() } else { runtime };
        let app = router(runtime.clone());
        let workflow = "started-before-registration";
        let run = start(&app, workflow).await;
        let mut worker = declaring_worker("declaring");
        worker["capabilities"] = json!(["condition_wait_resolution_clock"]);
        let (status, registered) = request(&app, "POST", "/api/worker/register", worker).await;
        assert_eq!(status, StatusCode::CREATED, "{registered}");
        let reopen = json!([{"type":"open_condition_wait","condition_key":"ready",
            "condition_wait_occurrence_id":"ready:0","condition_wait_resolution_clock_policy":"task_start_v1"}]);
        let first = poll(&app, "declaring", "workflow").await;
        assert_eq!(first["workflow_task_turn"].is_object(), tracked, "{first}");
        assert!(first.get("condition_wait_input_order_authoring").is_none(), "{first}");
        let (status, result) = finish_task(&app, &first, reopen.clone()).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let initial = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert!(events(&initial, "WorkflowStarted")[0]["payload"]["declared_signals"].is_null(), "{initial}");

        for (index, (name, handled)) in [("misnamed", false), ("note", true)].into_iter().enumerate() {
            signal(&app, workflow, name).await;
            let task = poll(&app, "declaring", "workflow").await;
            assert_eq!(task["resume_source_kind"], "workflow_signal", "{task}");
            assert_eq!(task["signal_name"], name, "{task}");
            let before = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            assert!(events(&before, "SignalApplied").is_empty(), "{before}");
            let (status, result) = finish_task(&app, &task, reopen.clone()).await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            assert!(events(&history, "ConditionWaitSatisfied").is_empty(), "{history}");
            assert_eq!(events(&history, "MessageCursorAdvanced").len(), index + 1, "{history}");
            let applications = events(&history, "SignalApplied");
            assert_eq!(applications.len(), usize::from(handled), "{history}");
            if let Some(application) = applications.first() {
                assert_eq!(application["payload"]["signal_name"], name, "{history}");
                assert_eq!(application["payload"]["signal_id"], task["workflow_signal_id"], "{history}");
                assert_eq!(application["payload"]["workflow_command_id"], task["workflow_command_id"], "{history}");
                assert!(application["payload"].get("sequence").is_none(), "{history}");
                if tracked {
                    assert_eq!(turn_inputs(&database).await,
                        [(application["sequence"].to_string(), task["workflow_task_turn"]["turn_sequence"].to_string())]);
                }
            }
        }

        signal(&app, workflow, "note").await;
        let failing = poll(&app, "declaring", "workflow").await;
        let (status, result) = finish_task(&app, &failing, json!([
            {"type":"fail_workflow","message":"signal handler threw"},
        ])).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert_eq!(events(&history, "WorkflowFailed").len(), 1, "{history}");
        // The bound declaration handles `note`, so the signal is applied
        // before the failure, as on a run that captured its contract.
        assert_eq!(events(&history, "SignalApplied").len(), 2, "{history}");
        runtime.close().await;
        database.remove().await;
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_pre_registration_signal_settles_the_condition_with_one_tracked_input() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap().with_workflow_turn_recording();
    let app = router(runtime.clone());
    let workflow = "settles-after-registration";
    let run = start(&app, workflow).await;
    let (workflow_id, run_id) = (&run["workflow_id"], &run["run_id"]);
    let mut worker = declaring_worker("declaring");
    worker["capabilities"] = json!(["condition_wait_resolution_clock"]);
    let (status, registered) = request(&app, "POST", "/api/worker/register", worker).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");

    let first = poll(&app, "declaring", "workflow").await;
    let (status, result) = finish_task(&app, &first, json!([
        {"type":"open_condition_wait","condition_key":"ready","condition_wait_occurrence_id":"ready:0",
            "condition_wait_resolution_clock_policy":"task_start_v1"},
    ])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow_id, run_id).await;
    assert!(events(&history, "WorkflowStarted")[0]["payload"]["declared_signals"].is_null(), "{history}");
    let [opening] = events(&history, "ConditionWaitOpened")[..] else { panic!("{history}") };
    let wait_id = &opening["payload"]["condition_wait_id"];

    signal(&app, workflow, "note").await;
    let wake = poll(&app, "declaring", "workflow").await;
    assert_eq!(wake["resume_source_kind"], "workflow_signal", "{wake}");
    assert_eq!(&wake["condition_wait_resolution_clock_wait_id"], wait_id, "{wake}");
    let mut body = completion(&wake, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}]));
    body["condition_wait_resolution_clock_wait_id"] = wait_id.clone();
    let path = format!("/api/worker/workflow-tasks/{}/complete", wake["task_id"].as_str().unwrap());
    let (status, result) = request(&app, "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["run_status"], "completed", "{result}");

    let history = run_history(&app, workflow_id, run_id).await;
    let [application] = events(&history, "SignalApplied")[..] else { panic!("{history}") };
    let [satisfaction] = events(&history, "ConditionWaitSatisfied")[..] else { panic!("{history}") };
    assert_eq!(application["payload"]["signal_id"], wake["workflow_signal_id"], "{history}");
    assert_eq!(application["payload"]["workflow_command_id"], wake["workflow_command_id"], "{history}");
    assert_eq!(satisfaction["payload"]["workflow_signal_id"], application["payload"]["signal_id"], "{history}");
    assert_eq!(&satisfaction["payload"]["condition_wait_id"], wait_id, "{history}");
    assert_eq!(satisfaction["payload"]["condition_wait_resolution_clock"], wake["condition_wait_resolution_clock"]);
    assert_eq!(application["payload"]["task"]["id"], wake["task_id"], "{history}");
    assert_eq!(satisfaction["payload"]["task"]["id"], wake["task_id"], "{history}");

    let export_path = format!("/api/workflows/{workflow}/runs/{}/history/export?schema_version=3", run_id.as_str().unwrap());
    let (status, bundle) = request(&app, "GET", &export_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(bundle["schema_version"], 3);
    assert_eq!(bundle["history_complete"], true);
    assert_eq!(bundle["workflow_task_turn_inputs"], json!([{
        "history_sequence":application["sequence"],"turn_sequence":wake["workflow_task_turn"]["turn_sequence"],
    }]));
    runtime.close().await;
    database.remove().await;
}

// Server 2.10.0 holds a worker's close when a deliverable signal committed
// after the worker read history. A declared signal is deliverable without a
// wait, so it holds the close too.
#[tokio::test]
async fn a_declared_signal_received_during_the_closing_task_defers_the_completion() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    let started = start(&app, "declared-deferral").await;
    let closing = poll(&app, "declaring", "workflow").await;
    signal(&app, "declared-deferral", "note").await;
    let (status, body) =
        finish_task(&app, &closing, json!([{"type":"complete_workflow","result":envelope(Payload::Long(1))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, described) = request(&app, "GET", "/api/workflows/declared-deferral", Value::Null).await;
    assert_eq!(described["status"], "waiting", "{described}");
    let delivery = poll(&app, "declaring", "workflow").await;
    assert_eq!(delivery["run_id"], started["run_id"], "{delivery}");
    let (status, body) =
        finish_task(&app, &delivery, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(events(&history, "SignalApplied").len(), 1, "{history}");
    assert_eq!(events(&history, "WorkflowCompleted").len(), 1, "{history}");
    assert!(events(&history, "SignalRejected").is_empty(), "{history}");
}

async fn waits_for_history(app: &Router, task: &Value) -> Value {
    let (status, body) = request(app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
        json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
            "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn start_with_note(app: &Router, workflow: &str) -> Value {
    let (status, run) = request(app, "POST", &format!("/api/workflows/{workflow}/signal-with-start/note"),
        json!({"workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![])),
            "signal_input":envelope(Payload::Array(vec![Payload::String("now".into())])),"request_id":"once"})).await;
    assert!(status.is_success(), "{run}");
    run
}

/// A run starts with a signal, before any worker knows its type. Go and
/// TypeScript workers answer the first task with "waiting for history" when the
/// workflow's first step is a race with that signal. The run learns from this
/// answer which signals the worker takes, and the signal gets its task at once.
#[tokio::test]
async fn a_signal_sent_with_the_start_gets_its_task_when_the_first_turn_waits_for_history() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    runtime.set_maintenance_repair(false);
    let app = router(runtime.clone());
    let run = start_with_note(&app, "signal-first").await;
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    let task = poll(&app, "declaring", "workflow").await;
    assert!(task["workflow_signal_id"].is_null(), "{task}");
    waits_for_history(&app, &task).await;
    let task = poll(&app, "declaring", "workflow").await;
    assert_eq!((&task["resume_source_kind"], &task["signal_name"]), (&json!("workflow_signal"), &json!("note")), "{task}");
    let (status, body) = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events(&history, "SignalApplied").len(), 1, "{history}");
    assert_eq!(events(&history, "ActivityScheduled").len(), 1, "{history}");
    runtime.close().await;
    database.remove().await;
}

/// 3.75.1 left such a run without a task and without the worker's declaration
/// until its next repair. If the upgrade comes in between, the run goes on.
#[tokio::test]
async fn a_run_that_3_75_1_left_waiting_for_its_signal_goes_on() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    runtime.set_maintenance_repair(false);
    let app = router(runtime.clone());
    let run = start_with_note(&app, "signal-first").await;
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    waits_for_history(&app, &poll(&app, "declaring", "workflow").await).await;
    database.execute("DELETE FROM dw_run_command_contracts").await;
    database.execute("DELETE FROM workflow_tasks WHERE status='ready'").await;
    database.execute("UPDATE workflow_run_summaries SET liveness_state='repair_needed',repair_blocked_reason=NULL,next_task_id=NULL").await;
    let (status, report) = request(&app, "POST", "/api/system/repair/pass", json!({})).await;
    assert_eq!((status, &report["repaired_missing_tasks"]), (StatusCode::OK, &json!(1)), "{report}");
    let mut task = poll(&app, "declaring", "workflow").await;
    if task["workflow_signal_id"].is_null() {
        waits_for_history(&app, &task).await;
        task = poll(&app, "declaring", "workflow").await;
    }
    assert_eq!(task["signal_name"], "note", "{task}");
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events(&history, "SignalApplied").len(), 1, "{history}");
    runtime.close().await;
    database.remove().await;
}
