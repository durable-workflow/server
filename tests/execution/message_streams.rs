use super::*;

// Server 2.11.1 message streams: ordered, deduplicated appends delivered to
// the current run as the runtime-reserved signal; worker acknowledgements and
// waits on workflow task completions; the hand-over to a continued run.

const STREAM_SIGNAL: &str = "__durable_workflow_message_stream";

fn stream_worker() -> Value {
    json!({"worker_id":"streams","task_queue":"test","runtime":"php","supported_workflow_types":["echo"],
        "supported_activity_types":[],"capabilities":["message_streams"]})
}

/// An SDK receive: a condition wait keyed by the stream cursor.
pub(super) fn receive(cursor: i64) -> Value {
    json!([{"type":"open_condition_wait","condition_key":format!("message-stream:orders:{cursor}"),
        "condition_definition_fingerprint":format!("sha256:{}", "a".repeat(64))}])
}

pub(super) async fn append(app: &Router, workflow: &str, stream: &str, body: Value) -> (StatusCode, Value) {
    request(app, "POST", &format!("/api/workflows/{workflow}/message-streams/{stream}/messages"), body).await
}

pub(super) async fn complete(app: &Router, task: &Value, commands: Value, extra: Value, protocol: &str) -> (StatusCode, Value) {
    let mut body = completion(task, commands);
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    request_protocol(app, "POST", &format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap()), body, protocol).await
}

pub(super) async fn streams(app: &Router, workflow: &str) -> Value {
    let (status, body) = request(app, "GET", &format!("/api/workflows/{workflow}/message-streams"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The stream deliveries a history holds: (schema tail, stream, message id or cursor).
pub(super) fn deliveries(history: &Value) -> Vec<(String, String, String)> {
    history.as_array().unwrap().iter()
        .filter(|event| event["event_type"] == "SignalReceived" && event["payload"]["signal_name"] == STREAM_SIGNAL)
        .map(|event| {
            let blob = event["payload"]["arguments"]["blob"].as_str().unwrap();
            let Payload::Array(values) = durable_workflow_server::codec::ValueCodec::new().unwrap().decode(blob).unwrap() else {
                panic!("one argument list");
            };
            let Payload::Map(delivery) = &values[0] else { panic!("one delivery map") };
            let text = |key: &str| match delivery.get(key) {
                Some(Payload::String(value)) => value.clone(),
                Some(Payload::Long(value)) => value.to_string(),
                other => panic!("{key}: {other:?}"),
            };
            let schema = text("schema");
            let marker = if schema.ends_with(".cursor") { text("through_position") } else { text("message_id") };
            (schema.rsplit('.').next().unwrap().to_owned(), text("stream_name"), marker)
        })
        .collect()
}

fn types(history: &Value) -> Vec<String> {
    history.as_array().unwrap().iter().map(|event| event["event_type"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn message_stream_routes_admit_their_own_namespace_and_refuse_foreign_workflows() {
    use super::namespaces::{create, scoped, start_scoped};

    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let mut run_ids = Vec::new();
    for (namespace, workflow) in [("alpha", "alpha-stream"), ("beta", "beta-stream")] {
        create(&app, namespace).await;
        let (status, body) = scoped(&app, namespace, "POST", "/api/worker/register", stream_worker()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let run = start_scoped(&app, namespace, workflow).await;
        run_ids.push(run["run_id"].clone());
        let (status, response) = scoped(
            &app, namespace, "POST", "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"streams","task_queue":"test","timeout_seconds":0}),
        ).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let task = &response["task"];
        let path = format!("/api/worker/workflow-tasks/{}/complete", task["task_id"].as_str().unwrap());
        let mut body = completion(task, receive(0));
        body["message_stream_waits"] = json!([{"stream_name":"orders","after_position":0}]);
        let (status, finished) = scoped(&app, namespace, "POST", &path, body).await;
        assert_eq!(status, StatusCode::OK, "{finished}");
    }

    for (index, (namespace, workflow)) in [("alpha", "alpha-stream"), ("beta", "beta-stream")].into_iter().enumerate() {
        let list = format!("/api/workflows/{workflow}/message-streams");
        let detail = format!("{list}/orders");
        let append = format!("{detail}/messages");
        let other = if namespace == "alpha" { "beta" } else { "alpha" };
        for (method, path, body) in [
            ("GET", list.as_str(), Value::Null),
            ("GET", detail.as_str(), Value::Null),
            ("POST", append.as_str(), json!({"message_id":"foreign","input":[-1]})),
        ] {
            let (status, foreign) = scoped(&app, other, method, path, body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{foreign}");
            assert_eq!(foreign["reason"], "instance_not_found", "{foreign}");
        }
        let (status, appended) = scoped(
            &app, namespace, "POST", &append, json!({"message_id":"first","input":[index]}),
        ).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{appended}");
        assert_eq!(appended["position"], 1, "{appended}");
        assert_eq!(appended["run_id"], run_ids[index], "{appended}");
        let (status, listed) = scoped(&app, namespace, "GET", &list, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["count"], 1, "{listed}");
        assert_eq!(listed["streams"][0]["last_position"], 1, "{listed}");
        let (status, shown) = scoped(&app, namespace, "GET", &detail, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["stream"], listed["streams"][0], "{shown}");
        let (status, refused) = scoped(&app, namespace, "GET", &append, Value::Null).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{refused}");
    }
}

#[tokio::test]
async fn appended_messages_reach_the_run_and_follow_it_when_it_continues() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    let started = start(&app, "streams-flow").await;
    let task = poll(&app, "streams", "workflow").await;
    let waits = json!({"message_stream_waits":[{"stream_name":"orders","after_position":0}]});
    let (status, body) = complete(&app, &task, receive(0), waits, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = streams(&app, "streams-flow").await;
    assert_eq!(listed["streams"][0]["pending_wait"]["after_position"], 0, "{listed}");
    assert_eq!(listed["streams"][0]["pending_wait"]["run_id"], started["run_id"]);

    let (status, first) = append(&app, "streams-flow", "orders", json!({"message_id":"m1","input":[{"n":1}]})).await;
    assert_eq!((status, &first["position"], &first["run_id"]), (StatusCode::ACCEPTED, &json!(1), &started["run_id"]), "{first}");
    let (status, again) = append(&app, "streams-flow", "orders", json!({"message_id":"m1","input":[{"n":1}]})).await;
    assert_eq!((status, &again["duplicate"], &again["position"]), (StatusCode::OK, &json!(true), &json!(1)), "{again}");
    assert!(again.get("run_id").is_none(), "a duplicate names no run: {again}");
    let (status, conflict) = append(&app, "streams-flow", "orders", json!({"message_id":"m1","input":[{"n":9}]})).await;
    assert_eq!((status, &conflict["reason"]), (StatusCode::CONFLICT, &json!("message_identity_conflict")), "{conflict}");
    assert_eq!(append(&app, "streams-flow", "orders", json!({"message_id":"m2","input":[{"n":2}]})).await.1["position"], 2);
    let listed = streams(&app, "streams-flow").await;
    let orders = &listed["streams"][0];
    assert_eq!((&orders["last_position"], &orders["pending_count"], &orders["duplicate_count"]), (&json!(2), &json!(2), &json!(2)), "{listed}");
    assert!(orders["pending_wait"].is_null(), "an append clears the wait: {listed}");

    // The condition wait wakes for the first message; the worker reads both.
    let task = poll(&app, "streams", "workflow").await;
    assert_eq!(deliveries(&task["history_events"]), [("message".into(), "orders".into(), "m1".into()), ("message".into(), "orders".into(), "m2".into())]);
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":1}]});
    let commands = json!([{"type":"resolve_condition_wait","sequence":1}, receive(1)[0]]);
    let (status, body) = complete(&app, &task, commands, cursor, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_task_ids"], json!([]), "one task applied both messages: {body}");
    let history = run_history(&app, &started["workflow_id"], &started["run_id"]).await;
    assert_eq!(types(&history).iter().filter(|kind| *kind == "SignalApplied").count(), 2, "{history}");
    let cursors: Vec<_> = history.as_array().unwrap().iter().filter(|event| event["event_type"] == "MessageCursorAdvanced").collect();
    assert_eq!(cursors.len(), 2, "{history}");
    assert_eq!(cursors[0]["payload"]["stream_key"], "instance:streams-flow");
    assert_eq!(cursors[0]["payload"]["task"]["status"], "ready", "applied as the task is handed out");
    assert_eq!((&cursors[1]["payload"]["stream_key"], &cursors[1]["payload"]["new_position"]), (&json!("orders"), &json!(1)));
    assert_eq!(cursors[1]["payload"]["task"]["status"], "completed");
    assert_eq!(streams(&app, "streams-flow").await["streams"][0]["cursor_position"], 1);

    // Continue as new acknowledging the second message: the next run gets the
    // cursor and the third message, which was still unconsumed.
    assert_eq!(append(&app, "streams-flow", "orders", json!({"message_id":"m3","input":[{"n":3}]})).await.1["position"], 3);
    let task = poll(&app, "streams", "workflow").await;
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":2}]});
    let (status, body) = complete(&app, &task, json!([{"type":"resolve_condition_wait","sequence":2}, {"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]), cursor, "1.20").await;
    assert_eq!((status, &body["recorded"]), (StatusCode::OK, &json!(true)), "{body}");
    let task = poll(&app, "streams", "workflow").await;
    assert_ne!(task["run_id"], started["run_id"], "{task}");
    assert_eq!(deliveries(&task["history_events"]), [("cursor".into(), "orders".into(), "2".into()), ("message".into(), "orders".into(), "m3".into())]);
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":3}]});
    let (status, body) = complete(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::String("done".into()))}]), cursor, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let orders = &streams(&app, "streams-flow").await["streams"][0];
    assert_eq!((&orders["cursor_position"], &orders["pending_count"]), (&json!(3), &json!(0)), "{orders}");
    let (status, closed) = append(&app, "streams-flow", "orders", json!({"message_id":"m1","input":[{"n":1}]})).await;
    assert_eq!((status, &closed["reason"]), (StatusCode::CONFLICT, &json!("run_not_active")), "{closed}");
}

#[tokio::test]
async fn refused_appends_and_acknowledgements_change_nothing_but_the_counts() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    start(&app, "streams-refused").await;
    let task = poll(&app, "streams", "workflow").await;
    for (extra, field) in [
        (json!({"message_stream_waits":[{"stream_name":"orders","after_position":1}]}), "message_stream_waits.0.after_position"),
        (json!({"message_stream_cursors":[{"stream_name":"orders","through_position":1}]}), "message_stream_cursors.0.through_position"),
        (json!({"message_stream_waits":[{"stream_name":"bad name","after_position":0}]}), "message_stream_waits.0.stream_name"),
        (json!({"message_stream_cursors":[{"stream_name":"orders","through_position":-1}]}), "message_stream_cursors.0.through_position"),
    ] {
        let (status, body) = published_schemas::refusing("invalid message stream wait or cursor vector",
            complete(&app, &task, receive(0), extra, "1.20")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body["errors"].get(field).is_some(), "{field}: {body}");
    }
    assert_eq!(streams(&app, "streams-refused").await["count"], 0, "a refused completion records no stream");

    for (body, field) in [(json!({"input":[1]}), "message_id"), (json!({"message_id":"bad id!"}), "message_id"),
        (json!({"message_id":"x".repeat(192)}), "message_id"), (json!({"message_id":"m1","input":"text"}), "input")] {
        let path = "/api/workflows/streams-refused/message-streams/orders/messages";
        let (status, refused) = request_refused(&app, "POST", path, body, "invalid message").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert!(refused["errors"].get(field).is_some(), "{refused}");
    }
    let (status, refused) = request_refused(&app, "POST", "/api/workflows/streams-refused/message-streams/bad%20name/messages",
        json!({"message_id":"m1"}), "invalid stream name").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (status, refused) = append(&app, "streams-missing", "orders", json!({"message_id":"m1"})).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::NOT_FOUND, &json!("instance_not_found")), "{refused}");
    let orders = &streams(&app, "streams-refused").await["streams"][0];
    assert_eq!((&orders["malformed_count"], &orders["last_position"]), (&json!(4), &json!(0)), "{orders}");
    // The last refused append kept a valid id; the refused stream name and
    // the unknown workflow count nowhere.
    assert_eq!((&orders["last_input_outcome"], &orders["last_input_message_id"]), (&json!("malformed"), &json!("m1")), "{orders}");
    let (status, refused) = request(&app, "POST", &format!("/api/workflows/streams-refused/signal/{STREAM_SIGNAL}"), json!({"input": [1]})).await;
    assert_eq!((status, &refused["reason"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("runtime_reserved_signal")), "{refused}");
    let (status, missing) = request(&app, "GET", "/api/workflows/streams-refused/message-streams/other", Value::Null).await;
    assert_eq!((status, &missing["reason"]), (StatusCode::NOT_FOUND, &json!("message_stream_not_found")), "{missing}");
}

#[tokio::test]
async fn cluster_info_and_workers_see_the_contract() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, info) = request(&app, "GET", "/api/cluster/info", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{info}");
    assert_eq!(info["message_streams_contract"]["schema"], "durable-workflow.v2.message-streams.contract");
    assert_eq!(info["message_streams_contract"]["transport"]["internal_signal"], STREAM_SIGNAL);
    let capability = &info["worker_protocol"]["server_capabilities"]["message_streams"];
    assert_eq!(capability["supported"], true, "{capability}");
    assert_eq!(capability["minimum_worker_protocol_version"], "1.15");
}

/// Counts rows with a query built for this test.
async fn rows(database: &TestDatabase, sql: String) -> i64 {
    task_retry::rows(database, Box::leak(sql.into_boxed_str())).await
}

// Published PHP's MessageStreamRetentionCleanup. Pruning a continued run
// releases the payloads of the messages it consumed once the next run's
// cursor checkpoint covers them, and keeps their identity rows. Pruning the
// instance's last retained run, once it is terminal, removes its streams.
#[tokio::test]
async fn retention_releases_consumed_messages_and_removes_the_last_runs_streams() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    let started = start(&app, "streams-kept").await;
    let first = started["run_id"].as_str().unwrap().to_owned();
    for (id, n) in [("m1", 1), ("m2", 2)] {
        assert_eq!(append(&app, "streams-kept", "orders", json!({"message_id":id,"input":[{"n":n}]})).await.0, StatusCode::ACCEPTED);
    }
    // The first run consumes both messages and continues as new.
    let task = poll(&app, "streams", "workflow").await;
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":2}]});
    let (status, body) = complete(&app, &task, json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]), cursor, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(append(&app, "streams-kept", "orders", json!({"message_id":"m3","input":[{"n":3}]})).await.0, StatusCode::ACCEPTED);
    let task = poll(&app, "streams", "workflow").await;
    let second = task["run_id"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":3}]});
    let (status, body) = complete(&app, &task, json!([{"type":"complete_workflow","result":envelope(Payload::String("done".into()))}]), cursor, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let expire = |run: &str| format!("UPDATE {{table}} SET closed_at='2020-01-01 00:00:00.000000' WHERE id='{run}'");
    for table in ["workflow_runs", "workflow_run_summaries"] {
        database.execute(sqlx::AssertSqlSafe(expire(&first).replace("{table}", table))).await;
    }

    // The first run goes; the second run's checkpoint covers what it consumed.
    // Put the cursor exactly on the last message the first run consumed: that
    // message is covered too (PHP compares with <=).
    database.execute(sqlx::AssertSqlSafe("UPDATE workflow_inbound_streams SET cursor_position=2".to_owned())).await;
    let (status, pruned) = request(&app, "POST", "/api/system/retention/pass", json!({"run_ids":[first]})).await;
    assert_eq!(status, StatusCode::OK, "{pruned}");
    let deleted = &pruned["results"][0]["deleted"];
    assert_eq!(pruned["results"][0]["outcome"], "pruned", "{pruned}");
    assert_eq!(
        [&deleted["message_stream_items_compacted"], &deleted["message_stream_items_deleted"], &deleted["message_streams_deleted"]],
        [&json!(2), &json!(0), &json!(0)],
        "{pruned}"
    );
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE payload_released_at IS NOT NULL AND payload_blob=''".into()).await, 2);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE message_id='m3' AND payload_released_at IS NULL AND payload_blob<>''".into()).await, 1);
    database.execute(sqlx::AssertSqlSafe("UPDATE workflow_inbound_streams SET cursor_position=3".to_owned())).await;
    let orders = &streams(&app, "streams-kept").await["streams"][0];
    assert_eq!((&orders["last_position"], &orders["cursor_position"]), (&json!(3), &json!(3)), "{orders}");

    // The last run goes too, and the instance's stream with it.
    for table in ["workflow_runs", "workflow_run_summaries"] {
        database.execute(sqlx::AssertSqlSafe(expire(&second).replace("{table}", table))).await;
    }
    let (status, pruned) = request(&app, "POST", "/api/system/retention/pass", json!({"run_ids":[second]})).await;
    assert_eq!(status, StatusCode::OK, "{pruned}");
    let deleted = &pruned["results"][0]["deleted"];
    assert_eq!(
        [&deleted["message_stream_items_compacted"], &deleted["message_stream_items_deleted"], &deleted["message_streams_deleted"]],
        [&json!(0), &json!(3), &json!(1)],
        "{pruned}"
    );
    assert_eq!(rows(&database, "SELECT (SELECT COUNT(*) FROM workflow_inbound_streams)+(SELECT COUNT(*) FROM workflow_inbound_stream_items)".into()).await, 0);
}

// Without a retained checkpoint past them, a run's consumed messages keep
// their payloads: replaying the instance's current run still needs them.
#[tokio::test]
async fn retention_keeps_consumed_messages_no_retained_checkpoint_covers() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    let started = start(&app, "streams-open").await;
    let first = started["run_id"].as_str().unwrap().to_owned();
    assert_eq!(append(&app, "streams-open", "orders", json!({"message_id":"m1","input":[{"n":1}]})).await.0, StatusCode::ACCEPTED);
    let task = poll(&app, "streams", "workflow").await;
    let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":1}]});
    let (status, body) = complete(&app, &task, json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]), cursor, "1.20").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The checkpoint names a run that is no longer retained. The instance
    // names it as its current run too, but without a run row it retains
    // nothing, as in PHP.
    database.execute(sqlx::AssertSqlSafe("UPDATE workflow_inbound_streams SET cursor_checkpoint_run_id='gone'".to_owned())).await;
    database.execute(sqlx::AssertSqlSafe("UPDATE workflow_instances SET current_run_id='gone'".to_owned())).await;
    for table in ["workflow_runs", "workflow_run_summaries"] {
        database.execute(sqlx::AssertSqlSafe(format!("UPDATE {table} SET closed_at='2020-01-01 00:00:00.000000' WHERE id='{first}'"))).await;
    }
    let (status, pruned) = request(&app, "POST", "/api/system/retention/pass", json!({"run_ids":[first]})).await;
    assert_eq!(status, StatusCode::OK, "{pruned}");
    assert_eq!(pruned["results"][0]["outcome"], "pruned", "{pruned}");
    assert_eq!(pruned["results"][0]["deleted"]["message_stream_items_compacted"], 0, "{pruned}");
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_inbound_stream_items WHERE payload_released_at IS NULL AND payload_blob<>''".into()).await, 1);
    assert_eq!(rows(&database, "SELECT COUNT(*) FROM workflow_inbound_streams".into()).await, 1, "the open instance keeps its stream");
}

/// Server #1979: an append refused by a structural limit answers that limit,
/// as a signal refused for the same cause does, and not a missing worker
/// capability.
#[tokio::test]
async fn an_append_over_a_structural_limit_names_the_limit() {
    use durable_workflow_server::runtime::StructuralLimits;
    let database = TestDatabase::new().await;
    let limits = StructuralLimits { pending_signals: Some(1), payload_bytes: Some(512), ..StructuralLimits::default() };
    let app = router(database.open().await.unwrap().with_structural_limits(limits));
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    start(&app, "streams-limited").await;

    // The first message is the one pending signal the run may hold.
    let (status, first) = append(&app, "streams-limited", "orders", json!({"message_id":"m1","input":[{"n":1}]})).await;
    assert_eq!((status, &first["position"]), (StatusCode::ACCEPTED, &json!(1)), "{first}");
    let (status, refused) = append(&app, "streams-limited", "orders", json!({"message_id":"m2","input":[{"n":2}]})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!((&refused["outcome"], &refused["reason"]), (&json!("rejected"), &json!("structural_limit_exceeded")), "{refused}");
    assert_eq!((&refused["limit_kind"], &refused["current_value"], &refused["configured_limit"]),
        (&json!("pending_signal_count"), &json!(1), &json!(1)), "{refused}");
    assert_eq!(refused["message"], "Structural limit exceeded: 1 pending signals (limit 1).", "{refused}");
    assert_eq!((&refused["accepted"], &refused["position"], &refused["message_id"]), (&json!(false), &Value::Null, &json!("m2")));
    assert!(refused.get("remediation").is_none() && refused.get("detail").is_none(), "{refused}");
    let orders = &streams(&app, "streams-limited").await["streams"][0];
    assert_eq!((&orders["last_position"], &orders["last_input_outcome"]), (&json!(1), &json!("structural_limit_exceeded")), "{orders}");

    // An oversized message on a run with room for it is refused for its size.
    let database = TestDatabase::new().await;
    let limits = StructuralLimits { pending_signals: Some(10), payload_bytes: Some(512), ..StructuralLimits::default() };
    let app = router(database.open().await.unwrap().with_structural_limits(limits));
    assert_eq!(request(&app, "POST", "/api/worker/register", stream_worker()).await.0, StatusCode::CREATED);
    start(&app, "streams-oversized").await;
    let (status, refused) = append(&app, "streams-oversized", "orders",
        json!({"message_id":"big","input":[{"text":"x".repeat(2048)}]})).await;
    assert_eq!((status, &refused["reason"], &refused["limit_kind"]),
        (StatusCode::CONFLICT, &json!("structural_limit_exceeded"), &json!("payload_size")), "{refused}");
    assert_eq!(refused["configured_limit"], 512, "{refused}");
    assert!(refused["current_value"].as_i64().unwrap() > 512, "{refused}");
    let (status, next) = append(&app, "streams-oversized", "orders", json!({"message_id":"small","input":[{"n":1}]})).await;
    assert_eq!((status, &next["position"]), (StatusCode::ACCEPTED, &json!(1)), "the refused message took no position: {next}");
}

/// Checks that history, run describe and export all agree on which stream
/// signals were applied vs rejected (Server #2206).
async fn assert_stream_signal_disposition(
    app: &Router,
    workflow: &str,
    run_id: &str,
    expected_applied: usize,
    expected_rejected: usize,
) {
    let history = run_history(app, &json!(workflow), &json!(run_id)).await;
    let applied_ids: Vec<&str> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event_type"] == "SignalApplied" && event["payload"]["signal_name"] == STREAM_SIGNAL)
        .map(|event| event["payload"]["workflow_command_id"].as_str().unwrap())
        .collect();
    let rejected_ids: Vec<&str> = history
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event_type"] == "SignalRejected" && event["payload"]["signal_name"] == STREAM_SIGNAL)
        .map(|event| event["payload"]["workflow_command_id"].as_str().unwrap())
        .collect();
    assert_eq!(applied_ids.len(), expected_applied, "history applied: {history}");
    assert_eq!(rejected_ids.len(), expected_rejected, "history rejected: {history}");

    let (status, described) = request(app, "GET", &format!("/api/workflows/{workflow}/runs/{run_id}"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    let stream_commands: Vec<&Value> = described["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|cmd| cmd["target_name"] == STREAM_SIGNAL)
        .collect();
    assert_eq!(stream_commands.len(), expected_applied + expected_rejected, "describe commands: {described}");
    let described_applied: Vec<&str> = stream_commands
        .iter()
        .filter(|cmd| !cmd["applied_at"].is_null())
        .map(|cmd| cmd["id"].as_str().unwrap())
        .collect();
    assert_eq!(described_applied, applied_ids, "describe applied commands must match history");

    let (status, exported) = request(
        app,
        "GET",
        &format!("/api/workflows/{workflow}/runs/{run_id}/history/export"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{exported}");
    let exported_signals: Vec<&Value> = exported["signals"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|sig| sig["name"] == STREAM_SIGNAL)
        .collect();
    assert_eq!(exported_signals.len(), expected_applied + expected_rejected, "export signals: {exported}");
    let export_applied: Vec<&str> = exported_signals
        .iter()
        .filter(|sig| sig["status"] == "applied" && sig["rejection_reason"].is_null() && !sig["applied_at"].is_null())
        .map(|sig| sig["command_id"].as_str().unwrap())
        .collect();
    let export_rejected: Vec<&str> = exported_signals
        .iter()
        .filter(|sig| sig["status"] == "rejected" && sig["rejection_reason"] == "run_closed_before_signal_applied")
        .map(|sig| sig["command_id"].as_str().unwrap())
        .collect();
    assert_eq!(export_applied, applied_ids, "export applied signals must match history");
    assert_eq!(export_rejected, rejected_ids, "export rejected signals must match history");
}

/// Server #2206: stream messages up to `message_stream_cursors` count as
/// `SignalApplied`, and only later unread messages are rejected, across
/// completion, failure, continue_as_new (plus the continued run's cursor
/// checkpoint), and cancellation.
#[tokio::test]
async fn closing_with_stream_cursor_applies_read_messages_and_rejects_only_later_ones() {
    let database = TestDatabase::new().await;
    let app = router(database.open().await.unwrap());
    let (status, registered) = request_protocol(
        &app,
        "POST",
        "/api/worker/register",
        json!({
            "worker_id": "streams",
            "task_queue": "test",
            "runtime": "php",
            "supported_workflow_types": ["echo"],
            "supported_activity_types": [],
            "capabilities": ["message_streams", "cooperative_cancellation"],
        }),
        "1.20",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{registered}");

    let cases = [
        (
            "stream-close-complete",
            false,
            "completed",
            json!([{"type":"complete_workflow","result":envelope(Payload::String("ok".into()))}]),
        ),
        (
            "stream-close-fail",
            false,
            "failed",
            json!([{"type":"fail_workflow","message":"boom","exception_type":"RuntimeException","category":"application","retryable":false}]),
        ),
        (
            "stream-close-cancel",
            true,
            "cancelled",
            json!([{"type":"complete_workflow","result":envelope(Payload::String("cancelled".into()))}]),
        ),
        (
            "stream-close-continue",
            false,
            "completed",
            json!([{"type":"continue_as_new","arguments":envelope(Payload::Array(vec![]))}]),
        ),
    ];

    for (workflow, cancel_first, expected_status, commands) in cases {
        let started = start(&app, workflow).await;
        let run_id = started["run_id"].as_str().unwrap().to_owned();
        let pending_cancel = if cancel_first {
            // Park the run on a timer so `/cancel` requests cooperative cancellation
            // and gives the workflow a cleanup task that reads stream messages.
            let (_, first_poll) = request_protocol(
                &app,
                "POST",
                "/api/worker/workflow-tasks/poll",
                json!({"worker_id":"streams","task_queue":"test","timeout_seconds":0}),
                "1.20",
            )
            .await;
            let (status, parked) = complete(
                &app,
                &first_poll["task"],
                json!([{"type":"start_timer","delay_seconds":600}]),
                json!({}),
                "1.20",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{parked}");
            let (status, cancelled) = request(
                &app,
                "POST",
                &format!("/api/workflows/{workflow}/cancel"),
                json!({"reason":"stop","cleanup_timeout_seconds":30}),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{cancelled}");
            Some(cancelled["cancellation_request"].clone())
        } else {
            None
        };
        for pos in 1..=8 {
            let (status, appended) = append(
                &app,
                workflow,
                "orders",
                json!({"message_id": format!("m{pos}"), "input": [{"n": pos}]}),
            )
            .await;
            assert_eq!((status, appended["position"].as_i64()), (StatusCode::ACCEPTED, Some(pos)), "{appended}");
        }
        let (_, polled) = request_protocol(
            &app,
            "POST",
            "/api/worker/workflow-tasks/poll",
            json!({"worker_id":"streams","task_queue":"test","timeout_seconds":0}),
            "1.20",
        )
        .await;
        let task = &polled["task"];
        assert_eq!(task["run_id"], run_id, "{polled}");
        if let Some(pending) = &pending_cancel {
            let (status, delivered) = super::cooperative_children::deliver(&app, task, pending, 1, "timer").await;
            assert_eq!(status, StatusCode::OK, "{delivered}");
        }
        let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":5}]});
        let (status, body) = complete(&app, task, commands, cursor, "1.20").await;
        assert_eq!(status, StatusCode::OK, "{workflow}: {body}");
        assert_eq!(body["run_status"], expected_status, "{workflow}: {body}");
        assert_stream_signal_disposition(&app, workflow, &run_id, 5, 3).await;

        if workflow == "stream-close-continue" {
            // Continued run receives the cursor checkpoint (5) and unread messages 6..=8.
            // Reading all 3 and completing applies the checkpoint and all 3 messages with 0 rejected.
            let next_task = poll(&app, "streams", "workflow").await;
            let next_run = next_task["run_id"].as_str().unwrap().to_owned();
            assert_ne!(next_run, run_id);
            assert_eq!(
                deliveries(&next_task["history_events"]),
                [
                    ("cursor".into(), "orders".into(), "5".into()),
                    ("message".into(), "orders".into(), "m6".into()),
                    ("message".into(), "orders".into(), "m7".into()),
                    ("message".into(), "orders".into(), "m8".into()),
                ]
            );
            let cursor = json!({"message_stream_cursors":[{"stream_name":"orders","through_position":8}]});
            let (status, done) = complete(
                &app,
                &next_task,
                json!([{"type":"complete_workflow","result":envelope(Payload::String("continued-done".into()))}]),
                cursor,
                "1.20",
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{done}");
            assert_stream_signal_disposition(&app, workflow, &next_run, 4, 0).await;
        }
    }
}
