//! A query worker's plain `result`, which published PHP stores beside the
//! result envelope and returns to the caller (`completeQueryTask`).
use super::*;

async fn ask(app: &Router, workflow_id: &str) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let app = app.clone();
    let path = format!("/api/workflows/{workflow_id}/query/state");
    tokio::spawn(async move {
        request(&app, "POST", &path, json!({"input":envelope(Payload::Array(vec![Payload::Long(1)]))})).await
    })
}

#[tokio::test]
async fn query_answers_carry_the_worker_s_plain_result() {
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "plain-query-worker").await;
    let plain = json!({"received":0,"last":null});
    for (workflow_id, with_envelope) in [("plain-and-envelope", true), ("plain-only", false)] {
        start(&app, workflow_id).await;
        let asked = ask(&app, workflow_id).await;
        let claim = await_query(&app, "plain-query-worker").await;
        let mut completion = json!({"lease_owner":"plain-query-worker","query_task_attempt":claim["query_task_attempt"],
            "result":plain});
        if with_envelope {
            completion["result_envelope"] = envelope(Payload::Long(7));
        }
        let (status, body) = request(&app, "POST",
            &format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap()), completion).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, answer) = asked.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["result"], plain, "{answer}");
        assert_eq!(answer["control_plane"]["result"], plain, "{answer}");
        assert_eq!(answer["result_envelope"].is_object(), with_envelope, "{answer}");
    }
    runtime.close().await;
    database.remove().await;
}

/// A worker that answers with only `result_envelope`, as a Go worker does
/// (Server #1701): the answer projects the envelope into JSON `result` with
/// the run description's preview rules and keeps the envelope unchanged.
#[tokio::test]
async fn an_envelope_only_query_result_is_projected_to_json() {
    let protected: Value = serde_json::from_str(include_str!("../Fixtures/protected-workflow-payloads-v1.json")).unwrap();
    let database = TestDatabase::new().await;
    let runtime = database.open().await.unwrap();
    let app = router(runtime.clone());
    query_worker(&app, "envelope-query-worker").await;
    let object = Payload::Map(std::collections::BTreeMap::from([
        ("items".to_owned(), Payload::Array(vec![Payload::String("widget".into())])),
        ("count".to_owned(), Payload::Long(9007199254740993)),
    ]));
    // Escaped control characters make the JSON six times the raw string,
    // so this fits the result budget as a blob but not as a projection.
    let escaped = envelope(Payload::String("\u{1}".repeat(100_000)));
    assert!(escaped["blob"].as_str().unwrap().len() < 256 * 1024);
    for (workflow_id, result_envelope, projected) in [
        ("envelope-string", envelope(Payload::String("widget".into())), json!("widget")),
        ("envelope-object", envelope(object), json!({"count":9007199254740993i64,"items":["widget"]})),
        ("envelope-null", envelope(Payload::Null), Value::Null),
        ("envelope-protected", protected["query_result"].clone(), json!({"$type":"protected","version":1})),
        ("envelope-over-budget", escaped, Value::Null),
    ] {
        start(&app, workflow_id).await;
        let asked = ask(&app, workflow_id).await;
        let claim = await_query(&app, "envelope-query-worker").await;
        let (status, body) = request(&app, "POST",
            &format!("/api/worker/query-tasks/{}/complete", claim["query_task_id"].as_str().unwrap()),
            json!({"lease_owner":"envelope-query-worker","query_task_attempt":claim["query_task_attempt"],
                "result_envelope":result_envelope})).await;
        assert_eq!(status, StatusCode::OK, "{workflow_id}: {body}");
        let (status, answer) = asked.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{workflow_id}: {answer}");
        assert_eq!(answer["result"], projected, "{workflow_id}");
        assert_eq!(answer["control_plane"]["result"], projected, "{workflow_id}");
        assert_eq!(answer["result_envelope"], result_envelope, "{workflow_id}");
        assert_eq!(answer["control_plane"]["result_envelope"], result_envelope, "{workflow_id}");
    }
    runtime.close().await;
    database.remove().await;
}
