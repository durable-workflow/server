//! Server #1688: a completed update wakes an open condition wait (#1446). A
//! signal that arrives before any worker claims that wake takes the turn as
//! its own signal task. Its worker applies the signal and closes the run in
//! that one task. The update-free signal path already worked this way.
use super::*;

const CLOCK: &str = "condition_wait_resolution_clock";
const CONFIRMATION: &str = "condition_wait_resolution_clock_wait_id";

/// A worker shaped like the Python SDK's `tests.condition-deployment-recovery`
/// workflow: one `approve` signal, one `acknowledge` update and, when
/// `clocked`, the condition resolution clock.
async fn register_worker(app: &Router, clocked: bool) {
    let mut capabilities = vec!["workflow_updates"];
    if clocked {
        capabilities.extend(["condition_wait_input_order", CLOCK]);
    }
    let (status, body) = request(app, "POST", "/api/worker/register", json!({
        "worker_id":"approval-worker","task_queue":"test","runtime":"python",
        "supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":capabilities,
        "workflow_command_contracts":{"echo":{
            "signals":["approve"],"signal_contracts":[{"name":"approve","parameters":[]}],
            "updates":["acknowledge"],"update_validators":[],"update_contracts":[{"name":"acknowledge","parameters":[]}]}}
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn open_condition(clocked: bool) -> Value {
    let mut open = json!({"type":"open_condition_wait","condition_key":"approved",
        "condition_definition_fingerprint":format!("sha256:{}", "b".repeat(64)),
        "condition_wait_occurrence_id":"python:condition-wait:0"});
    if clocked {
        open["condition_wait_resolution_clock_policy"] = json!("task_start_v1");
    }
    open
}

async fn claim(app: &Router) -> Value {
    let task = poll(app, "approval-worker", "workflow").await;
    assert!(task.is_object(), "no workflow task was ready");
    task
}

/// The completion a worker sends: with the clock, it confirms the wait its
/// claim offered whenever it closes the run past that wait.
async fn complete(app: &Router, task: &Value, commands: Value, confirm: bool) -> (StatusCode, Value) {
    let mut body = completion(task, commands);
    if confirm && let Some(wait) = task.get(CONFIRMATION) {
        body[CONFIRMATION] = wait.clone();
    }
    request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body).await
}

fn events<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

#[tokio::test]
async fn a_signal_after_a_completed_update_closes_the_run_in_one_task() {
    // `leased`: a worker claimed the update's wake before the signal arrived.
    // That claim keeps its task, and the signal gets the next one.
    for (clocked, leased) in [(true, false), (false, false), (true, true), (false, true)] {
        let case = format!("clocked={clocked} leased={leased}");
        let database = TestDatabase::new().await;
        let runtime = database.open().await.unwrap();
        let app = router(runtime.clone());
        register_worker(&app, clocked).await;
        let run = start(&app, "update-then-signal").await;
        let (workflow, run_id) = (&run["workflow_id"], &run["run_id"]);

        let first = claim(&app).await;
        let (status, body) = complete(&app, &first, json!([open_condition(clocked)]), false).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");

        let (status, update) = request(&app, "POST", "/api/workflows/update-then-signal/update/acknowledge",
            json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {update}");
        let applying = claim(&app).await;
        assert_eq!(applying["resume_source_kind"], "workflow_update", "{case}");
        let (status, body) = complete(&app, &applying, json!([{"type":"complete_update",
            "update_id":update["update_id"],"result":envelope(Payload::String("acknowledged".into()))}]), false).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        // #1446: the committed update wakes the still-open condition.
        let wake = body["created_task_ids"].as_array().unwrap().clone();
        assert_eq!(wake.len(), 1, "{case}: {body}");

        let evaluation = if leased {
            let evaluation = claim(&app).await;
            assert_eq!(evaluation["task_id"], wake[0], "{case}");
            assert_eq!(evaluation["resume_source_kind"], "condition_input", "{case}");
            Some(evaluation)
        } else {
            None
        };
        let (status, body) = request(&app, "POST", "/api/workflows/update-then-signal/signal/approve", json!([])).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{case}: {body}");
        let signal_tasks = if let Some(evaluation) = evaluation {
            // The wake's worker read history before the signal. Its predicate
            // is still false, so it reopens the same occurrence.
            assert!(events(&evaluation["history_events"], "SignalReceived").is_empty(), "{case}");
            let (status, body) = complete(&app, &evaluation, json!([open_condition(clocked)]), false).await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            assert_eq!(body["run_status"], "waiting", "{case}: {body}");
            body["created_task_ids"].as_array().unwrap().clone()
        } else {
            wake
        };
        assert_eq!(signal_tasks.len(), 1, "{case}");
        assert_eq!(task_retry::rows(&database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow' AND status IN ('ready','leased')").await, 1, "{case}");

        let approval = claim(&app).await;
        assert_eq!(approval["task_id"], signal_tasks[0], "{case}");
        assert_eq!(events(&approval["history_events"], "SignalReceived").len(), 1, "{case}");
        if clocked {
            let wait = &events(&approval["history_events"], "ConditionWaitOpened")[0]["payload"]["condition_wait_id"];
            assert_eq!(&approval[CONFIRMATION], wait, "{case}");
            assert!(approval[CLOCK]["resolved_at"].is_string(), "{case}");
        }
        let (status, body) = complete(&app, &approval, json!([
            {"type":"complete_workflow","result":envelope(Payload::String("approved".into()))}
        ]), clocked).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        assert_eq!(body["run_status"], "completed", "{case}: {body}");
        assert_eq!(body["created_task_ids"], json!([]), "{case}: {body}");
        // The signal's own task, never the update's evaluation.
        assert_eq!(approval["resume_source_kind"], "workflow_signal", "{case}");
        assert_eq!(approval["signal_name"], "approve", "{case}");

        let history = run_history(&app, workflow, run_id).await;
        assert_eq!(events(&history, "WorkflowCompleted").len(), 1, "{case}: {history}");
        assert_eq!(events(&history, "UpdateCompleted").len(), 1, "{case}");
        let applied = events(&history, "SignalApplied");
        assert_eq!(applied.len(), 1, "{case}: {history}");
        assert_eq!(applied[0]["payload"]["signal_name"], "approve", "{case}");
        let satisfied = events(&history, "ConditionWaitSatisfied");
        assert_eq!(satisfied.len(), 1, "{case}: {history}");
        assert_eq!(satisfied[0]["payload"]["task"]["id"], approval["task_id"], "{case}");
        if clocked {
            assert_eq!(satisfied[0]["payload"][CLOCK], approval[CLOCK], "{case}");
        }
        let tail: Vec<_> = history.as_array().unwrap().iter().rev().take(5).rev()
            .map(|event| event["event_type"].as_str().unwrap()).collect();
        assert_eq!(tail, ["SignalReceived", "MessageCursorAdvanced", "SignalApplied", "ConditionWaitSatisfied", "WorkflowCompleted"],
            "{case}");
        assert_eq!(task_retry::rows(&database,
            "SELECT COUNT(*) FROM workflow_signal_records WHERE status='applied' AND applied_at IS NOT NULL").await, 1, "{case}");
        assert_eq!(task_retry::rows(&database,
            "SELECT COUNT(*) FROM workflow_signal_records WHERE status<>'applied'").await, 0, "{case}");
        assert_eq!(task_retry::rows(&database,
            "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow' AND status IN ('ready','leased')").await, 0, "{case}");
        // The initial task, the update, the wake when it was claimed, then
        // the single signal task.
        assert_eq!(task_retry::rows(&database, "SELECT COUNT(*) FROM workflow_tasks WHERE task_type='workflow'").await,
            if leased { 4 } else { 3 }, "{case}");
        assert!(poll(&app, "approval-worker", "workflow").await.is_null(), "{case}");
        runtime.close().await;
        database.remove().await;
    }
}
