use super::*;

fn events_of<'a>(history: &'a Value, kind: &str) -> Vec<&'a Value> {
    history.as_array().unwrap().iter().filter(|event| event["event_type"] == kind).collect()
}

// Published PHP applies an explicit deadline when a workflow task completes
// after it: the run fails as timed out, its open activities, tasks and
// timers are cancelled, and the worker's completion is not recorded. Work
// reported before that point is still accepted.
#[tokio::test]
async fn workflow_task_after_the_run_deadline_times_out_the_run() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!(["activity-echo"])).await;
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"deadline","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![])),"run_timeout_seconds":600})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let first = poll(&app, "worker", "workflow").await;
    let activity = json!({"type":"schedule_activity","activity_type":"activity-echo","arguments":envelope(Payload::Array(vec![]))});
    let (status, body) = finish_task(&app, &first, json!([activity, activity, {"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The deadline passes while the run waits on its activities.
    database.execute("UPDATE workflow_runs SET run_deadline_at='2000-01-01 00:00:00'").await;
    let claimed = poll(&app, "worker", "activity").await;
    let (status, body) = request(&app, "POST",
        &format!("/api/worker/activity-tasks/{}/complete", claimed["task_id"].as_str().unwrap()),
        json!({"lease_owner":"worker","activity_attempt_id":claimed["activity_attempt_id"],"result":envelope(Payload::Long(1))})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], true, "{body}");
    let resumed = poll(&app, "worker", "workflow").await;
    assert!(!resumed.is_null(), "a past deadline must not block the resume claim");
    let (status, body) = finish_task(&app, &resumed, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}])).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["reason"], "run_timed_out");
    assert_eq!(body["recorded"], false);
    assert_eq!(body["outcome"], "completed");
    assert_eq!(body["run_status"], "failed");
    assert_eq!(body["created_task_ids"], json!([]));
    let (status, described) = request(&app, "GET", "/api/workflows/deadline", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    assert_eq!(described["status"], "failed");
    assert_eq!(described["closed_reason"], "timed_out");
    let history = run_history(&app, &json!("deadline"), &started["run_id"]).await;
    let timed_out = events_of(&history, "WorkflowTimedOut");
    assert_eq!(timed_out.len(), 1, "{history}");
    let payload = &timed_out[0]["payload"];
    assert_eq!(payload["timeout_kind"], "run_timeout");
    assert_eq!(payload["failure_category"], "timeout");
    assert_eq!(payload["message"], "Workflow run deadline expired at 2000-01-01T00:00:00+00:00.");
    assert_eq!(payload["exception_class"], "Workflow\\V2\\Exceptions\\WorkflowTimeoutException");
    assert_eq!(payload["run_deadline_at"], "2000-01-01T00:00:00+00:00");
    assert!(payload["execution_deadline_at"].is_null());
    assert!(payload["failure_id"].is_string());
    let cancelled = events_of(&history, "ActivityCancelled");
    assert_eq!(cancelled.len(), 1, "{history}");
    assert!(cancelled[0]["payload"]["workflow_command_id"].is_null());
    assert_eq!(events_of(&history, "TimerCancelled").len(), 1, "{history}");
    assert!(events_of(&history, "WorkflowCompleted").is_empty());
    assert!(poll(&app, "worker", "activity").await.is_null(), "the open activity's task is cancelled");
    assert!(poll(&app, "worker", "workflow").await.is_null());
}

// Without an expired deadline the same completion is recorded as usual.
#[tokio::test]
async fn workflow_task_before_the_deadline_completes_normally() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"in-time","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![])),"execution_timeout_seconds":600})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = poll(&app, "worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history = run_history(&app, &json!("in-time"), &started["run_id"]).await;
    assert!(events_of(&history, "WorkflowTimedOut").is_empty());
    assert_eq!(events_of(&history, "WorkflowCompleted").len(), 1);
}

// Server #794: a failure or history wait reported after the run's deadline
// closes the run as timed out, and the worker gets the same receipt a
// completion gets (PHP SDK 3.6.1 does not recognise a timeout refusal shaped
// as `waiting_for_history`). Published 2.11.8
// acknowledged the wait and left the run waiting.
#[tokio::test]
async fn reports_after_a_deadline_time_out_the_run_with_the_completion_receipt() {
    let waiting = json!({"type":"WorkflowTaskWaitingForHistory","message":"history is not ready yet"});
    let failure = json!({"type":"RuntimeException","message":"worker failed"});
    for kind in ["run", "execution"] {
        let mut receipts = Vec::new();
        for report in ["waiting", "failure", "completion"] {
            let database = TestDatabase::new().await;
            let app = router(database.open().await.unwrap());
            register(&app, "worker", json!(["echo"]), json!([])).await;
            let workflow_id = format!("deadline-{kind}-{report}");
            let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":workflow_id,"workflow_type":"echo",
                "task_queue":"test","input":envelope(Payload::Array(vec![])),format!("{kind}_timeout_seconds"):600})).await;
            assert_eq!(status, StatusCode::CREATED, "{started}");
            let task = poll(&app, "worker", "workflow").await;
            if kind == "run" {
                database.execute("UPDATE workflow_runs SET run_deadline_at='2000-01-01 00:00:00'").await;
            } else {
                database.execute("UPDATE workflow_runs SET execution_deadline_at='2000-01-01 00:00:00'").await;
            }
            let task_id = task["task_id"].as_str().unwrap();
            let fail_path = format!("/api/worker/workflow-tasks/{task_id}/fail");
            let fail_body = |failure: &Value| json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"failure":failure});
            let history_before = run_history(&app, &json!(workflow_id), &started["run_id"]).await;
            let mut stale = fail_body(&waiting);
            stale["workflow_task_attempt"] = json!(task["workflow_task_attempt"].as_i64().unwrap() + 1);
            let (status, refused) = request(&app, "POST", &fail_path, stale).await;
            assert_eq!(status, StatusCode::CONFLICT, "{kind} {report}: {refused}");
            assert_eq!(run_history(&app, &json!(workflow_id), &started["run_id"]).await, history_before, "a stale attempt changes nothing");

            let (status, mut receipt) = match report {
                "waiting" => request(&app, "POST", &fail_path, fail_body(&waiting)).await,
                "failure" => request(&app, "POST", &fail_path, fail_body(&failure)).await,
                _ => finish_task(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::Long(2))}])).await,
            };
            assert_eq!(status, StatusCode::CONFLICT, "{kind} {report}: {receipt}");
            assert_eq!(receipt["task_id"], task["task_id"], "{receipt}");
            assert_eq!(receipt["workflow_task_attempt"], task["workflow_task_attempt"], "{receipt}");
            assert_eq!(receipt["run_id"], started["run_id"], "{receipt}");
            assert_eq!(receipt["outcome"], "completed", "{receipt}");
            assert_eq!(receipt["recorded"], false, "{receipt}");
            assert_eq!(receipt["run_status"], "failed", "{receipt}");
            assert_eq!(receipt["reason"], "run_timed_out", "{receipt}");
            assert_eq!(receipt["created_task_ids"], json!([]), "{receipt}");
            assert!(receipt["protocol_version"].is_string() && receipt["server_capabilities"].is_object(), "{receipt}");
            let (_, described) = request(&app, "GET", &format!("/api/workflows/{workflow_id}"), Value::Null).await;
            assert_eq!((described["status"].as_str(), described["closed_reason"].as_str()), (Some("failed"), Some("timed_out")), "{described}");
            let history = run_history(&app, &json!(workflow_id), &started["run_id"]).await;
            let timed_out = events_of(&history, "WorkflowTimedOut");
            assert_eq!(timed_out.len(), 1, "{history}");
            assert_eq!(timed_out[0]["payload"]["timeout_kind"], format!("{kind}_timeout"));
            assert!(poll(&app, "worker", "workflow").await.is_null(), "no workflow task stays open");
            let (status, replay) = request(&app, "POST", &fail_path, fail_body(&waiting)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{replay}");
            let history = run_history(&app, &json!(workflow_id), &started["run_id"]).await;
            assert_eq!(events_of(&history, "WorkflowTimedOut").len(), 1, "a replay adds no second timeout");
            for field in ["task_id", "run_id"] {
                receipt[field] = Value::Null;
            }
            receipts.push(receipt);
        }
        assert_eq!(receipts[0], receipts[2], "{kind}: a history wait gets the completion's receipt");
        assert_eq!(receipts[1], receipts[2], "{kind}: a failure gets the completion's receipt");
    }
}

// Before the deadline a history wait and a failure are acknowledged as usual.
#[tokio::test]
async fn reports_before_a_deadline_are_acknowledged() {
    for (kind, failure, outcome) in [
        ("run", json!({"type":"WorkflowTaskWaitingForHistory","message":"history is not ready yet"}), "waiting_for_history"),
        ("execution", json!({"type":"RuntimeException","message":"worker failed"}), "failed"),
    ] {
        let database = TestDatabase::new().await;
        let app = router(database.open().await.unwrap());
        register(&app, "worker", json!(["echo"]), json!([])).await;
        let workflow_id = format!("in-time-{kind}");
        let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":workflow_id,"workflow_type":"echo",
            "task_queue":"test","input":envelope(Payload::Array(vec![])),format!("{kind}_timeout_seconds"):600})).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let task = poll(&app, "worker", "workflow").await;
        let (status, answer) = request(&app, "POST", &format!("/api/worker/workflow-tasks/{}/fail", task["task_id"].as_str().unwrap()),
            json!({"lease_owner":task["lease_owner"],"workflow_task_attempt":task["workflow_task_attempt"],"failure":failure})).await;
        assert_eq!(status, StatusCode::OK, "{kind}: {answer}");
        assert_eq!((answer["outcome"].as_str(), answer["recorded"].as_bool()), (Some(outcome), Some(true)), "{answer}");
        let history = run_history(&app, &json!(workflow_id), &started["run_id"]).await;
        assert!(events_of(&history, "WorkflowTimedOut").is_empty(), "{history}");
    }
}

// server#1486: every backend stores the start API's full range. The API
// maximum is admitted, also beyond MySQL's former 2038 TIMESTAMP limit, and
// one second more is refused by validation before any run is written.
#[tokio::test]
async fn fresh_workflow_start_stores_the_full_api_timeout_range() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (admitted, refused) = (3_153_600_000_i64, 3_153_600_001_i64);
    let body = |id: &str, field: &str, seconds: i64| json!({
        "workflow_id":id,"workflow_type":"echo","task_queue":"test","input":envelope(Payload::Array(vec![])),
        (field):seconds,
    });
    for field in ["execution_timeout_seconds", "run_timeout_seconds"] {
        let (status, started) = request(&app, "POST", "/api/workflows", body(&format!("allowed-{field}"), field, admitted)).await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let id = format!("refused-{field}");
        let (status, response) = request(&app, "POST", "/api/workflows", body(&id, field, refused)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        let (status, response) = request(&app, "GET", &format!("/api/workflows/{id}"), Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
    }
}

#[tokio::test]
async fn namespace_maxima_apply_independently_and_keep_the_original_start_receipt() {
    use super::namespaces::scoped;

    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let execution = "max_workflow_execution_timeout_seconds";
    let run = "max_workflow_run_timeout_seconds";
    let (status, namespace) = request(&app, "POST", "/api/namespaces", json!({
        "name":"deadline-bounded", (execution):1800, (run):900,
    })).await;
    assert_eq!(status, StatusCode::CREATED, "{namespace}");
    assert_eq!(namespace[execution], 1800);
    assert_eq!(namespace[run], 900);

    let start = |id: &str| json!({
        "workflow_id":id, "workflow_type":"echo", "task_queue":"test",
        "input":envelope(Payload::Array(vec![])), "duplicate_policy":"use-existing",
    });
    let (status, unbounded) = request(&app, "POST", "/api/workflows", start("without-maxima")).await;
    assert_eq!(status, StatusCode::CREATED, "{unbounded}");
    assert!(unbounded.get("workflow_timeout_limits").is_none());
    let history = run_history(&app, &json!("without-maxima"), &unbounded["run_id"]).await;
    let payload = &events_of(&history, "WorkflowStarted")[0]["payload"];
    assert!(payload["execution_deadline_at"].is_null());
    assert!(payload["run_deadline_at"].is_null());

    let mut requested = start("with-maxima");
    requested["run_timeout_seconds"] = json!(1200);
    let (status, started) = scoped(&app, "deadline-bounded", "POST", "/api/workflows", requested.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let receipt = json!({
        "execution":{"requested_seconds":null,"maximum_seconds":1800,"effective_seconds":1800,"clamped":false},
        "run":{"requested_seconds":1200,"maximum_seconds":900,"effective_seconds":900,"clamped":true},
    });
    assert_eq!(started["workflow_timeout_limits"], receipt);
    let path = format!("/api/workflows/with-maxima/runs/{}/history", started["run_id"].as_str().unwrap());
    let (status, response) = scoped(&app, "deadline-bounded", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let started_history = events_of(&response["events"], "WorkflowStarted");
    assert_eq!(started_history[0]["payload"]["run_timeout_seconds"], 900);
    assert_eq!(started_history[0]["payload"]["execution_timeout_seconds"], 1800);
    assert_eq!(started_history[0]["payload"]["workflow_timeout_limits"], receipt);
    let (_, described) = scoped(&app, "deadline-bounded", "GET", "/api/workflows/with-maxima", Value::Null).await;
    assert!(described["run_deadline_at"].is_string(), "{described}");
    assert!(described["execution_deadline_at"].is_string(), "{described}");
    let update = "/api/namespaces/deadline-bounded";
    let (status, rejected) = request(&app, "PUT", update, json!({(execution):0})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    let (status, namespace) = request(&app, "PUT", update, json!({(run):null})).await;
    assert_eq!(status, StatusCode::OK, "{namespace}");
    assert_eq!(namespace[execution], 1800);
    assert!(namespace.get(run).is_none());
    let (status, reused) = scoped(&app, "deadline-bounded", "POST", "/api/workflows", requested).await;
    assert_eq!(status, StatusCode::OK, "{reused}");
    assert_eq!(reused["run_id"], started["run_id"]);
    assert_eq!(reused["workflow_timeout_limits"], receipt);

    let mut lower = start("smaller-request");
    lower["execution_timeout_seconds"] = json!(300);
    let (status, lower) = scoped(&app, "deadline-bounded", "POST", "/api/workflows", lower).await;
    assert_eq!(status, StatusCode::CREATED, "{lower}");
    assert_eq!(lower["workflow_timeout_limits"], json!({
        "execution":{"requested_seconds":300,"maximum_seconds":1800,"effective_seconds":300,"clamped":false},
    }));
}
