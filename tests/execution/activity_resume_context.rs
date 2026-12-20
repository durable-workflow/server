//! Server #1968: a workflow task resumed by an activity's outcome carries the
//! resume context the worker protocol documents, as PHP's
//! `WorkflowTaskPayload::forActivityResolution` wrote it and its
//! `WorkflowTaskPoller::workflowTaskResumeContext` presented it. Every
//! documented resume field is present on a leased task, null when it does not
//! apply.
use super::*;

const RESUME_FIELDS: [&str; 21] = ["workflow_wait_kind", "open_wait_id", "resume_source_kind", "resume_source_id",
    "workflow_update_id", "workflow_signal_id", "signal_name", "signal_wait_id", "signal_arguments", "workflow_command_id",
    "activity_execution_id", "activity_attempt_id", "activity_type", "child_call_id", "child_workflow_run_id",
    "workflow_sequence", "workflow_event_type", "timer_id", "condition_wait_id", "condition_key",
    "condition_definition_fingerprint"];

fn assert_null_except(task: &Value, set: &[&str]) {
    for field in RESUME_FIELDS {
        let value = task.get(field).unwrap_or_else(|| panic!("{field} is missing: {task}"));
        assert_eq!(!value.is_null(), set.contains(&field), "{field}: {task}");
    }
}

/// A run whose first task scheduled one `act` activity, and the activity's
/// leased task. The first workflow task has no resume source.
async fn scheduled(app: &Router, workflow: &str, max_attempts: i64) -> (Value, Value) {
    register(app, "resume-worker", json!(["echo"]), json!(["act"])).await;
    let started = start(app, workflow).await;
    let first = poll(app, "resume-worker", "workflow").await;
    assert_null_except(&first, &[]);
    let (status, body) = finish_task(app, &first, json!([{"type":"schedule_activity","activity_type":"act",
        "arguments":envelope(Payload::Array(vec![])),"retry_policy":{"max_attempts":max_attempts,"backoff_seconds":[0]}}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (started, poll(app, "resume-worker", "activity").await)
}

async fn fail(app: &Router, activity: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/fail", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
            "failure":{"message":"attempt failed","class":"RuntimeException","type":"RuntimeException"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn complete(app: &Router, activity: &Value) {
    let (status, body) = request(app, "POST", &format!("/api/worker/activity-tasks/{}/complete", activity["task_id"].as_str().unwrap()),
        json!({"activity_attempt_id":activity["activity_attempt_id"],"lease_owner":activity["lease_owner"],
            "result":envelope(Payload::Long(5))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// The resumed task names the activity, the attempt that resolved it, and the
/// outcome event's sequence and type.
async fn assert_activity_resume(app: &Router, started: &Value, activity: &Value, event_type: &str) {
    let task = poll(app, "resume-worker", "workflow").await;
    assert_eq!(task["run_id"], started["run_id"], "{task}");
    let history = run_history(app, &started["workflow_id"], &started["run_id"]).await;
    let outcome = history.as_array().unwrap().iter().find(|event| event["event_type"] == event_type)
        .unwrap_or_else(|| panic!("no {event_type}: {history}"));
    let execution = activity["activity_execution_id"].as_str().unwrap();
    assert_eq!(task["workflow_wait_kind"], "activity", "{task}");
    assert_eq!(task["open_wait_id"], format!("activity:{execution}"), "{task}");
    assert_eq!(task["resume_source_kind"], "activity_execution", "{task}");
    assert_eq!(task["resume_source_id"], execution, "{task}");
    assert_eq!(task["activity_execution_id"], execution, "{task}");
    assert_eq!(task["activity_attempt_id"], activity["activity_attempt_id"], "{task}");
    assert_eq!(task["activity_type"], "act", "{task}");
    assert_eq!(task["workflow_sequence"], outcome["payload"]["sequence"], "{task}");
    assert!(task["workflow_sequence"].as_i64().is_some_and(|sequence| sequence > 0), "{task}");
    assert_eq!(task["workflow_event_type"], event_type, "{task}");
    assert_null_except(&task, &["workflow_wait_kind", "open_wait_id", "resume_source_kind", "resume_source_id",
        "activity_execution_id", "activity_attempt_id", "activity_type", "workflow_sequence", "workflow_event_type"]);
}

#[tokio::test]
async fn a_completed_activity_resumes_with_its_resume_context() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, activity) = scheduled(&app, "activity-resume-completed", 1).await;
    complete(&app, &activity).await;
    assert_activity_resume(&app, &started, &activity, "ActivityCompleted").await;
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn a_failed_activity_resumes_with_its_resume_context() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, activity) = scheduled(&app, "activity-resume-failed", 1).await;
    fail(&app, &activity).await;
    assert_activity_resume(&app, &started, &activity, "ActivityFailed").await;
    runtime.close().await;
    database.remove().await;
}

/// A retried activity resumes the run with the attempt that completed it.
#[tokio::test]
async fn a_retried_activity_resumes_with_the_completing_attempt() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (started, first) = scheduled(&app, "activity-resume-retried", 2).await;
    fail(&app, &first).await;
    assert!(poll(&app, "resume-worker", "workflow").await.is_null(), "a retry does not resume the run");
    let retry = poll(&app, "resume-worker", "activity").await;
    assert_eq!(retry["activity_execution_id"], first["activity_execution_id"], "{retry}");
    assert_ne!(retry["activity_attempt_id"], first["activity_attempt_id"], "{retry}");
    complete(&app, &retry).await;
    assert_activity_resume(&app, &started, &retry, "ActivityCompleted").await;
    runtime.close().await;
    database.remove().await;
}
