use super::*;
use super::namespaces::{create as create_namespace, scoped};

// A caller reads an accepted update's receipt later by its id, optionally
// waiting for the outcome, without admitting another update (Server #1131).
#[tokio::test]
async fn an_update_is_read_later_by_id_without_admitting_another() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let contract = json!([{"name":"u","parameters":[]}]);
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"reader-worker","task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"signals":[],"queries":[],"updates":["u"],"update_validators":[],
            "update_contracts":contract}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"reader","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let task = poll(&app, "reader-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, update) = request(&app, "POST", "/api/workflows/reader/update/u",
        json!({"input":envelope(Payload::Array(vec![])),"wait_for":"accepted"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{update}");
    let id = update["update_id"].as_str().unwrap().to_owned();
    let path = format!("/api/workflows/reader/updates/{id}");

    // Still open: an explicit pending receipt, never a null result.
    let (status, pending) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    assert_eq!((pending["update_id"].as_str(), pending["update_status"].as_str()), (Some(id.as_str()), Some("accepted")));
    assert_eq!((pending["result_envelope"].clone(), pending["wait_timed_out"].clone()), (Value::Null, json!(false)));
    let (status, timed_out) = request(&app, "GET", &format!("{path}?wait_for=completed&wait_timeout_seconds=1"), Value::Null).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{timed_out}");
    assert_eq!((timed_out["wait_timed_out"].clone(), timed_out["wait_timeout_seconds"].clone()), (json!(true), json!(1)));

    // A waiting read sees the outcome when the worker completes it, even a
    // null result, which stays distinct from pending.
    let waiting = {
        let app = app.clone();
        let path = format!("{path}?wait_for=completed&wait_timeout_seconds=30");
        tokio::spawn(async move { request(&app, "GET", &path, Value::Null).await })
    };
    let task = poll(&app, "reader-worker", "workflow").await;
    assert_eq!(applied_update(&task), json!(id), "{task}");
    let (status, body) = finish_task(&app, &task,
        json!([{"type":"complete_update","update_id":id,"result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, completed) = waiting.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["update_status"], "completed");
    assert_eq!(completed["result_envelope"], envelope(Payload::Null));
    let (status, read) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!((read["update_status"].clone(), read["result_envelope"].clone()), (json!("completed"), envelope(Payload::Null)));

    // Reads never admitted another update.
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    let accepted = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "UpdateAccepted").count();
    assert_eq!(accepted, 1, "{history}");

    // Unknown, another workflow's and another namespace's reads are not found.
    for missing in ["/api/workflows/reader/updates/01UNKNOWNUPDATE0000000000".to_owned(),
        format!("/api/workflows/other/updates/{id}")] {
        let (status, body) = request(&app, "GET", &missing, Value::Null).await;
        assert_eq!((status, body["reason"].clone()), (StatusCode::NOT_FOUND, json!("update_not_found")), "{body}");
    }
    create_namespace(&app, "elsewhere").await;
    let (status, body) = scoped(&app, "elsewhere", "GET", &path, Value::Null).await;
    assert_eq!((status, body["reason"].clone()), (StatusCode::NOT_FOUND, json!("update_not_found")), "{body}");
    let (status, body) = request(&app, "GET", &format!("{path}?wait_for=later"), Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = request(&app, "GET", &format!("{path}?wait_timeout_seconds=0"), Value::Null).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["capabilities"]["update_outcome_reads"], true, "{info}");
    runtime.close().await;
    database.remove().await;
}

/// The update in the run's description.
async fn described(app: &Router, workflow: &str, update: &Value) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{workflow}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["updates"].as_array().unwrap().iter().find(|entry| entry["id"] == *update).unwrap_or_else(|| panic!("no {update}: {body}")).clone()
}

/// The caller learns the type the handler's failure had (Server #2342): from
/// the call that waits, from a later read and from the run's description.
#[tokio::test]
async fn every_answer_about_a_failed_update_names_the_failures_type() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"failing","task_queue":"test",
        "runtime":"python","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"signals":[],"queries":[],"updates":["u"],"update_validators":[],
            "update_contracts":[{"name":"u","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    start(&app, "failing").await;
    let task = poll(&app, "failing", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (key, kind) in [("typed", json!("CardDeclined")), ("large", json!("UpdateResultTooLarge")), ("untyped", Value::Null)] {
        let caller = {
            let app = app.clone();
            let body = json!({"input":envelope(Payload::Array(vec![])),"wait_for":"completed","wait_timeout_seconds":30,"request_id":key});
            tokio::spawn(async move { request(&app, "POST", "/api/workflows/failing/update/u", body).await })
        };
        let task = poll_with_timeout(&app, "failing", "workflow", 5).await;
        let id = applied_update(&task);
        let mut failure = json!({"type":"fail_update","update_id":id,"message":"no luck"});
        if !kind.is_null() {
            failure["exception_type"] = kind.clone();
        }
        let (status, body) = finish_task(&app, &task, json!([failure])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answered = caller.await.unwrap();
        let read = request(&app, "GET", &format!("/api/workflows/failing/updates/{}", id.as_str().unwrap()), Value::Null).await;
        for (status, answer) in [answered, read] {
            assert_eq!((status, &answer["failure_message"], answer.get("failure_type")),
                (StatusCode::UNPROCESSABLE_ENTITY, &json!("no luck"), Some(&kind)), "{answer}");
        }
        let entry = described(&app, "failing", &id).await;
        assert_eq!((&entry["failure_message"], entry.get("failure_type")), (&json!("no luck"), Some(&kind).filter(|kind| !kind.is_null())), "{entry}");
    }
}

// A completed update's result arrives only as the stored envelope. Every read
// projects it into JSON `result`, as published PHP returns a completed
// update's decoded result, and keeps the envelope unchanged (Server #1701).
#[tokio::test]
async fn every_update_read_projects_the_result_envelope_to_json() {
    let protected: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    let (status, body) = request(&app, "POST", "/api/worker/register", json!({"worker_id":"projecting-worker","task_queue":"test",
        "runtime":"go","supported_workflow_types":["echo"],"supported_activity_types":[],"capabilities":["workflow_updates"],
        "workflow_command_contracts":{"echo":{"signals":[],"queries":[],"updates":["u"],"update_validators":[],
            "update_contracts":[{"name":"u","parameters":[]}]}}})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, started) = request(&app, "POST", "/api/workflows", json!({"workflow_id":"projected","workflow_type":"echo",
        "task_queue":"test","input":envelope(Payload::Array(vec![]))})).await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let run = started["run_id"].as_str().unwrap().to_owned();
    let task = poll(&app, "projecting-worker", "workflow").await;
    let (status, body) = finish_task(&app, &task, json!([{"type":"start_timer","delay_seconds":3600}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let object = Payload::Map(std::collections::BTreeMap::from([
        ("count".to_owned(), Payload::Long(2)),
        ("item".to_owned(), Payload::String("widget".into())),
    ]));
    // Fits the result budget as a blob, but its escaped JSON does not.
    let escaped = envelope(Payload::String("\u{1}".repeat(100_000)));
    for (case, result, projected) in [
        ("string", envelope(Payload::String("widget".into())), json!("widget")),
        ("object", envelope(object), json!({"count":2,"item":"widget"})),
        ("protected", protected["update_result"].clone(), json!({"$type":"protected","version":1})),
        ("over budget", escaped, Value::Null),
    ] {
        let waiting = {
            let app = app.clone();
            tokio::spawn(async move {
                request(&app, "POST", "/api/workflows/projected/update/u",
                    json!({"input":envelope(Payload::Array(vec![])),"wait_for":"completed","wait_timeout_seconds":30})).await
            })
        };
        let task = poll_with_timeout(&app, "projecting-worker", "workflow", 5).await;
        let id = applied_update(&task).as_str().unwrap_or_else(|| panic!("{case}: {task}")).to_owned();
        let (status, body) = finish_task(&app, &task,
            json!([{"type":"complete_update","update_id":id,"result":result}])).await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
        let (status, completed) = waiting.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{case}: {completed}");
        let instance = format!("/api/workflows/projected/updates/{id}");
        let (status, read) = request(&app, "GET", &instance, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{case}: {read}");
        let scoped = format!("/api/workflows/projected/runs/{run}/updates/{id}?wait_for=completed");
        let (status, scoped) = request(&app, "GET", &scoped, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{case}: {scoped}");
        for (route, answer) in [("wait_for completed", &completed), ("read by id", &read), ("run-scoped read", &scoped)] {
            assert_eq!(answer["update_status"], "completed", "{case}, {route}: {answer}");
            assert_eq!(answer["result"], projected, "{case}, {route}: {answer}");
            assert_eq!(answer["control_plane"]["result"], projected, "{case}, {route}: {answer}");
            assert_eq!(answer["result_envelope"], result, "{case}, {route}: {answer}");
            assert_eq!(answer["control_plane"]["result_envelope"], result, "{case}, {route}: {answer}");
        }
    }
    runtime.close().await;
    database.remove().await;
}
