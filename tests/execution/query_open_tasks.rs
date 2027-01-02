//! Queries admitted while their run has an open workflow task, as in published
//! PHP's `WorkflowQueryTaskBroker`: the query waits for its claim instead of
//! being refused, and a task leased at admission fixes its history cutoff.
use super::*;

async fn register_query_worker(app: &Router, worker: &str) {
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":worker,"task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["query_tasks"],
        "workflow_command_contracts":{"echo":{"queries":["state"],"signals":["go"],
            "signal_contracts":[{"name":"go","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn query_poll(app: &Router, worker: &str, timeout: u64) -> Value {
    let (status, body) = request(app, "POST", "/api/worker/query-tasks/poll",
        json!({"worker_id":worker,"task_queue":"test","timeout_seconds":timeout})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

pub(super) fn query_request(app: &Router, workflow: &str, run: &Value) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let app = app.clone();
    let path = format!("/api/workflows/{workflow}/runs/{}/query/state", run.as_str().unwrap());
    tokio::spawn(async move {
        request(&app, "POST", &path, json!({"input":envelope(Payload::Array(vec![]))})).await
    })
}

/// Polls until the query is admitted and the poll reports something other
/// than an empty queue.
pub(super) async fn admitted_poll(app: &Router, worker: &str, timeout: u64) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let body = query_poll(app, worker, timeout).await;
            if body["poll_status"] != "empty" {
                break body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the query is admitted")
}

async fn answer(app: &Router, claim: &Value, value: i64) {
    let (status, body) = request(app, "POST",
        &format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap()),
        json!({"lease_owner":claim["lease_owner"],"query_task_attempt":claim["query_task_attempt"],
            "result_envelope":envelope(Payload::Long(value))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn sequences(claim: &Value) -> Vec<i64> {
    claim["history_events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["sequence"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_query_during_a_leased_workflow_task_waits_and_reads_history_to_its_cutoff() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_query_worker(&app, "query-worker").await;
    let started = start(&app, "leased-query").await;
    let task = poll(&app, "query-worker", "workflow").await;
    let before = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let cutoff = before.as_array().unwrap().len() as i64;
    let query = query_request(&app, "leased-query", &started["run_id"]);
    // While the task stays leased the query waits, and a poll that finds
    // only held queries ends as PHP's `workflow_task_leased`.
    let held = admitted_poll(&app, "query-worker", 1).await;
    assert_eq!(held["task"], Value::Null, "{held}");
    assert_eq!(held["poll_status"], "workflow_task_leased");
    assert!(!query.is_finished());
    assert_eq!(
        finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":60}])).await.0,
        StatusCode::OK
    );
    let claim = query_poll(&app, "query-worker", 5).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    let claim = &claim["task"];
    // The task leased at admission fixed the history the query reads.
    assert_eq!(claim["history_cutoff_sequence"], cutoff);
    assert_eq!(claim["last_history_sequence"], cutoff);
    assert_eq!(sequences(claim), (1..=cutoff).collect::<Vec<_>>());
    let after = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert!(after.as_array().unwrap().len() as i64 > cutoff);
    answer(&app, claim, 7).await;
    let (status, body) = query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result_envelope"], envelope(Payload::Long(7)));
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_ready_resume_task_holds_the_query_until_the_worker_applies_it() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_query_worker(&app, "query-worker").await;
    let started = start(&app, "resumed-query").await;
    let task = poll(&app, "query-worker", "workflow").await;
    assert_eq!(
        finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":1}])).await.0,
        StatusCode::OK
    );
    // The fired timer's resume task is ready but its effect is not in history.
    let resumed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
            if history.as_array().unwrap().iter().any(|event| event["event_type"] == "TimerFired") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    resumed.await.expect("the timer fires");
    let query = query_request(&app, "resumed-query", &started["run_id"]);
    // PHP ends such a poll at once with `workflow_task_pending`.
    let pending = admitted_poll(&app, "query-worker", 5).await;
    assert_eq!(pending["task"], Value::Null, "{pending}");
    assert_eq!(pending["poll_status"], "workflow_task_pending");
    let resume = poll(&app, "query-worker", "workflow").await;
    assert!(!resume.is_null());
    // Leased, the resume task still holds the query.
    assert_eq!(query_poll(&app, "query-worker", 1).await["poll_status"], "workflow_task_leased");
    assert_eq!(
        finish_task(&app, &resume, json!([{"type":"start_timer","delay_seconds":60}])).await.0,
        StatusCode::OK
    );
    let claim = query_poll(&app, "query-worker", 5).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    let claim = &claim["task"];
    // Admitted without a leased task, the query reads the history at its claim.
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let last = history.as_array().unwrap().len() as i64;
    assert_eq!(claim["history_cutoff_sequence"], Value::Null);
    assert_eq!(claim["last_history_sequence"], last);
    assert_eq!(sequences(claim), (1..=last).collect::<Vec<_>>());
    answer(&app, claim, 8).await;
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_runs_first_task_and_an_observed_signal_do_not_hold_the_query() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_query_worker(&app, "query-worker").await;
    let started = start(&app, "first-task-query").await;
    // A ready first task is not a resume: the query is claimed at once.
    let query = query_request(&app, "first-task-query", &started["run_id"]);
    let claim = admitted_poll(&app, "query-worker", 5).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    assert_eq!(claim["task"]["history_cutoff_sequence"], Value::Null);
    answer(&app, &claim["task"], 1).await;
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    let task = poll(&app, "query-worker", "workflow").await;
    assert_eq!(
        finish_task(&app, &task, json!([{"type":"open_signal_wait","signal_name":"go"}])).await.0,
        StatusCode::OK
    );
    let signal = request(&app, "POST",
        &format!("/api/workflows/first-task-query/runs/{}/signal/go", started["run_id"].as_str().unwrap()),
        json!({"input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(signal.0, StatusCode::ACCEPTED, "{}", signal.1);
    // The signal's resume task is ready, but the query already observes its
    // `SignalReceived`, so it does not wait for the worker.
    let query = query_request(&app, "first-task-query", &started["run_id"]);
    let claim = admitted_poll(&app, "query-worker", 5).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    let events = &claim["task"]["history_events"];
    assert_eq!(events.as_array().unwrap().last().unwrap()["event_type"], "SignalReceived");
    answer(&app, &claim["task"], 2).await;
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    runtime.close().await;
    database.remove().await;
}

fn received(task: &Value) -> Vec<Value> {
    task["history_events"].as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived")
        .map(|event| event["payload"].clone())
        .collect()
}

/// A query admitted while a workflow task is leased: it is held, with a cutoff.
async fn held_query(app: &Router, workflow: &str, run: &Value) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let query = query_request(app, workflow, run);
    let held = admitted_poll(app, "query-worker", 1).await;
    assert_eq!(held["poll_status"], "workflow_task_leased", "{held}");
    query
}

async fn leased_claim(app: &Router) -> Value {
    let claim = query_poll(app, "query-worker", 5).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    claim["task"].clone()
}

// Server #1922: query history carries a consumed signal's late
// `workflow_sequence`, as published PHP's did, but only once the history
// through the query's cutoff holds the signal's application.
#[tokio::test]
async fn a_query_shows_a_signals_late_sequence_only_when_its_cutoff_holds_the_application() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    register_query_worker(&app, "query-worker").await;
    let started = start(&app, "late-signal-query").await;
    let (workflow, run) = (&started["workflow_id"], &started["run_id"]);
    let reopen = json!([{"type":"open_signal_wait","signal_name":"go"}]);
    let task = poll(&app, "query-worker", "workflow").await;
    assert_eq!(finish_task(&app, &task, reopen.clone()).await.0, StatusCode::OK);
    let history = run_history(&app, workflow, run).await;
    let opened = history.as_array().unwrap().iter().find(|event| event["event_type"] == "SignalWaitOpened").unwrap();
    let wait = opened["payload"]["sequence"].clone();
    assert!(wait.is_i64(), "{opened}");
    let signal = || request(&app, "POST", "/api/workflows/late-signal-query/signal/go",
        json!({"input":envelope(Payload::Array(vec![]))}));

    // Handed out before the signal's task is, the query doesn't have the
    // application.
    assert_eq!(signal().await.0, StatusCode::ACCEPTED);
    let query = query_request(&app, "late-signal-query", run);
    let claim = admitted_poll(&app, "query-worker", 5).await["task"].clone();
    let task = poll(&app, "query-worker", "workflow").await;
    assert_eq!(applied(&task).len(), 1, "{task}");
    assert!(claim["history_events"].as_array().unwrap().iter().all(|event| event["event_type"] != "SignalApplied"), "{claim}");
    let signals = received(&claim);
    assert_eq!(signals.len(), 1, "{claim}");
    assert!(signals[0].get("workflow_sequence").is_none(), "applied later: {claim}");
    answer(&app, &claim, 1).await;
    assert_eq!(query.await.unwrap().0, StatusCode::OK);

    // The workflow task reads the member from the signal's record.
    assert_eq!(received(&task)[0]["workflow_sequence"], wait, "{task}");
    assert_eq!(signal().await.0, StatusCode::ACCEPTED);
    // So does a query whose cutoff is past the application. The second
    // signal, applied after that cutoff, still shows none.
    let query = held_query(&app, "late-signal-query", run).await;
    assert_eq!(finish_task(&app, &task, reopen).await.0, StatusCode::OK);
    let claim = leased_claim(&app).await;
    let task = poll(&app, "query-worker", "workflow").await;
    assert_eq!(applied(&task).len(), 1, "{task}");
    let cutoff = claim["history_cutoff_sequence"].as_i64().expect("a cutoff");
    assert!(claim["history_events"].as_array().unwrap().iter()
        .any(|event| event["event_type"] == "SignalApplied" && event["sequence"].as_i64() < Some(cutoff)), "{claim}");
    let signals = received(&claim);
    assert_eq!(signals.len(), 2, "{claim}");
    assert_eq!(signals[0]["workflow_sequence"], wait, "{claim}");
    assert!(signals[1].get("workflow_sequence").is_none(), "{claim}");
    answer(&app, &claim, 2).await;
    assert_eq!(query.await.unwrap().0, StatusCode::OK);
    // The run's own history still shows the event as recorded.
    let history = run_history(&app, workflow, run).await;
    let recorded = history.as_array().unwrap().iter().find(|event| event["event_type"] == "SignalReceived").unwrap();
    assert!(recorded["payload"].get("workflow_sequence").is_none(), "{history}");
    runtime.close().await;
    database.remove().await;
}

/// A query reads its run before it waits for the transition lock. A workflow
/// that continues as new meanwhile is still there, and its next run answers.
#[tokio::test]
async fn a_query_finds_the_run_that_follows() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register_query_worker(&app, "w").await;
    let first = start(&app, "goes-on").await;
    let task = poll(&app, "w", "workflow").await;
    let lock = read_snapshots::hold_transition_lock(&database).await;
    let continues = {
        let app = app.clone();
        tokio::spawn(async move { finish_task(&app, &task, json!([{"type":"continue_as_new"}])).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let query = {
        let app = app.clone();
        tokio::spawn(async move {
            request(&app, "POST", "/api/workflows/goes-on/query/state", json!({"input":envelope(Payload::Array(vec![]))})).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    lock.release().await;
    let (status, body) = continues.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let claim = admitted_poll(&app, "w", 1).await;
    assert_eq!(claim["poll_status"], "leased", "{claim}");
    answer(&app, &claim["task"], 7).await;
    let (status, body) = query.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(body["run_id"], first["run_id"], "{body}");
}
