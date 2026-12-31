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
    assert_eq!(applied(&task)[0]["payload"]["workflow_command_id"], receipt["command_id"], "{task}");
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

/// Declares `names` as signals, updates and queries of `echo`.
async fn declares(app: &Router, worker: &str, names: Option<&[&str]>) {
    let mut body = json!({"worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["workflow_updates","query_tasks"]});
    if let Some(names) = names {
        let contracts: Vec<_> = names.iter().map(|name| json!({"name":name,"parameters":[]})).collect();
        body["workflow_command_contracts"] = json!({"echo":{"signals":names,"signal_contracts":contracts,
            "queries":names,"query_contracts":contracts,"updates":names,"update_contracts":contracts,"update_validators":[]}});
    }
    let (status, body) = request(app, "POST", "/api/worker/register", body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// The run's next task, completed by `worker` with a timer.
async fn goes_on(app: &Router, worker: &str) {
    let task = poll(app, worker, "workflow").await;
    assert!(task.is_object(), "{worker}: {task}");
    let (status, body) = finish_task(app, &task, answering(&task, json!([{"type":"start_timer","delay_seconds":3600}]))).await;
    assert_eq!(status, StatusCode::OK, "{worker}: {body}");
}

/// Whether the run takes `name` as a signal, an update and a query, and its
/// details name it.
async fn takes(app: &Router, run: &Value, name: &str) -> [bool; 4] {
    let mut taken = [false; 4];
    let input = json!({"input":envelope(Payload::Array(vec![]))});
    for (index, route) in ["signal", "update", "query"].into_iter().enumerate() {
        // Nobody answers the query, so it's enough that it isn't refused.
        let path = format!("/api/workflows/declares/{route}/{name}");
        let answer = tokio::time::timeout(std::time::Duration::from_millis(500), request(app, "POST", &path, input.clone())).await;
        taken[index] = answer.as_ref().is_err() || answer.as_ref().is_ok_and(|(status, _)| *status != StatusCode::NOT_FOUND);
        assert!(taken[index] || answer.as_ref().is_ok_and(|(_, body)| body.to_string().contains("unknown")), "{route}: {answer:?}");
    }
    let (status, seen) = request(app, "GET", &format!("/api/workflows/declares/runs/{}/observation", run["run_id"].as_str().unwrap()), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    taken[3] = seen["command_contract"]["signals"].as_array().unwrap().iter().any(|signal| signal == name);
    taken
}

/// Server #2301: a run takes what the worker that completed its last task
/// declares. One that started without a declaration also takes a signal or a
/// query that nobody has declared.
#[tokio::test]
async fn the_declaration_of_the_last_worker_counts() {
    for early in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        if !early {
            declares(&app, "first", Some(&["go"])).await;
        }
        let run = start(&app, "declares").await;
        if early {
            declares(&app, "first", Some(&["go"])).await;
        }
        goes_on(&app, "first").await;
        assert_eq!(takes(&app, &run, "approve").await, [early, false, early, false], "{early}");

        // Its registration alone changes nothing.
        declares(&app, "second", Some(&["go", "approve"])).await;
        assert_eq!(takes(&app, &run, "approve").await, [early, false, early, false], "{early}");
        signal(&app, "declares", "go").await;
        goes_on(&app, "second").await;
        assert_eq!(takes(&app, &run, "approve").await, [true; 4], "{early}");

        // One that declares nothing leaves it as it is.
        declares(&app, "silent", None).await;
        goes_on(&app, "silent").await;
        assert_eq!(takes(&app, &run, "approve").await, [true; 4], "{early}");

        declares(&app, "third", Some(&["approve"])).await;
        goes_on(&app, "third").await;
        assert_eq!(takes(&app, &run, "go").await, [early, false, early, false], "{early}");
        assert_eq!(takes(&app, &run, "approve").await, [true; 4], "{early}");
        runtime.close().await;
        database.remove().await;
    }
}

/// A signal that only the later declaration names is delivered before the run
/// continues as new, like any declared one.
#[tokio::test]
async fn a_signal_of_the_later_declaration_survives_continue_as_new() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    declares(&app, "first", Some(&["go"])).await;
    let run = start(&app, "declares").await;
    goes_on(&app, "first").await;
    declares(&app, "second", Some(&["go", "approve"])).await;
    signal(&app, "declares", "go").await;
    goes_on(&app, "second").await;
    signal(&app, "declares", "go").await;
    let task = poll(&app, "second", "workflow").await;
    signal(&app, "declares", "approve").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let task = poll(&app, "second", "workflow").await;
    assert_eq!(task["run_id"], run["run_id"], "{task}");
    let history = run_history(&app, &json!("declares"), &run["run_id"]).await;
    assert_eq!(events(&history, "SignalApplied").last().unwrap()["payload"]["signal_name"], "approve", "{history}");
    let (status, body) = finish_task(&app, &task, json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, next) = request(&app, "GET", "/api/workflows/declares", Value::Null).await;
    assert_ne!(next["run_id"], run["run_id"], "{next}");
}

/// Server #1969: a worker that names a query or update without its handler
/// contract leaves the run without a durable contract, but its list of
/// signals still counts: a declared one wakes the run. Before the fix the
/// signal stayed received and the run waited for the hour-long timer.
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
        assert_eq!(applied(&task)[0]["payload"]["workflow_command_id"], receipt["command_id"], "{commands}: {task}");
        let (status, body) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],
                "failure":{"type":"WorkflowTaskWaitingForHistory","message":"Workflow task waiting for scheduled history."}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
        assert_eq!(events(&history, "SignalApplied").len(), 1, "{commands}: {history}");
        assert!(events(&history, "TimerCancelled").is_empty(), "the timer wait stays open");
        assert!(poll(&app, "declaring", "workflow").await.is_null(), "{commands}: one delivery");

        // The list also refuses the signals that it lacks.
        let (status, refused) = request(&app, "POST", &format!("/api/workflows/{workflow}/signal/other"), json!([])).await;
        assert_eq!((status, &refused["reason"]), (StatusCode::NOT_FOUND, &json!("unknown_signal")), "{commands}: {refused}");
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
async fn each_signal_an_open_condition_reads_is_recorded_as_applied() {
    for tracked in [false, true] {
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let runtime = if tracked { runtime.with_workflow_turn_recording() } else { runtime };
        let app = router(runtime.clone());
        let workflow = "started-before-registration";
        let run = start(&app, workflow).await;
        let worker = declaring_worker("declaring");
        let (status, registered) = request(&app, "POST", "/api/worker/register", worker).await;
        assert_eq!(status, StatusCode::CREATED, "{registered}");
        let first = poll(&app, "declaring", "workflow").await;
        assert_eq!(first["workflow_task_turn"].is_object(), tracked, "{first}");
        let (status, result) = finish_task(&app, &first, json!([{"type":"open_condition_wait","condition_key":"ready"}])).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        let initial = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
        assert!(events(&initial, "WorkflowStarted")[0]["payload"]["declared_signals"].is_null(), "{initial}");

        for (index, name) in ["undeclared", "note"].into_iter().enumerate() {
            signal(&app, workflow, name).await;
            let task = poll(&app, "declaring", "workflow").await;
            still_waiting(&app, &task).await;
            let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
            assert!(events(&history, "ConditionWaitSatisfied").is_empty(), "{history}");
            assert_eq!(events(&history, "MessageCursorAdvanced").len(), index + 1, "{history}");
            let applications = events(&history, "SignalApplied");
            assert_eq!(applications.len(), index + 1, "{history}");
            let application = applications[index];
            assert_eq!(application["payload"]["signal_name"], name, "{history}");
            assert_eq!(application["payload"]["signal_id"], applied_signal(&task), "{history}");
            assert!(application["payload"].get("sequence").is_none(), "{history}");
            if tracked {
                assert_eq!(turn_inputs(&database).await.last(),
                    Some(&(application["sequence"].to_string(), task["workflow_task_turn"]["turn_sequence"].to_string())));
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
        assert_eq!(events(&history, "SignalApplied").len(), 3, "{history}");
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
    let worker = declaring_worker("declaring");
    let (status, registered) = request(&app, "POST", "/api/worker/register", worker).await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");

    let first = poll(&app, "declaring", "workflow").await;
    let (status, result) = finish_task(&app, &first, json!([
        {"type":"open_condition_wait","condition_key":"ready"},
    ])).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let history = run_history(&app, workflow_id, run_id).await;
    assert!(events(&history, "WorkflowStarted")[0]["payload"]["declared_signals"].is_null(), "{history}");
    let [opening] = events(&history, "ConditionWaitOpened")[..] else { panic!("{history}") };
    let wait_id = &opening["payload"]["condition_wait_id"];

    signal(&app, workflow, "note").await;
    let wake = poll(&app, "declaring", "workflow").await;
    let body = completion(&wake, json!([{"type":"resolve_condition_wait","sequence":1},
        {"type":"complete_workflow","result":envelope(Payload::Long(1))}]));
    let path = format!("/api/worker/workflow-tasks/{}/complete", wake["task_id"].as_str().unwrap());
    let (status, result) = request(&app, "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["run_status"], "completed", "{result}");

    let history = run_history(&app, workflow_id, run_id).await;
    let [application] = events(&history, "SignalApplied")[..] else { panic!("{history}") };
    let [satisfaction] = events(&history, "ConditionWaitSatisfied")[..] else { panic!("{history}") };
    assert_eq!(application["payload"]["signal_id"], applied_signal(&wake), "{history}");
    assert_eq!(&satisfaction["payload"]["condition_wait_id"], wait_id, "{history}");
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

async fn start_with_note(app: &Router, workflow: &str) -> Value {
    let (status, run) = request(app, "POST", &format!("/api/workflows/{workflow}/signal-with-start/note"),
        json!({"workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![])),
            "signal_input":envelope(Payload::Array(vec![Payload::String("now".into())])),"request_id":"once"})).await;
    assert!(status.is_success(), "{run}");
    run
}

/// A run starts with a signal, before any worker knows its type. The first
/// task goes to a worker that declares the signal, so it has it already.
#[tokio::test]
async fn a_signal_sent_with_the_start_is_in_the_runs_first_task() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    runtime.set_maintenance_repair(false);
    let app = router(runtime.clone());
    let run = start_with_note(&app, "signal-first").await;
    assert_eq!(request(&app, "POST", "/api/worker/register", declaring_worker("declaring")).await.0, StatusCode::CREATED);
    let task = poll(&app, "declaring", "workflow").await;
    assert_eq!(events(&task["history_events"], "SignalApplied").len(), 1, "{task}");
    let (status, body) = finish_task(&app, &task, json!([{"type":"schedule_activity","activity_type":"act","arguments":envelope(Payload::Array(vec![]))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &run["workflow_id"], &run["run_id"]).await;
    assert_eq!(events(&history, "SignalApplied").len(), 1, "{history}");
    assert!(poll(&app, "declaring", "workflow").await.is_null(), "the signal needs no task of its own");
    runtime.close().await;
    database.remove().await;
}
