use super::retention::{ns_request, object, registered, upload};
use super::*;

// Server #2012: a redrive copies the reference of an external activity, side
// effect or local activity result. The new run then holds the object by its
// history alone, so retention must find it there.

const WORKER: &str = "redrive-external-worker";
const FINGERPRINT: &str = "sha256:abababababababababababababababababababababababababababababababab";

async fn take(app: &Router, kind: &str) -> Value {
    let (status, reply) = json_request(app, "POST", &format!("/api/worker/{kind}-tasks/poll"), "worker-token",
        json!({"worker_id": WORKER, "task_queue": "test", "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply["task"].is_object(), "missing {kind} task: {reply}");
    reply["task"].clone()
}

async fn complete(app: &Router, task: &Value, commands: Value) {
    let (status, body) = json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", completion(task, commands)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn close_activity(app: &Router, task: &Value, outcome: &str, field: &str, value: Value) {
    let mut body = json!({"lease_owner": task["lease_owner"], "activity_attempt_id": task["activity_attempt_id"]});
    body[field] = value;
    let (status, body) = json_request(app, "POST", &format!("/api/worker/activity-tasks/{}/{outcome}", task["task_id"].as_str().unwrap()),
        "worker-token", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn external(reference: &Value) -> Value {
    json!({"codec": "avro", "external_payload": reference})
}

fn schedule(activity: &str) -> Value {
    json!({"type": "schedule_activity", "retry_policy": {"max_attempts": 1}, "activity_type": activity, "arguments": envelope(Payload::Array(vec![]))})
}

async fn fail_step(app: &Router, step: i64) {
    let failing = take(app, "activity").await;
    close_activity(app, &failing, "fail", "failure", json!({"class": "Boom", "message": "boom"})).await;
    complete(app, &take(app, "workflow").await, json!([{"type": "fail_workflow", "message": "gave up", "failed_step_sequence": step,
        "failed_activity_execution_id": failing["activity_execution_id"]}])).await;
}

async fn redrive(app: &Router, run: &str) -> (StatusCode, Value) {
    ns_request(app, "POST", &format!("/api/workflows/rd-external/runs/{run}/redrive"), "default", json!({})).await
}

async fn prune(app: &Router, run: &str) -> i64 {
    let (status, body) = ns_request(app, "POST", "/api/system/retention/pass", "default", json!({"run_ids": [run]})).await;
    assert_eq!((status, &body["results"][0]["outcome"]), (StatusCode::OK, &json!("pruned")), "{body}");
    body["results"][0]["external_payloads_deleted"].as_i64().unwrap()
}

#[tokio::test]
async fn a_redriven_run_keeps_the_external_results_it_copied() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let (status, body) = json_request(&app, "POST", "/api/worker/register", "worker-token", json!({"worker_id": WORKER, "task_queue": "test",
        "runtime": "python", "supported_workflow_types": ["echo"], "supported_activity_types": ["a", "b"], "capabilities": ["local_activities"],
        "workflow_definition_fingerprints": {"echo": FINGERPRINT}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut references = Vec::new();
    for name in ["input", "side effect", "local", "activity"] {
        references.push(upload(&app, "default", name).await);
    }
    let [input, effect, local, activity] = references.as_slice() else { unreachable!() };
    let (status, started) = json_request(&app, "POST", "/api/workflows", "operator-token", json!({"workflow_id": "rd-external",
        "workflow_type": "echo", "task_queue": "test", "input": external(input)})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    complete(&app, &take(&app, "workflow").await, json!([{"type": "record_side_effect", "result": external(effect)},
        {"type": "record_local_activity", "activity_type": "local.echo", "arguments": envelope(Payload::Array(vec![])), "result": external(local),
            "outcome": "completed", "attempts": [{"attempt_id": "w-1", "attempt_number": 1, "outcome": "completed", "duration_ms": 5}]},
        schedule("a")])).await;
    close_activity(&app, &take(&app, "activity").await, "complete", "result", external(activity)).await;
    complete(&app, &take(&app, "workflow").await, json!([schedule("b")])).await;
    fail_step(&app, 4).await;

    let source = started["run_id"].as_str().unwrap().to_owned();
    let (status, body) = redrive(&app, &source).await;
    assert_eq!((status, &body["resume_step_sequence"]), (StatusCode::ACCEPTED, &json!(4)), "{body}");
    let run = body["run_id"].as_str().unwrap().to_owned();
    // The source goes first. The new run still names every object.
    assert_eq!(prune(&app, &source).await, 0);
    for reference in &references {
        assert!(object(&root, reference).exists(), "{reference}");
        assert_eq!(registered(&database, reference).await, 1, "{reference}");
    }
    let task = take(&app, "workflow").await;
    assert_eq!(task["run_id"], json!(run), "{task}");
    let results: Vec<&Value> = task["history_events"].as_array().unwrap().iter()
        .filter(|event| matches!(event["event_type"].as_str(), Some("SideEffectRecorded" | "ActivityCompleted")))
        .map(|event| &event["payload"]["result"]["external_payload"]["reference_id"]).collect();
    assert_eq!(results, [&effect["reference_id"], &local["reference_id"], &activity["reference_id"]], "{task}");

    // A second redrive needs every object its copies name.
    complete(&app, &task, json!([schedule("b")])).await;
    fail_step(&app, 4).await;
    let id = local["reference_id"].as_str().unwrap();
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE runtime_external_payloads SET namespace='elsewhere' WHERE id='{id}'"))).await;
    let (status, body) = redrive(&app, &run).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("unavailable_activity_result")), "{body}");
    database.execute(sqlx::AssertSqlSafe(format!("UPDATE runtime_external_payloads SET namespace='default' WHERE id='{id}'"))).await;

    assert_eq!(prune(&app, &run).await, 4);
    for reference in &references {
        assert!(!object(&root, reference).exists(), "{reference}");
        assert_eq!(registered(&database, reference).await, 0, "{reference}");
    }
    runtime.close().await;
    database.remove().await;
}
