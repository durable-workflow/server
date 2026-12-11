use super::retention::{ns_request, object, registered, upload};
use super::*;

// Server #1684: `record_local_activity` arguments and results may be runtime
// external references. They are verified with the batch's other command
// references and the recorded activity keeps each one, as a remote activity
// keeps its payloads. A reference that does not resolve refuses the
// completion with the transport's typed outcome; it is never dropped.

const WORKER: &str = "local-external-worker";

/// Registers the local activity worker on `workflow`'s own queue, starts the
/// workflow and returns its run and first workflow task.
async fn started(app: &Router, workflow: &str) -> (Value, Value) {
    let (status, body) = json_request(app, "POST", "/api/worker/register", "worker-token", json!({
        "worker_id": WORKER, "task_queue": workflow, "runtime": "python", "supported_workflow_types": ["echo"],
        "supported_activity_types": [], "capabilities": ["local_activities"]})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, run) = json_request(app, "POST", "/api/workflows", "operator-token", json!({"workflow_id": workflow,
        "workflow_type": "echo", "task_queue": workflow, "input": envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{run}");
    (run, take(app, workflow).await)
}

async fn take(app: &Router, queue: &str) -> Value {
    let (status, reply) = json_request(app, "POST", "/api/worker/workflow-tasks/poll", "worker-token",
        json!({"worker_id": WORKER, "task_queue": queue, "timeout_seconds": 0})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply["task"].is_object(), "missing workflow task: {reply}");
    reply["task"].clone()
}

async fn complete(app: &Router, task: &Value, commands: Value) -> (StatusCode, Value) {
    json_request(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()),
        "worker-token", completion(task, commands)).await
}

fn local(arguments: &Value, result: &Value) -> Value {
    json!({"type": "record_local_activity", "activity_type": "local.greet", "arguments": arguments, "result": result,
        "outcome": "completed", "attempts": [{"attempt_id": "w-1", "attempt_number": 1, "outcome": "completed", "duration_ms": 5}]})
}

fn external(reference: &Value) -> Value {
    json!({"codec": "avro", "external_payload": reference})
}

fn inline(text: &str) -> Value {
    envelope(Payload::Array(vec![Payload::String(text.into())]))
}

/// The local activity's scheduled arguments and completed result, from
/// `events`.
fn recorded(events: &[Value]) -> (Value, Value, Value) {
    let event = |kind: &str| events.iter().find(|event| event["event_type"] == kind)
        .unwrap_or_else(|| panic!("missing {kind}: {events:?}"));
    let scheduled = event("ActivityScheduled");
    let completed = event("ActivityCompleted");
    assert_eq!(scheduled["payload"]["local_activity"], true, "{scheduled}");
    (scheduled["payload"]["activity"]["arguments"].clone(), completed["payload"]["result"].clone(),
        completed["payload"]["activity"]["result"].clone())
}

#[tokio::test]
async fn external_local_activity_payloads_are_retained_and_survive_cold_replay() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    for (workflow, external_arguments, external_result) in [
        ("local-external-result", false, true),
        ("local-external-arguments", true, false),
        ("local-external-both", true, true),
    ] {
        let mut references = Vec::new();
        let mut payloads = Vec::new();
        for (field, by_reference) in [("arguments", external_arguments), ("result", external_result)] {
            let text = format!("{workflow} {field}");
            payloads.push(if by_reference {
                let reference = upload(&app, "default", &text).await;
                references.push(reference.clone());
                external(&reference)
            } else {
                inline(&text)
            });
        }
        let (arguments, result) = (payloads[0].clone(), payloads[1].clone());
        assert_eq!(unclaimed(&database).await, references.len() as i64, "{workflow}");

        let (run, task) = started(&app, workflow).await;
        let (status, body) = complete(&app, &task, json!([local(&arguments, &result),
            {"type": "open_signal_wait", "signal_name": "resume"}])).await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        assert_eq!(unclaimed(&database).await, 0, "{workflow}: the recorded activity retains its references");

        // The run's history and the activity row keep the opaque references.
        let history_path = format!("/api/workflows/{workflow}/runs/{}/history", run["run_id"].as_str().unwrap());
        let (status, history) = json_request(&app, "GET", &history_path, "operator-token", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{history}");
        assert_eq!(recorded(history["events"].as_array().unwrap()), (arguments.clone(), result.clone(), result.clone()),
            "{workflow}");
        let rows = text_rows(&database,
            "SELECT COALESCE(arguments,''),COALESCE(result,'') FROM activity_executions",
            "SELECT COALESCE(arguments,''),COALESCE(result,'') FROM activity_executions",
            "SELECT COALESCE(arguments,''),COALESCE(result,'') FROM activity_executions").await;
        let stored = |envelope: &Value| match envelope.get("external_payload") {
            Some(reference) => format!("dw-native-external-payload-v1:{reference}"),
            None => envelope["blob"].as_str().unwrap().to_owned(),
        };
        assert_eq!(rows, [(stored(&arguments), stored(&result))], "{workflow}");

        // A cold worker replays the same references.
        let (status, signaled) = json_request(&app, "POST", &format!("/api/workflows/{workflow}/signal/resume"),
            "operator-token", json!({"input": envelope(Payload::Array(vec![]))})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{signaled}");
        let replay = take(&app, workflow).await;
        assert_eq!(recorded(replay["history_events"].as_array().unwrap()), (arguments.clone(), result.clone(), result.clone()),
            "{workflow}");
        for reference in &references {
            let path = format!("/api/external-payloads/v1/{}", reference["reference_id"].as_str().unwrap());
            let (status, _, bytes) = request(&app, "GET", &path, "worker-token", "default", Some(reference), Body::empty()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(digest(&bytes), reference["sha256"].as_str().unwrap());
        }
        let (status, body) = complete(&app, &replay, json!([{"type": "complete_workflow", "result": inline("done")}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Retention finds them in the activity row and releases them with the run.
        let (status, pass) = ns_request(&app, "POST", "/api/system/retention/pass", "default",
            json!({"run_ids": [run["run_id"]]})).await;
        assert_eq!(status, StatusCode::OK, "{pass}");
        assert_eq!(pass["results"][0]["outcome"], "pruned", "{pass}");
        assert_eq!(pass["results"][0]["external_payloads_deleted"], references.len(), "{pass}");
        for reference in &references {
            assert!(!object(&root, reference).exists(), "{workflow}");
            assert_eq!(registered(&database, reference).await, 0, "{workflow}");
        }
    }
    runtime.close().await;
    database.remove().await;
}

#[tokio::test]
async fn an_unresolvable_local_activity_reference_refuses_the_completion() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("objects");
    let (database, runtime, app) = setup(ExternalPayloadConfig::default(), &root).await;
    let (status, body) = ns_request(&app, "POST", "/api/namespaces", "default", json!({"name": "neighbor"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(policy(&app, "neighbor", &root, true).await, StatusCode::OK);
    // Another namespace's upload, and a reference to nothing registered.
    let foreign = upload(&app, "neighbor", "neighbor payload").await;
    let mut missing = upload(&app, "default", "registered payload").await;
    missing["reference_id"] = json!("ep_00000000000000000000000000");
    let workflow = "local-external-refused";
    let (run, task) = started(&app, workflow).await;
    let wait = json!({"type": "open_signal_wait", "signal_name": "resume"});

    for reference in [&foreign, &missing] {
        // The same refusal a remote activity's reference gets.
        let (status, expected) = complete(&app, &task, json!([{"type": "schedule_activity", "activity_type": "remote",
            "arguments": external(reference)}])).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{expected}");
        assert_eq!(expected["reason"], "external_payload_not_found", "{expected}");
        for command in [local(&external(reference), &inline("result")), local(&inline("arguments"), &external(reference))] {
            let (status, body) = complete(&app, &task, json!([command, wait])).await;
            assert_eq!((status, &body), (StatusCode::NOT_FOUND, &expected));
        }
    }
    assert_eq!(unclaimed(&database).await, 2, "a refused completion claims nothing");

    // Nothing was recorded and the claim survives every refusal.
    let (status, body) = complete(&app, &task, json!([wait])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let history_path = format!("/api/workflows/{workflow}/runs/{}/history", run["run_id"].as_str().unwrap());
    let (status, history) = json_request(&app, "GET", &history_path, "operator-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    assert!(!history["events"].as_array().unwrap().iter().any(|event| event["event_type"] == "ActivityScheduled"), "{history}");
    runtime.close().await;
    database.remove().await;
}
