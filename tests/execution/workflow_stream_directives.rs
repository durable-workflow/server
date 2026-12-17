use super::*;

// Server #1870: a workflow emits to its run's streams through
// `record_side_effect` with a `workflow_stream` directive. The completion
// applies the directive in its own transaction, so the side effect and the
// stream mutation commit together, and a refused directive records nothing.

fn streams_path(workflow: &str, run: &str) -> String {
    format!("/api/workflows/{workflow}/runs/{run}/streams")
}

fn side_effect(directive: Value) -> Value {
    json!({"type":"record_side_effect","result":envelope(Payload::Null),"workflow_stream":directive})
}

fn append(stream: &str, identity: &str, ordinal: i64, items: Value) -> Value {
    side_effect(json!({"operation":"append","stream_name":stream,"command_identity":identity,"command_ordinal":ordinal,"items":items}))
}

fn item(text: &str, key: &str) -> Value {
    json!({"payload":envelope(Payload::String(text.into())),"payload_codec":"avro","item_type":"token","idempotency_key":key})
}

async fn claimed(app: &Router, workflow: &str) -> (Value, String) {
    let started = start(app, workflow).await;
    let task = poll(app, "worker", "workflow").await;
    assert_eq!(task["workflow_id"], json!(workflow), "{task}");
    (task, started["run_id"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn a_workflow_stream_directive_appends_closes_and_errors_with_its_side_effect() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!((status, &info["capabilities"]["workflow_stream_directives"]), (StatusCode::OK, &json!(true)), "{info}");
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let (task, run) = claimed(&app, "stream-emit").await;
    let identity = task["task_id"].as_str().unwrap().to_owned();
    let (status, body) = finish_task(&app, &task, json!([
        append("tokens", &identity, 0, json!([item("hello", &format!("dw-stream:{identity}:0:0")), item("world", &format!("dw-stream:{identity}:0:1"))])),
        append("progress", &identity, 1, json!([{"payload":envelope(Payload::Long(50))}])),
        side_effect(json!({"operation":"close","stream_name":"tokens","command_identity":identity,"command_ordinal":2,"retention_seconds":7200})),
        side_effect(json!({"operation":"error","stream_name":"progress","command_identity":identity,"command_ordinal":3,"error_reason":"stopped"})),
        {"type":"complete_workflow","result":envelope(Payload::Null)},
    ])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, listed) = request(&app, "GET", &streams_path("stream-emit", &run), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let streams = listed["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2, "{listed}");
    let (progress, tokens) = (&streams[0], &streams[1]);
    assert_eq!((&tokens["stream_name"], &tokens["status"], &tokens["last_offset"], &tokens["retention_seconds"]),
        (&json!("tokens"), &json!("closed"), &json!(1), &json!(7200)), "{tokens}");
    assert_eq!((&progress["status"], &progress["error_reason"], &progress["total_items"]),
        (&json!("errored"), &json!("stopped"), &json!(1)), "{progress}");

    let (status, page) = request(&app, "GET", &format!("{}/tokens/items?from=0", streams_path("stream-emit", &run)), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let first = &page["items"][0];
    assert_eq!((&first["offset"], &first["idempotency_key"], &first["item_type"], &first["origin"], &first["payload_codec"]),
        (&json!(0), &json!(format!("dw-stream:{identity}:0:0")), &json!("token"), &json!("workflow_command"), &json!("avro")), "{page}");
    assert_eq!(first["payload"], envelope(Payload::String("hello".into())), "{page}");
    assert_eq!((&page["terminal"], &page["next_offset"]), (&json!(true), &json!(2)), "{page}");

    // The four side effects are recorded in order with the run's close.
    let history = run_history(&app, &json!("stream-emit"), &json!(run)).await;
    let kinds: Vec<_> = history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect();
    assert_eq!(kinds.iter().filter(|kind| *kind == "SideEffectRecorded").count(), 4, "{kinds:?}");
    database.remove().await;
}

#[tokio::test]
async fn a_refused_directive_records_neither_the_side_effect_nor_the_stream() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let (task, run) = claimed(&app, "stream-refused").await;
    // The stream is closed before the workflow's append reaches it.
    let path = streams_path("stream-refused", &run);
    let (status, _) = request(&app, "POST", &format!("{path}/tokens/items"), json!({"items":[{"payload":0}]})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(&app, "POST", &format!("{path}/tokens/close"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let identity = task["task_id"].as_str().unwrap().to_owned();
    let (status, body) = finish_task(&app, &task, json!([
        append("fresh", &identity, 0, json!([item("a", "k-a")])),
        append("tokens", &identity, 1, json!([item("late", "k-late")])),
        {"type":"complete_workflow","result":envelope(Payload::Null)},
    ])).await;
    assert_eq!((status, &body["reason"]), (StatusCode::CONFLICT, &json!("stream_closed")), "{body}");
    let (_, listed) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(listed["streams"].as_array().unwrap().len(), 1, "the refused completion opened no stream: {listed}");
    let history = run_history(&app, &json!("stream-refused"), &json!(run)).await;
    assert!(history.as_array().unwrap().iter().all(|event| event["event_type"] != "SideEffectRecorded"), "{history}");

    // The refused task keeps its lease. A backlog past the directive's limit
    // refuses its next completion as stream_full.
    let (status, body) = finish_task(&app, &task, json!([
        side_effect(json!({"operation":"append","stream_name":"capped","command_identity":identity,"command_ordinal":0,
            "max_pending_items":1,"items":[item("a","k-1"), item("b","k-2")]})),
    ])).await;
    assert_eq!((status, &body["reason"]), (StatusCode::TOO_MANY_REQUESTS, &json!("stream_full")), "{body}");
    let (_, listed) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(listed["streams"].as_array().unwrap().len(), 1, "{listed}");
    // A completion the stream admits then commits.
    let (status, body) = finish_task(&app, &task, json!([append("fresh", &identity, 0, json!([item("a", "k-a")])),
        {"type":"complete_workflow","result":envelope(Payload::Null)}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, listed) = request(&app, "GET", &path, Value::Null).await;
    assert_eq!(listed["streams"].as_array().unwrap().len(), 2, "{listed}");
    database.remove().await;
}

#[tokio::test]
async fn a_retried_completion_keeps_each_item_at_its_first_offset() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    register(&app, "worker", json!(["echo"]), json!([])).await;
    let (task, run) = claimed(&app, "stream-retry").await;
    let identity = task["task_id"].as_str().unwrap().to_owned();
    let commands = json!([append("tokens", &identity, 0, json!([item("a", "dw-stream:t:0:0"), item("b", "dw-stream:t:0:1")])),
        {"type":"open_signal_wait","sequence":2,"signal_name":"go"}]);
    let (status, first) = finish_task(&app, &task, commands.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // The completion's receipt answers the repeat; no item is appended twice.
    let (status, repeated) = finish_task(&app, &task, commands).await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    let (_, described) = request(&app, "GET", &format!("{}/tokens", streams_path("stream-retry", &run)), Value::Null).await;
    assert_eq!((&described["stream"]["total_items"], &described["stream"]["last_offset"]), (&json!(2), &json!(1)), "{described}");
    database.remove().await;
}
